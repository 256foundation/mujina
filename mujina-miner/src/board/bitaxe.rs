use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use std::{
    fmt,
    ops::RangeInclusive,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{Mutex, watch},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};
use tokio_serial::SerialPortBuilderExt;
use tokio_util::{
    codec::{FramedRead, FramedWrite},
    sync::CancellationToken,
};

use crate::{
    asic::{
        bm13xx::{
            self, chip_config,
            peripherals::{BoardPeripherals, ResetLine},
            register::ChipModel,
            thread::BM13xxThread,
            topology::TopologySpec,
        },
        hash_thread::{HashThread, ThreadAttributes},
    },
    hw_trait::{
        gpio::{Gpio, GpioPin, PinValue},
        i2c::I2c,
    },
    mgmt_protocol::{
        ControlChannel,
        bitaxe_raw::{
            ResponseFormat,
            gpio::{BitaxeRawGpioController, BitaxeRawGpioPin},
            i2c::BitaxeRawI2c,
        },
    },
    peripheral::{
        emc2101::{DiodeCalibration, Emc2101, Emc2101Config, Percent},
        fan::FanAttributes,
        tps546::{Tps546, Tps546Config, Tps546Regulator},
    },
    regulator::{ClientRequest, Constraints, Regulator, RegulatorAttributes},
    systree::{Cursor, Report, WriteGuard},
    tracing::prelude::*,
    transport::{
        UsbDeviceInfo,
        serial::{SerialReader, SerialStream, SerialWriter},
    },
    types::{Ratio, Temperature, Voltage},
};

use super::{
    BackplaneConnector, BoardAttributes, BoardInfo, BoardModel,
    pattern::{Match, StringMatch},
};

/// Board model reported by the Bitaxe Gamma.
const MODEL: BoardModel = BoardModel {
    name: "Bitaxe Gamma",
    key: "bitaxe-gamma",
};

/// Allowed output voltage range for the core power rail.
///
/// The board sets the limits, and they are narrower than the
/// regulator chip's own range, which reaches 2.0 V and would damage
/// the ASIC.
const CORE_VOLTAGE_LIMITS: RangeInclusive<Voltage> =
    Voltage::from_volts(1.0)..=Voltage::from_volts(1.3);

/// Default fan duty cycle applied when no target is configured.
///
/// Without a thermal control loop, an unset target runs the fan at
/// full speed.
const DEFAULT_FAN_DUTY: Ratio = Ratio::from_percent(100.0);

inventory::submit! {
    crate::board::BoardDescriptor {
        pattern: crate::board::pattern::BoardPattern {
            vid: Match::Any,
            pid: Match::Any,
            bcd_device: Match::Any,
            manufacturer: Match::Specific(StringMatch::Exact("OSMU")),
            product: Match::Specific(StringMatch::Exact("Bitaxe")),
            serial_pattern: Match::Any,
        },
        name: MODEL.name,
        create_fn: |device, boards| Box::pin(create_from_usb(device, boards, Firmware::BitaxeRaw)),
    }
}

