use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use std::{fmt, ops::RangeInclusive, sync::Arc, time::Duration};
use tokio::{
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
            peripherals::{self, BoardPeripherals, ResetLine},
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
    systree::{Cursor, Fault, Report, Setting, WriteGuard},
    tracing::prelude::*,
    transport::{
        UsbDeviceInfo,
        serial::{SerialReader, SerialStream, SerialWriter, TracingReader},
    },
    types::{Ratio, Temperature, Voltage},
};

use super::{
    BackplaneConnector, BoardAttributes, BoardInfo, BoardModel, BoardShutdown, ShutdownReason,
    attributes::fault_temperature,
    fault::{BadPasses, BoardFault, CHIP_0, FaultLatch, ThermalStop, cool_enough},
    pattern::{Match, StringMatch},
    shutdown::ChainShutdown,
};

/// Board model reported by the Bitaxe Gamma.
const MODEL: BoardModel = BoardModel {
    name: "Bitaxe Gamma",
    key: "bitaxe-gamma",
};

/// Allowed output voltage range for the core power rail.
///
/// Matches the TPS546 `VOUT_MIN` and `VOUT_MAX` limits programmed into
/// hardware so neither software nor PMBus can drive the BM1370 above
/// 1.3 V.
const CORE_VOLTAGE_LIMITS: RangeInclusive<Voltage> =
    Voltage::from_volts(1.0)..=Voltage::from_volts(1.3);

/// Default fan duty cycle applied when no target is configured.
///
/// Without a thermal control loop, an unset target runs the fan at
/// full speed.
const DEFAULT_FAN_DUTY: Ratio = Ratio::from_percent(100.0);