inventory::submit! {
    crate::board::BoardDescriptor {
        pattern: crate::board::pattern::BoardPattern {
            // pid.codes allocation to the Bitaxe project
            vid: Match::Specific(0x1209),
            pid: Match::Specific(0x6102),
            bcd_device: Match::Any,
            manufacturer: Match::Specific(StringMatch::Exact("OSMU")),
            product: Match::Specific(StringMatch::Exact("Bitaxe Gamma RHAP-D")),
            serial_pattern: Match::Any,
        },
        name: MODEL.name,
        create_fn: |device, boards| Box::pin(create_from_usb(device, boards, Firmware::RhapD)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Firmware {
    /// bitaxe-raw, the original pass-through firmware.
    BitaxeRaw,
    /// RHAP-D, the successor to bitaxe-raw.
    RhapD,
}

impl fmt::Display for Firmware {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Firmware::BitaxeRaw => f.write_str("bitaxe-raw"),
            Firmware::RhapD => f.write_str("RHAP-D"),
        }
    }
}

impl Firmware {
    /// bitaxe-raw sends the v0 frame with no status byte. RHAP-D
    /// has only ever sent the v1 frame, the one the EmberOne
    /// firmware also adopted.
    fn response_format(self) -> ResponseFormat {
        match self {
            Firmware::BitaxeRaw => ResponseFormat::V0,
            Firmware::RhapD => ResponseFormat::V1,
        }
    }
}

/// Create a Bitaxe board from USB device info.
async fn create_from_usb(
    device: UsbDeviceInfo,
    boards: Cursor,
    firmware: Firmware,
) -> Result<BackplaneConnector> {
    let hardware = BitaxeDevice::attach(&device, firmware).await?;

    let (thread_shutdown_tx, thread_shutdown_rx) = watch::channel(());

    let thread_name = match &device.serial_number {
        Some(serial) => format!("Bitaxe-Gamma-{}", &serial[..8.min(serial.len())]),
        None => "Bitaxe-Gamma".to_string(),
    };

    let (board, claim) = BoardAttributes::attach_usb(&boards, MODEL, &device);
    let (attrs, client_request) = BitaxeAttributes::attach(board.clone(), &hardware.regulator);

    let info = BoardInfo {
        model: MODEL.name.to_string(),
        key: board.key().to_string(),
        serial_number: device.serial_number.clone(),
    };

    let cancel = CancellationToken::new();
    let monitor_handle = hardware.spawn_monitor(attrs, thread_shutdown_tx, cancel.clone());

    // Track client voltage bounds as a separate regulator consumer
    // alongside the hash thread until board shutdown.
    tokio::spawn(client_request.follow(cancel.clone()));

    let BitaxeDevice {
        data_reader,
        data_writer,
        reset_line,
        regulator,
        ..
    } = hardware;

    let mut hash_consumer = regulator.consumer("hash thread");
    hash_consumer
        .set_voltage(Voltage::from_volts(1.15)..=*CORE_VOLTAGE_LIMITS.end())
        .await
        .context("failed to request baseline core voltage")?;

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line),
        regulator: hash_consumer,
    };

    // One chip, so the chain's nameplate rate is the chip's.
    let chip = chip_config::bm1370();
    let sys_thread = board.cursor().child("threads").child("0");
    let thread_attrs = ThreadAttributes::attach(&sys_thread);
    thread_attrs
        .write()
        .set(&thread_attrs.hashrate, chip.nameplate);

    let thread = BM13xxThread::new(
        thread_name,
        chip,
        TopologySpec::single_domain(1),
        data_reader,
        data_writer,
        peripherals,
        thread_shutdown_rx,
    );
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let shutdown: super::BoardShutdown = Box::new(move |_reason| {
        Box::pin(async move {
            cancel.cancel();
            let _ = monitor_handle.await;
        })
    });

    Ok(BackplaneConnector {
        info,
        claim,
        threads,
        shutdown: Some(shutdown),
    })
}

/// Systree attributes owned by a Bitaxe Gamma board.
///
/// Combines the common board attributes with the ASIC diode
/// temperature, core regulator, and fan attributes.
struct BitaxeAttributes {
    board: BoardAttributes,

    /// Temperature of the diode on the ASIC die.
    ///
    /// Measured by the board and published under chip 0 alongside
    /// hash-thread chip metrics.
    chip_0_temperature: Report<Option<Temperature>>,

    /// Core power rail regulator attributes.
    core: RegulatorAttributes,

    /// Board fan attributes.
    fan: FanAttributes,
}

impl BitaxeAttributes {
    /// Attaches Bitaxe-specific attributes under `board`'s cursor.
    ///
    /// Returns the attached attributes and a [`ClientRequest`] handle
    /// for applying client voltage bounds to `regulator`.
    fn attach(board: BoardAttributes, regulator: &Regulator) -> (Self, ClientRequest) {
        let sys = board.cursor().clone();
        let (core, client_request) =
            RegulatorAttributes::attach(&sys.child("regulators").child("core"), regulator);

        let attributes = Self {
            chip_0_temperature: sys
                .child("threads")
                .child("0")
                .child("chips")
                .child("0")
                .report("temperature", None),
            core,
            fan: FanAttributes::attach(&sys.child("fans").child("0")),
            board,
        };
        (attributes, client_request)
    }

    /// Acquires a write guard on the systree.
    fn write(&self) -> WriteGuard<'_> {
        self.board.write()
    }
}

/// The assembled hardware of one Bitaxe Gamma board.
struct BitaxeDevice {
    data_reader: FramedRead<TracingReader<SerialReader>, bm13xx::FrameCodec>,
    data_writer: FramedWrite<SerialWriter, bm13xx::FrameCodec>,
    emc2101: Arc<Mutex<Emc2101<BitaxeRawI2c>>>,
    tps546: Arc<Mutex<Tps546<BitaxeRawI2c>>>,
    regulator: Regulator,
    reset_line: BitaxeResetLine,
    serial_number: Option<String>,
}

impl BitaxeDevice {
    /// Claims the USB device and assembles the board's hardware.
    async fn attach(device: &UsbDeviceInfo, firmware: Firmware) -> Result<Self> {
        let serial_ports = device.get_serial_ports(2).await?;

        debug!(
            serial = ?device.serial_number,
            control = %serial_ports[0],
            data = %serial_ports[1],
            "Opening Bitaxe Gamma serial ports"
        );

        // Open control port, create management channel and I2C bus
        let control_port = tokio_serial::new(&serial_ports[0], 115200).open_native_async()?;
        let control_channel = ControlChannel::new(control_port, firmware.response_format());
        let mut i2c = BitaxeRawI2c::new(control_channel.clone());

        // Open data port for chip communication
        let data_stream =
            SerialStream::new(&serial_ports[1], 115200).context("failed to open data port")?;
        let (data_reader, data_writer, _data_control) = data_stream.split();
        let tracing_reader = TracingReader::new(data_reader, "Data");
        let data_reader =
            FramedRead::new(tracing_reader, bm13xx::FrameCodec::new(ChipModel::BM1370));
        let data_writer = FramedWrite::new(data_writer, bm13xx::FrameCodec::new(ChipModel::BM1370));

        // Get reset pin
        const ASIC_RESET_PIN: u8 = 0;
        let mut gpio_controller = BitaxeRawGpioController::new(control_channel);
        let mut reset_pin = gpio_controller.pin(ASIC_RESET_PIN).await?;

        // Hold ASIC in reset; the hash thread releases it at first
        // task assignment
        reset_pin.write(PinValue::Low).await?;

        // Initialize peripherals
        i2c.set_frequency(100_000).await?;

        let emc2101 = Arc::new(Mutex::new(init_fan_controller(i2c.clone()).await?));
        let tps546 = Arc::new(Mutex::new(init_power_controller(i2c.clone()).await?));
        let regulator = Regulator::new(
            Box::new(Tps546Regulator::new(tps546.clone())),
            core_rail_constraints(),
        );

        let reset_line = BitaxeResetLine {
            nrst_pin: reset_pin,
            released_since: Arc::new(StdMutex::new(None)),
        };

        Ok(Self {
            data_reader,
            data_writer,
            emc2101,
            tps546,
            regulator,
            reset_line,
            serial_number: device.serial_number.clone(),
        })
    }