/// Built-in chip diode fault temperature.
///
/// The board stops its hash chain when the chip diode reaches this
/// temperature. Clients may lower the threshold but cannot raise it
/// above this limit.
const CHIP_FAULT: Temperature = Temperature::from_celsius(80.0);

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

    let (board, claim) = BoardAttributes::attach_usb(&boards, MODEL, &device);
    let thread_name = board.thread_name("Bitaxe-Gamma");
    let (attrs, mut client_request) = BitaxeAttributes::attach(board.clone(), &hardware.regulator);
    let (latch, run_signal) = FaultLatch::new(board.clone(), attrs.fault.clone());

    let info = BoardInfo {
        model: MODEL.name.to_string(),
        key: board.key().to_string(),
        serial_number: device.serial_number.clone(),
    };

    // Apply configured voltage bounds before starting the hash thread
    // or spawning the follower task.
    client_request.apply_initial().await;

    let cancel = CancellationToken::new();
    let monitor_handle = hardware.spawn_monitor(attrs, latch, cancel.clone());

    // Track client voltage bounds as a separate regulator consumer
    // alongside the hash thread until board shutdown.
    let client_request_handle = tokio::spawn(client_request.follow(cancel.clone()));

    let BitaxeDevice {
        data_reader,
        data_writer,
        emc2101,
        reset_line,
        regulator,
        ..
    } = hardware;
    let chain = ChainShutdown::new(
        thread_shutdown_tx,
        Box::new(reset_line.clone()),
        regulator.clone(),
    );

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line),
        regulator: regulator.consumer("hash thread"),
        power_ceiling: peripherals::unlimited_power(),
        run_signal,
    };

    let chip = chip_config::bm1370();
    let sys_thread = board.cursor().child("threads").child("0");
    let thread_attrs = ThreadAttributes::attach(&sys_thread);

    let thread = BM13xxThread::new(
        thread_name,
        thread_attrs,
        chip,
        TopologySpec::single_domain(1),
        data_reader,
        data_writer,
        peripherals,
        thread_shutdown_rx,
    );
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let shutdown: BoardShutdown = Box::new(move |reason| {
        Box::pin(async move {
            cancel.cancel();
            let _ = monitor_handle.await;
            let _ = client_request_handle.await;
            chain.run(reason).await;

            if reason == ShutdownReason::Graceful {
                // Reduce fan speed only after the chips are powered off
                let quiet = Percent::new_clamped(25);
                if let Err(e) = emc2101.lock().await.set_fan_speed(quiet).await {
                    warn!("Failed to reduce fan speed: {}", e);
                }
            }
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

    /// Chip temperature threshold that stops the hash chain.
    ///
    /// Uses no `target_` prefix because nothing regulates temperature
    /// toward this limit.
    chip_fault: Setting<Temperature>,

    /// Active thermal fault reason, or `null` while the chain may run.
    ///
    /// Clearing this attribute allows the hash chain to resume.
    fault: Fault<BoardFault>,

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
    ///
    /// The fault-clear validator rejects clears while the chip diode
    /// reads at or above `chip_fault`. Because a thermal stop asserts
    /// reset and the diode cannot be read in reset, the check only
    /// blocks clears when a reading is still available.
    fn attach(board: BoardAttributes, regulator: &Regulator) -> (Self, ClientRequest) {
        let sys = board.cursor().clone();
        let thread = sys.child("threads").child("0");
        let (core, client_request) =
            RegulatorAttributes::attach(&sys.child("regulators").child("core"), regulator);
        let chip_0_temperature = thread.child("chips").child("0").report("temperature", None);
        let chip_fault = fault_temperature(&thread, "chip_temperature_fault", CHIP_FAULT);

        let attributes = Self {
            fault: sys.fault_checked("fault", &board.status, {
                let (chip, chip_fault) = (chip_0_temperature.clone(), chip_fault.clone());
                move || cool_enough(CHIP_0, chip.get(), chip_fault.get())
            }),
            chip_0_temperature,
            chip_fault,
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
}

impl BitaxeDevice {
    /// Claims the USB device and assembles the board's hardware.
    async fn attach(device: &UsbDeviceInfo, firmware: Firmware) -> Result<Self> {
        let serial_ports = device.get_serial_ports(2).await?;

        debug!(
            serial = ?device.serial_number,
            firmware = %firmware,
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
            released_since: Arc::new(parking_lot::Mutex::new(None)),
        };

        Ok(Self {
            data_reader,
            data_writer,
            emc2101,
            tps546,
            regulator,
            reset_line,
        })
    }

    /// Spawns the board monitor task.
    fn spawn_monitor(
        &self,
        attrs: BitaxeAttributes,
        latch: FaultLatch,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let monitor = BitaxeMonitor {
            emc2101: self.emc2101.clone(),
            tps546: self.tps546.clone(),
            attrs,
            latch,
            bad_passes: BadPasses::default(),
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

    /// Board systree attributes for publishing telemetry and reading
    /// client settings.
    attrs: BitaxeAttributes,

    /// Latch coordinating thermal faults with the hash thread run
    /// signal.
    latch: FaultLatch,

    /// Counter for consecutive bad thermal monitor passes.
    bad_passes: BadPasses,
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
                    if let Some(stop) = self.monitor_tick(&mut last_log).await {
                        self.thermal_stop(stop).await;
                    }
                }
                Ok(()) = fan_duty.changed() => {
                    let asked = *fan_duty.borrow_and_update();
                    self.apply_fan_duty(asked).await;
                }
                _ = self.latch.cleared() => {
                    self.bad_passes.reset();
                    // Restore configured fan duty after thermal stop
                    // forced full speed.
                    let asked = *fan_duty.borrow_and_update();
                    self.apply_fan_duty(asked).await;
                }
                _ = cancel.cancelled() => return,
            }
        }
    }

    /// Applies the configured fan duty cycle, or [`DEFAULT_FAN_DUTY`]
    /// when unset.
    async fn apply_fan_duty(&mut self, target: Option<Ratio>) {
        let asked = target.unwrap_or(DEFAULT_FAN_DUTY);
        let speed = Percent::new_clamped(asked.percent().round() as u8);
        match self.emc2101.lock().await.set_fan_speed(speed).await {
            Ok(()) => debug!(%asked, "Fan duty set"),
            Err(e) => warn!(%asked, error = %e, "Failed to set the fan duty"),
        }
    }

    /// Latches a thermal stop and sets the fan to full speed.
    ///
    /// Only forces full speed on the transition into the faulted state
    /// so subsequent faulted ticks do not overwrite a client fan
    /// setting or repeat I2C writes. Full speed remains active until a
    /// client writes a new fan duty or clears the fault.
    async fn thermal_stop(&mut self, stop: ThermalStop) {
        if !self.latch.stop(stop) {
            return;
        }
        if let Err(e) = self.emc2101.lock().await.set_fan_speed(Percent::FULL).await {
            error!("Failed to set fan speed: {}", e);
        }
    }

    /// Runs one monitoring pass and returns any triggered thermal stop.
    ///
    /// Reads all sensors, publishes readings to the systree, and logs
    /// a periodic summary. Monitoring continues while faulted so
    /// systree values stay current with the chain off.
    ///
    /// The ASIC diode reports a temperature only after settling and
    /// only within 0--120 C. Failed or out-of-range reads publish
    /// `null`. While the board is not faulted, [`judge_pass`]
    /// evaluates the reading for a thermal stop.
    async fn monitor_tick(&mut self, last_log: &mut Instant) -> Option<ThermalStop> {
        // Read all sensors in one pass
        let (raw_temp, fan_percent, fan_rpm) = {
            let mut fan = self.emc2101.lock().await;
            (
                fan.get_external_temperature().await,
                fan.get_fan_speed().await.ok().map(u8::from),
                fan.get_rpm().await.ok(),
            )
        };

        let core = self.tps546.lock().await.read_telemetry().await.readings;

        const EXPECTED_MIN_C: f32 = 0.0;
        const EXPECTED_MAX_C: f32 = 120.0;
        // The EMC2101 measures temperature via a diode on the ASIC
        // die. When the ASIC comes out of reset, the resulting
        // electrical transient corrupts the first few ADC conversions.
        // Wait for the measurement to settle before trusting readings.
        const DIODE_SETTLE: Duration = Duration::from_millis(500);
        let diode_ready = self
            .reset_line
            .released_since()
            .is_some_and(|since| since.elapsed() >= DIODE_SETTLE);
        let asic_temp = if diode_ready {
            match raw_temp {
                Ok(t) if !(EXPECTED_MIN_C..=EXPECTED_MAX_C).contains(&t) => {
                    trace!(temp_c = t, "Discarding out-of-range temperature reading");
                    None
                }
                Ok(t) => Some(t),
                Err(e) => {
                    warn!("Temperature read failed: {}", e);
                    None
                }
            }
        } else {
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

        let found = if self.latch.is_faulted() {
            None
        } else {
            judge_pass(
                &mut self.bad_passes,
                diode_ready,
                asic_temp.map(Temperature::from_celsius),
                self.attrs.chip_fault.get(),
            )
        };

        // Periodic log
        const LOG_INTERVAL: Duration = Duration::from_secs(30);
        if last_log.elapsed() >= LOG_INTERVAL {
            *last_log = Instant::now();
            info!(
                board = %self.attrs.board.key(),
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

        found
    }
}

/// Evaluates a monitor pass and returns a thermal stop if required.
///
/// `chip` is the diode temperature, or `None` when the read failed or
/// fell outside the plausible range. A pass is bad when `chip` is at
/// or above `chip_fault`, or when `chip` is `None`. Because each pass
/// takes a single unaveraged conversion, [`BadPasses`] requires
/// consecutive bad passes before returning a stop. Passes taken while
/// `diode_ready` is false (chip in reset or settling) reset the count.
fn judge_pass(
    bad_passes: &mut BadPasses,
    diode_ready: bool,
    chip: Option<Temperature>,
    chip_fault: Temperature,
) -> Option<ThermalStop> {
    let bad = match chip {
        _ if !diode_ready => None,
        Some(chip) if chip >= chip_fault => Some(ThermalStop::over(CHIP_0, chip, chip_fault)),
        Some(_) => None,
        None => Some(ThermalStop::unknown(CHIP_0, chip_fault)),
    };
    bad_passes.count(bad)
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

/// Returns the core rail regulator constraints derived from the
/// TPS546 configuration.
fn core_rail_constraints() -> Constraints {
    power_controller_config().constraints()
}

/// Returns the TPS546 configuration for the core power rail.
fn power_controller_config() -> Tps546Config {
    Tps546Config {
        phase: 0x00,
        frequency_switch_khz: 650,

        vin_on: Voltage::from_volts(4.8),
        vin_off: Voltage::from_volts(4.5),
        vin_uv_warn_limit: None, // Disabled due to TI bug
        vin_ov_fault_limit: Voltage::from_volts(6.5),
        vin_ov_fault_response: 0xB7,

        vout_scale_loop: 0.25,
        vout_min: *CORE_VOLTAGE_LIMITS.start(),
        vout_max: *CORE_VOLTAGE_LIMITS.end(),
        vout_command: Voltage::from_volts(1.15),
        // Chip hardware default
        vout_transition_rate: 1.0,

        vout_ov_fault_limit: Ratio::from_factor(1.25),
        vout_ov_warn_limit: Ratio::from_factor(1.16),
        vout_margin_high: Ratio::from_factor(1.10),
        vout_margin_low: Ratio::from_factor(0.90),
        vout_uv_warn_limit: Ratio::from_factor(0.90),
        vout_uv_fault_limit: Ratio::from_factor(0.75),
        vout_ov_fault_response: Some(0xB7),
        vout_uv_fault_response: Some(0xB7),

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
    released_since: Arc<parking_lot::Mutex<Option<Instant>>>,
}

impl BitaxeResetLine {
    /// When reset was last released, or `None` while reset is
    /// asserted. Safe to call from another task.
    fn released_since(&self) -> Option<Instant> {
        *self.released_since.lock()
    }
}

#[async_trait]
impl ResetLine for BitaxeResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::Low)
            .await
            .map_err(|e| anyhow!("failed to assert reset: {}", e))?;
        *self.released_since.lock() = None;
        Ok(())
    }

    async fn release(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::High)
            .await
            .map_err(|e| anyhow!("failed to release reset: {}", e))?;
        *self.released_since.lock() = Some(Instant::now());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::backplane::BoardRegistry;
    use crate::board::testing::BoardInTree;
    use crate::regulator::fake::FakeChip;
    use crate::systree::MemberStatus;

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

    #[test]
    fn power_controller_config_enforces_board_voltage_limits_and_fault_responses() {
        let cfg = power_controller_config();
        assert_eq!(cfg.vout_min, *CORE_VOLTAGE_LIMITS.start());
        assert_eq!(cfg.vout_max, *CORE_VOLTAGE_LIMITS.end());
        assert_eq!(cfg.vout_ov_fault_response, Some(0xB7));
        assert_eq!(cfg.vout_uv_fault_response, Some(0xB7));
        assert_eq!(cfg.vin_uv_warn_limit, None);
    }

    #[tokio::test]
    async fn reset_line_tracks_assert_and_release() {
        use crate::board::testing::FakeFirmware;

        let firmware = FakeFirmware::default();
        let channel = firmware.start();
        let mut gpio = BitaxeRawGpioController::new(channel);
        let mut line = BitaxeResetLine {
            nrst_pin: gpio.pin(0).await.expect("a pin handle"),
            released_since: Arc::new(parking_lot::Mutex::new(None)),
        };

        assert_eq!(line.released_since(), None);
        line.release().await.expect("release succeeds");
        assert!(line.released_since().is_some());
        line.assert().await.expect("assert succeeds");
        assert_eq!(line.released_since(), None);
    }

    /// Test harness pairing Bitaxe attributes with a systree and
    /// default configuration.
    struct Board {
        tree: BoardInTree,
        attrs: BitaxeAttributes,
        _client_request: ClientRequest,
    }

    impl Board {
        fn attach() -> Self {
            let tree = BoardInTree::attach(MODEL);
            let regulator = Regulator::new(Box::new(FakeChip::default()), core_rail_constraints());
            let (attrs, client_request) = BitaxeAttributes::attach(tree.board.clone(), &regulator);
            Self {
                tree,
                attrs,
                _client_request: client_request,
            }
        }

        /// Publishes a chip temperature and raises an over-temperature
        /// fault.
        fn stop_with_chip_at(&self, degrees: f32) {
            let mut stopped = self.attrs.write();
            let chip = Some(Temperature::from_celsius(degrees));
            stopped.set(&self.attrs.chip_0_temperature, chip);
            stopped.raise(&self.attrs.fault, BoardFault::OverTemperature);
        }

        /// Publishes a chip temperature reading to the systree.
        fn publish_chip(&self, degrees: f32) {
            let chip = Some(Temperature::from_celsius(degrees));
            self.attrs.write().set(&self.attrs.chip_0_temperature, chip);
        }

        /// Returns the board's active fault and presence status.
        fn state(&self) -> (Option<BoardFault>, MemberStatus) {
            (self.attrs.fault.get(), self.attrs.board.status.get())
        }
    }

    #[test]
    fn a_clear_is_refused_while_the_chip_reads_at_the_fault_temperature_in_effect() {
        let board = Board::attach();
        board
            .tree
            .store(&[("threads/0/chip_temperature_fault_c", json!(60.0))])
            .expect("a lower fault temperature");
        board.stop_with_chip_at(60.0);

        let reason = board
            .tree
            .clear()
            .expect_err("a chip at its fault temperature");

        assert!(reason.contains("chip 0 reads 60.0 C"), "{reason}");
        assert_eq!(
            board.state(),
            (Some(BoardFault::OverTemperature), MemberStatus::Faulted)
        );

        board.publish_chip(59.5);
        board
            .tree
            .clear()
            .expect("a chip under its fault temperature");
        assert_eq!(board.state(), (None, MemberStatus::Present));
    }

    /// Runs a sequence of `(diode_ready, chip_temp_c)` passes through
    /// [`judge_pass`].
    fn judge(run: &[(bool, Option<f32>)]) -> Vec<Option<ThermalStop>> {
        let mut bad_passes = BadPasses::default();
        run.iter()
            .map(|(diode_ready, chip)| {
                let chip = chip.map(Temperature::from_celsius);
                judge_pass(&mut bad_passes, *diode_ready, chip, CHIP_FAULT)
            })
            .collect()
    }

    #[test]
    fn a_chip_at_its_fault_temperature_stops_the_board_on_the_third_pass() {
        let hot = (true, Some(CHIP_FAULT.as_degrees_c()));

        let found = judge(&[hot; 3]);

        let stop = ThermalStop::over(CHIP_0, CHIP_FAULT, CHIP_FAULT);
        assert_eq!(found, [None, None, Some(stop)]);
    }

    #[test]
    fn a_chip_that_does_not_read_stops_the_board_on_the_third_pass() {
        let unread = (true, None);

        let found = judge(&[unread; 3]);

        let stop = ThermalStop::unknown(CHIP_0, CHIP_FAULT);
        assert_eq!(found, [None, None, Some(stop)]);
    }

    #[test]
    fn nothing_counts_while_the_diode_is_not_ready() {
        let hot = Some(CHIP_FAULT.as_degrees_c() + 1.0);

        let found = judge(&[(false, None), (false, hot), (false, None), (false, hot)]);
        assert_eq!(found, [None; 4]);

        // A pass while the diode is not ready resets the consecutive
        // bad-pass count.
        let found = judge(&[(true, hot), (true, hot), (false, None), (true, hot)]);
        assert_eq!(found, [None; 4]);
    }

    /// Monitor task tests backed by [`FakeFirmware`].
    mod monitor {
        use std::time::Duration;

        use serde_json::Value;

        use super::*;
        use crate::asic::bm13xx::peripherals::RunSignal;
        use crate::board::testing::FakeFirmware;
        use crate::peripheral::emc2101::DEFAULT_ADDRESS as EMC2101;

        /// EMC2101 external temperature high-byte register.
        const EXTERNAL_TEMP_HIGH: u8 = 0x01;
        const EXTERNAL_TEMP_LOW: u8 = 0x10;
        const FAN_SETTING: u8 = 0x4C;

        /// Running Bitaxe monitor backed by simulated firmware with a
        /// settled ASIC diode.
        struct Monitored {
            tree: BoardInTree,
            firmware: FakeFirmware,
            run_signal: watch::Receiver<RunSignal>,
            cancel: CancellationToken,
            task: JoinHandle<()>,
            _client_request: ClientRequest,
        }

        impl Monitored {
            /// Starts the monitor with the given chip temperature and
            /// fan duty setting.
            ///
            /// When `stop_first` is `Some`, latches that thermal stop
            /// before starting the monitor task.
            async fn start(
                degrees: u8,
                duty_percent: f64,
                stop_first: Option<ThermalStop>,
            ) -> Self {
                let firmware = FakeFirmware::default();
                firmware.set(EMC2101, EXTERNAL_TEMP_HIGH, &[degrees]);
                firmware.set(EMC2101, EXTERNAL_TEMP_LOW, &[0]);
                let channel = firmware.start();

                let tree = BoardInTree::attach(MODEL);
                let regulator =
                    Regulator::new(Box::new(FakeChip::default()), core_rail_constraints());
                let (attrs, client_request) =
                    BitaxeAttributes::attach(tree.board.clone(), &regulator);
                tree.store(&[("fans/0/target_duty_percent", json!(duty_percent))])
                    .expect("a fan duty");
                let (latch, run_signal) = FaultLatch::new(tree.board.clone(), attrs.fault.clone());
                if let Some(stop) = stop_first {
                    latch.stop(stop);
                }

                let i2c = BitaxeRawI2c::new(channel.clone());
                let mut gpio = BitaxeRawGpioController::new(channel);
                let released = Instant::now() - Duration::from_secs(1);
                let monitor = BitaxeMonitor {
                    emc2101: Arc::new(Mutex::new(Emc2101::new(
                        i2c.clone(),
                        Emc2101Config {
                            diode_calibration: DiodeCalibration::Uncalibrated,
                        },
                    ))),
                    tps546: Arc::new(Mutex::new(Tps546::new(i2c, power_controller_config()))),
                    attrs,
                    latch,
                    bad_passes: BadPasses::default(),
                    reset_line: BitaxeResetLine {
                        nrst_pin: gpio.pin(0).await.expect("a pin handle"),
                        released_since: Arc::new(parking_lot::Mutex::new(Some(released))),
                    },
                };
                let cancel = CancellationToken::new();
                let task = tokio::spawn(monitor.run(cancel.clone()));

                Self {
                    tree,
                    firmware,
                    run_signal,
                    cancel,
                    task,
                    _client_request: client_request,
                }
            }

            /// Sets the chip temperature returned by the simulated
            /// EMC2101.
            fn chip_reads(&self, degrees: u8) {
                self.firmware.set(EMC2101, EXTERNAL_TEMP_HIGH, &[degrees]);
            }

            /// Waits until the systree value at `name` equals `value`.
            async fn until(&self, name: &str, value: Value) {
                self.wait_for(&format!("{name} to read {value}"), |monitored| {
                    monitored.tree.read(name) == value
                })
                .await;
            }

            /// Waits until the monitor has written the fan duty
            /// `count` times.
            async fn until_fan_writes(&self, count: usize) {
                self.wait_for(&format!("{count} fan writes"), |monitored| {
                    monitored.fan_writes().len() >= count
                })
                .await;
            }

            async fn wait_for(&self, what: &str, done: impl Fn(&Self) -> bool) {
                let waited = time::timeout(Duration::from_secs(60), async {
                    while !done(self) {
                        time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await;
                assert!(waited.is_ok(), "waited in vain for {what}");
            }

            /// Returns the fan duty register bytes written by the
            /// monitor, in order.
            fn fan_writes(&self) -> Vec<u8> {
                let writes = self.firmware.writes_to(EMC2101, FAN_SETTING);
                writes.iter().map(|bytes| bytes[0]).collect()
            }

            /// Cancels and joins the monitor task.
            async fn end(self) {
                self.cancel.cancel();
                self.task.await.expect("the monitor ends");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn the_fan_runs_at_full_at_a_stop_and_at_its_setting_after_a_clear() {
            let hot = CHIP_FAULT.as_degrees_c() as u8 + 10;
            let monitored = Monitored::start(hot, 40.0, None).await;

            monitored.until("fault", json!("over_temperature")).await;
            monitored.until_fan_writes(2).await;
            let writes = monitored.fan_writes();
            let (setting, at_stop) = (writes[0], writes[1]);
            assert!(at_stop > setting, "{writes:?}");

            let cool = CHIP_FAULT.as_degrees_c() as u8 - 20;
            monitored.chip_reads(cool);
            monitored
                .until("threads/0/chips/0/temperature_c", json!(f64::from(cool)))
                .await;
            monitored
                .tree
                .clear()
                .expect("a chip under its fault temperature");
            monitored.until_fan_writes(3).await;

            let writes = monitored.fan_writes();
            assert_eq!(writes, [setting, at_stop, setting]);
            monitored.end().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_pass_while_faulted_publishes_its_readings_and_keeps_the_first_reason() {
            let unread = ThermalStop::unknown(CHIP_0, CHIP_FAULT);
            let hot = CHIP_FAULT.as_degrees_c() as u8 + 10;
            let monitored = Monitored::start(hot, 40.0, Some(unread)).await;

            monitored
                .until("threads/0/chips/0/temperature_c", json!(f64::from(hot)))
                .await;
            // Advance past three 2 s monitor passes.
            time::sleep(Duration::from_secs(10)).await;

            assert_eq!(monitored.tree.read("fault"), json!("temperature_unknown"));
            assert_eq!(*monitored.run_signal.borrow(), RunSignal::Stop);
            monitored.end().await;
        }

        #[tokio::test(start_paused = true)]
        async fn repeated_faulted_ticks_do_not_override_client_fan_duty() {
            let hot = CHIP_FAULT.as_degrees_c() as u8 + 10;
            let monitored = Monitored::start(hot, 40.0, None).await;

            // Wait for the initial stop (writes 40% then 100%).
            monitored.until("fault", json!("over_temperature")).await;
            monitored.until_fan_writes(2).await;

            // Client adjusts fan duty while faulted.
            monitored
                .tree
                .store(&[("fans/0/target_duty_percent", json!(55.0))])
                .expect("client fan duty");
            monitored.until_fan_writes(3).await;
            let writes_after_client = monitored.fan_writes();
            let client_pwm = *writes_after_client.last().unwrap();

            // Additional hot ticks while faulted must not rewrite full
            // fan speed.
            time::sleep(Duration::from_secs(12)).await;

            let writes = monitored.fan_writes();
            assert_eq!(
                writes.len(),
                3,
                "faulted ticks must not rewrite fan duty: {writes:?}"
            );
            assert_eq!(writes[2], client_pwm);
            monitored.end().await;
        }

        #[tokio::test(start_paused = true)]
        async fn clearing_fault_resets_bad_passes_after_hot_faulted_ticks() {
            let unread = ThermalStop::unknown(CHIP_0, CHIP_FAULT);
            let hot = CHIP_FAULT.as_degrees_c() as u8 + 10;
            let cool = CHIP_FAULT.as_degrees_c() as u8 - 20;
            let monitored = Monitored::start(hot, 40.0, Some(unread)).await;

            // Let several hot ticks run while faulted. They must not
            // accumulate bad passes.
            monitored
                .until("threads/0/chips/0/temperature_c", json!(f64::from(hot)))
                .await;
            time::sleep(Duration::from_secs(8)).await;

            // Cool down, wait for reading to update, and clear fault.
            monitored.chip_reads(cool);
            monitored
                .until("threads/0/chips/0/temperature_c", json!(f64::from(cool)))
                .await;
            monitored.tree.clear().expect("clear when cool");
            monitored
                .wait_for("run signal to resume", |m| {
                    *m.run_signal.borrow() == RunSignal::Run
                })
                .await;

            // A single hot pass must not immediately re-trip because
            // three consecutive bad passes are required.
            monitored.chip_reads(hot);
            monitored
                .until("threads/0/chips/0/temperature_c", json!(f64::from(hot)))
                .await;
            assert_eq!(monitored.tree.read("fault"), json!(null));
            assert_eq!(*monitored.run_signal.borrow(), RunSignal::Run);
            monitored.end().await;
        }

        #[tokio::test(start_paused = true)]
        async fn fan_duty_rounds_to_nearest_percent() {
            let cool = CHIP_FAULT.as_degrees_c() as u8 - 20;
            let monitored = Monitored::start(cool, 50.0, None).await;
            monitored.until_fan_writes(1).await;
            let pwm_50 = monitored.fan_writes()[0];

            monitored
                .tree
                .store(&[("fans/0/target_duty_percent", json!(49.6))])
                .expect("fractional fan duty");
            monitored.until_fan_writes(2).await;
            let pwm_49_6 = monitored.fan_writes()[1];

            assert_eq!(pwm_49_6, pwm_50, "49.6% should round to 50%, not truncate");
            monitored.end().await;
        }
    }
}