    /// Spawns the board monitor task.
    fn spawn_monitor(
        &self,
        attrs: BitaxeAttributes,
        thread_shutdown: watch::Sender<()>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let monitor = BitaxeMonitor {
            emc2101: self.emc2101.clone(),
            tps546: self.tps546.clone(),
            regulator: self.regulator.clone(),
            attrs,
            thread_shutdown,
            board_serial: self.serial_number.clone(),
            bad_thermal_count: 0,
            reset_line: self.reset_line.clone(),
        };
        tokio::spawn(monitor.run(cancel))
    }
}

/// Internal state owned by the board monitor task.
///
/// The device assembles this and moves it into the spawned task.
struct BitaxeMonitor {
    emc2101: Arc<Mutex<Emc2101<BitaxeRawI2c>>>,

    /// Core rail regulator handle used for telemetry reads.
    tps546: Arc<Mutex<Tps546<BitaxeRawI2c>>>,

    /// The core rail's regulator, which the shutdown turns off.
    regulator: Regulator,

    /// Board systree attributes for publishing telemetry and reading
    /// client settings.
    attrs: BitaxeAttributes,

    /// Shutdown signal to the hash threads. A send requests
    /// shutdown; a thread's exit drops its receiver.
    thread_shutdown: watch::Sender<()>,
    board_serial: Option<String>,
    /// Consecutive bad thermal readings (I2C error, out-of-range, or
    /// above emergency threshold). Triggers emergency shutdown.
    bad_thermal_count: u32,
    reset_line: BitaxeResetLine,
}

impl BitaxeMonitor {
    async fn run(mut self, cancel: CancellationToken) {
        let mut tick = time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_log = Instant::now();

        // Subscribe before reading so a write between the two wakes
        // the select loop instead of going unseen.
        let mut fan_duty = self.attrs.fan.target_duty.subscribe();
        let asked = *fan_duty.borrow_and_update();
        self.apply_fan_duty(asked).await;

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(e) = self.monitor_tick(&mut last_log).await {
                        error!(error = %e, "Board monitor failed");
                        self.shutdown().await;
                        return;
                    }
                }
                Ok(()) = fan_duty.changed() => {
                    let asked = *fan_duty.borrow_and_update();
                    self.apply_fan_duty(asked).await;
                }
                _ = cancel.cancelled() => {
                    self.shutdown().await;
                    if let Err(e) = self.emc2101.lock().await.set_fan_speed(Percent::new_clamped(25)).await {
                        warn!("Failed to reduce fan speed: {}", e);
                    }
                    return;
                }
            }
        }
    }

    /// Applies the configured fan duty cycle, or [`DEFAULT_FAN_DUTY`]
    /// when unset.
    async fn apply_fan_duty(&mut self, target: Option<Ratio>) {
        let asked = target.unwrap_or(DEFAULT_FAN_DUTY);
        let speed = Percent::new_clamped(asked.percent() as u8);
        match self.emc2101.lock().await.set_fan_speed(speed).await {
            Ok(()) => debug!(%asked, "Fan duty set"),
            Err(e) => warn!(%asked, error = %e, "Failed to set the fan duty"),
        }
    }

    /// Run one monitoring cycle. Returns `Err` on thermal emergency.
    ///
    /// Reads all sensors, classifies the temperature reading, publishes
    /// telemetry, and logs a periodic summary.
    ///
    /// Temperature readings fall into four categories:
    /// - I2C errors or diode faults: no temperature available.
    /// - Out of plausible range (outside 0..120 C): implausible,
    ///   treated as a bad reading.
    /// - Above the emergency threshold: valid but dangerous.
    /// - Normal: valid and safe, resets the bad-reading counter.
    ///
    /// Any category except normal increments a consecutive
    /// bad-reading counter. After BAD_READING_LIMIT consecutive
    /// bad readings, the board shuts down.
    async fn monitor_tick(&mut self, last_log: &mut Instant) -> Result<()> {
        // Read all sensors in one pass
        let (raw_temp, fan_percent, fan_rpm) = {
            let mut fan = self.emc2101.lock().await;
            (
                fan.get_external_temperature().await,
                fan.get_fan_speed().await.ok().map(u8::from),
                fan.get_rpm().await.ok(),
            )
        };

        let core = self.tps546.lock().await.read_telemetry().await;

        const EXPECTED_MIN_C: f32 = 0.0;
        const EXPECTED_MAX_C: f32 = 120.0;
        const EMERGENCY_TEMP_C: f32 = 80.0;
        const BAD_READING_LIMIT: u32 = 3;
        // The EMC2101 measures temperature via a diode on the ASIC
        // die. When the ASIC comes out of reset, the resulting
        // electrical transient corrupts the first few ADC conversions.
        // Wait for the measurement to settle before trusting readings.
        const DIODE_SETTLE: Duration = Duration::from_millis(500);
        let diode_ready = self
            .reset_line
            .released_since()
            .context("failed to read reset line state")?
            .is_some_and(|since| since.elapsed() >= DIODE_SETTLE);
        let asic_temp = if diode_ready {
            match raw_temp {
                Ok(t) if !(EXPECTED_MIN_C..=EXPECTED_MAX_C).contains(&t) => {
                    self.bad_thermal_count += 1;
                    trace!(temp_c = t, "Discarding out-of-range temperature reading");
                    None
                }
                Ok(t) if t >= EMERGENCY_TEMP_C => {
                    self.bad_thermal_count += 1;
                    warn!(
                        temp_c = t,
                        consecutive = self.bad_thermal_count,
                        "Temperature above emergency threshold"
                    );
                    Some(t)
                }
                Ok(t) => {
                    self.bad_thermal_count = 0;
                    Some(t)
                }
                Err(e) => {
                    self.bad_thermal_count += 1;
                    warn!("Temperature read failed: {}", e);
                    None
                }
            }
        } else {
            self.bad_thermal_count = 0;
            None
        };

        // Publish all readings under one write guard so snapshots
        // never mix values from different passes. Failed reads publish
        // `None` instead of leaving stale values in the tree.
        {
            let mut published = self.attrs.write();
            published.set(
                &self.attrs.chip_0_temperature,
                asic_temp.map(Temperature::from_celsius),
            );
            self.attrs.core.publish(&mut published, &core);
            published.set(&self.attrs.fan.rpm, fan_rpm);
            published.set(
                &self.attrs.fan.duty,
                fan_percent.map(|p| Ratio::from_percent(p as f32)),
            );
        }

        // Without reliable temperature readings we cannot operate
        // safely. Shut down the board.
        if self.bad_thermal_count >= BAD_READING_LIMIT {
            error!(
                consecutive = self.bad_thermal_count,
                "THERMAL EMERGENCY: shutting down board"
            );
            if let Err(e) = self.emc2101.lock().await.set_fan_speed(Percent::FULL).await {
                error!("Failed to set fan speed: {}", e);
            }
            bail!(
                "thermal emergency after {} consecutive bad readings",
                self.bad_thermal_count
            );
        }

        // Periodic log
        const LOG_INTERVAL: Duration = Duration::from_secs(30);
        if last_log.elapsed() >= LOG_INTERVAL {
            *last_log = Instant::now();
            info!(
                board = MODEL.name,
                serial = ?self.board_serial,
                asic_temp_c = ?asic_temp,
                fan_percent = ?fan_percent,
                fan_rpm = ?fan_rpm,
                vr_temp_c = ?core.temperature.map(Temperature::as_degrees_c),
                power_w = ?core.power.map(|p| p.watts()),
                current_a = ?core.current.map(|c| c.amperes()),
                vin_v = ?core.input_voltage.map(|v| v.volts()),
                vout_v = ?core.voltage.map(|v| v.volts()),
                "Board status"
            );
        }

        Ok(())
    }

    async fn shutdown(&mut self) {
        // The thread drops its shutdown receiver on exit, after
        // disabling the chain, so closed() means it has finished.
        // A failed send means it is already gone.
        const THREAD_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
        let _ = self.thread_shutdown.send(());
        if time::timeout(THREAD_EXIT_TIMEOUT, self.thread_shutdown.closed())
            .await
            .is_err()
        {
            warn!("Timed out waiting for thread to exit");
        }

        if let Err(e) = self.reset_line.assert().await {
            warn!("Failed to hold chips in reset: {}", e);
        }

        // Through the regulator and not the chip, so the regulator
        // knows that the output is off
        match self.regulator.force_disable().await {
            Ok(()) => debug!("Core voltage turned off"),
            Err(e) => warn!("Failed to disable output: {e}"),
        }
    }
}

async fn init_fan_controller(i2c: BitaxeRawI2c) -> Result<Emc2101<BitaxeRawI2c>> {
    let config = Emc2101Config {
        // ESP-Miner's Gamma calibration: ideality 1.0319, beta fixed at 0.11
        diode_calibration: DiodeCalibration::Registers {
            ideality: 0x24,
            beta: 0x00,
        },
    };
    let mut fan = Emc2101::new(i2c, config);
    fan.init().await.context("EMC2101 init failed")?;
    fan.set_fan_speed(Percent::FULL)
        .await
        .context("failed to set initial fan speed")?;
    debug!("Fan speed set to 100%");
    Ok(fan)
}

/// Returns what the core rail's regulator can do on this board.
///
/// The timing is the regulator chip's configuration, and the range
/// is the board's limits, which are narrower than the chip's.
fn core_rail_constraints() -> Constraints {
    Constraints {
        voltage: CORE_VOLTAGE_LIMITS,
        ..power_controller_config().constraints()
    }
}

/// Returns the TPS546 configuration for the core power rail.
fn power_controller_config() -> Tps546Config {
    Tps546Config {
        phase: 0x00,
        frequency_switch_khz: 650,

        vin_on: Voltage::from_volts(4.8),
        vin_off: Voltage::from_volts(4.5),
        vin_uv_warn_limit: Voltage::from_volts(0.0), // Disabled due to TI bug
        vin_ov_fault_limit: Voltage::from_volts(6.5),
        vin_ov_fault_response: 0xB7,

        vout_scale_loop: 0.25,
        vout_min: Voltage::from_volts(1.0),
        vout_max: Voltage::from_volts(2.0),
        vout_command: Voltage::from_volts(1.15),
        // Chip hardware default
        vout_transition_rate: 1.0,

        vout_ov_fault_limit: Ratio::from_factor(1.25),
        vout_ov_warn_limit: Ratio::from_factor(1.16),
        vout_margin_high: Ratio::from_factor(1.10),
        vout_margin_low: Ratio::from_factor(0.90),
        vout_uv_warn_limit: Ratio::from_factor(0.90),
        vout_uv_fault_limit: Ratio::from_factor(0.75),
        vout_ov_fault_response: None,
        vout_uv_fault_response: None,

        iout_oc_warn_limit: 25.0,
        iout_oc_fault_limit: 30.0,
        iout_oc_fault_response: 0xC0,

        ot_warn_limit: 105,
        ot_fault_limit: 145,
        ot_fault_response: 0xFF,

        ton_delay: 0,
        ton_rise: 3,
        ton_max_fault_limit: 0,
        ton_max_fault_response: 0x3B,
        toff_delay: 0,
        toff_fall: 0,

        pin_detect_override: 0xFFFF,
        // Board hardware does not drive the regulator control pin.
        obey_control_pin: false,
        power_stage: None,
    }
}

async fn init_power_controller(i2c: BitaxeRawI2c) -> Result<Tps546<BitaxeRawI2c>> {
    let mut tps546 = Tps546::new(i2c, power_controller_config());

    tps546
        .init()
        .await
        .context("power controller init failed")?;

    time::sleep(Duration::from_millis(100)).await;

    const DEFAULT_VOUT: Voltage = Voltage::from_volts(1.15);
    tps546
        .set_vout_target(DEFAULT_VOUT)
        .await
        .context("failed to set core voltage target")?;
    tps546
        .clear_faults()
        .await
        .context("failed to clear faults")?;

    if let Err(e) = tps546.dump_configuration().await {
        warn!("Failed to dump TPS546 configuration: {}", e);
    }

    Ok(tps546)
}

/// GPIO-driven chip reset line that records when reset was last
/// released.
#[derive(Clone)]
struct BitaxeResetLine {
    nrst_pin: BitaxeRawGpioPin,
    released_since: Arc<StdMutex<Option<Instant>>>,
}

impl BitaxeResetLine {
    /// When reset was last released, or `None` while reset is
    /// asserted. Safe to call from another task.
    fn released_since(&self) -> Result<Option<Instant>> {
        self.released_since
            .lock()
            .map(|guard| *guard)
            .map_err(|_| anyhow!("reset line state lock poisoned"))
    }
}

#[async_trait]
impl ResetLine for BitaxeResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::Low)
            .await
            .map_err(|e| anyhow!("failed to assert reset: {}", e))?;
        *self
            .released_since
            .lock()
            .map_err(|_| anyhow!("reset line state lock poisoned"))? = None;
        Ok(())
    }

    async fn release(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::High)
            .await
            .map_err(|e| anyhow!("failed to release reset: {}", e))?;
        *self
            .released_since
            .lock()
            .map_err(|_| anyhow!("reset line state lock poisoned"))? = Some(Instant::now());
        Ok(())
    }
}
/// A wrapper around AsyncRead that traces raw bytes as they're read.
struct TracingReader<R> {
    inner: R,
    name: &'static str,
}

impl<R: AsyncRead + Unpin> TracingReader<R> {
    fn new(inner: R, name: &'static str) -> Self {
        Self { inner, name }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for TracingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before_len = buf.filled().len();

        let result = Pin::new(&mut self.inner).poll_read(cx, buf);

        if let Poll::Ready(Ok(())) = &result {
            let after_len = buf.filled().len();
            if after_len > before_len {
                let new_bytes = &buf.filled()[before_len..after_len];
                trace!(
                    "{} RX: {} bytes => {:02x?}",
                    self.name,
                    new_bytes.len(),
                    new_bytes
                );
            }
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backplane::BoardRegistry;

    fn osmu_device(vid: u16, pid: u16, product: &str) -> UsbDeviceInfo {
        UsbDeviceInfo {
            vid,
            pid,
            manufacturer: Some("OSMU".to_string()),
            product: Some(product.to_string()),
            ..Default::default()
        }
    }

    fn bitaxe_raw_device() -> UsbDeviceInfo {
        osmu_device(0xc0de, 0xcafe, "Bitaxe")
    }

    fn rhapd_device() -> UsbDeviceInfo {
        osmu_device(0x1209, 0x6102, "Bitaxe Gamma RHAP-D")
    }

    #[test]
    fn registry_finds_both_firmwares() {
        for device in [bitaxe_raw_device(), rhapd_device()] {
            let desc = BoardRegistry
                .find_descriptor(&device)
                .unwrap_or_else(|| panic!("no descriptor for {device:?}"));
            assert_eq!(desc.name, "Bitaxe Gamma");
        }
    }

    #[test]
    fn registry_ignores_other_osmu_products() {
        let device = osmu_device(0x1209, 0x6102, "Bitaxe Ultra");
        assert!(BoardRegistry.find_descriptor(&device).is_none());
    }

    #[test]
    fn registry_ignores_rhapd_string_on_foreign_ids() {
        let device = osmu_device(0xc0de, 0xcafe, "Bitaxe Gamma RHAP-D");
        assert!(BoardRegistry.find_descriptor(&device).is_none());
    }
}
