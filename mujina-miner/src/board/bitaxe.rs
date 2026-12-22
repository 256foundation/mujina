use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use std::{
    fmt,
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
    api_client::types::{BoardTelemetry, Fan, PowerMeasurement, TemperatureSensor},
    asic::{
        bm13xx::{
            self, chip_config,
            peripherals::{BoardPeripherals, ResetLine},
            register::ChipModel,
            thread::BM13xxThread,
            topology::TopologySpec,
        },
        hash_thread::HashThread,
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
        tps546::{Tps546, Tps546Config, Tps546Regulator},
    },
    tracing::prelude::*,
    transport::{
        UsbDeviceInfo,
        serial::{SerialReader, SerialStream, SerialWriter},
    },
    types::{Ratio, Temperature, Voltage},
};

use super::{
    BackplaneConnector, BoardInfo,
    pattern::{Match, StringMatch},
};

mod fan_controller;
use fan_controller::{FanController, FanControllerConfig};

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
        name: "Bitaxe Gamma",
        create_fn: |device| Box::pin(create_from_usb(device, Firmware::BitaxeRaw)),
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
        name: "Bitaxe Gamma",
        create_fn: |device| Box::pin(create_from_usb(device, Firmware::RhapD)),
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
async fn create_from_usb(device: UsbDeviceInfo, firmware: Firmware) -> Result<BackplaneConnector> {
    let device = BitaxeDevice::attach(device, firmware).await?;

    let (thread_shutdown_tx, thread_shutdown_rx) = watch::channel(());

    let thread_name = match &device.serial_number {
        Some(serial) => format!("Bitaxe-Gamma-{}", &serial[..8.min(serial.len())]),
        None => "Bitaxe-Gamma".to_string(),
    };

    // Telemetry channel seeded with board identity
    let board_name = format!(
        "bitaxe-{}",
        device.serial_number.as_deref().unwrap_or("unknown")
    );
    let initial_state = BoardTelemetry {
        name: board_name.clone(),
        model: "Bitaxe Gamma".into(),
        serial: device.serial_number.clone(),
        ..Default::default()
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let info = BoardInfo {
        model: "Bitaxe Gamma".to_string(),
        firmware_version: Some(firmware.to_string()),
        serial_number: device.serial_number.clone(),
    };

    let cancel = CancellationToken::new();
    let monitor_handle =
        device.spawn_monitor(board_name, thread_shutdown_tx, telemetry_tx, cancel.clone());

    let voltage_regulator = Tps546Regulator::new(device.regulator.clone());

    // The hash thread takes the data port and the reset line
    let BitaxeDevice {
        data_reader,
        data_writer,
        reset_line,
        ..
    } = device;

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line),
        voltage_regulator: Box::new(voltage_regulator),
    };

    let thread = BM13xxThread::new(
        thread_name,
        chip_config::bm1370(),
        TopologySpec::single_domain(1),
        data_reader,
        data_writer,
        peripherals,
        thread_shutdown_rx,
    );
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let shutdown = Box::pin(async move {
        cancel.cancel();
        let _ = monitor_handle.await;
    });

    Ok(BackplaneConnector {
        info,
        threads,
        telemetry_rx,
        shutdown: Some(shutdown),
    })
}

/// The assembled hardware of one Bitaxe Gamma board.
struct BitaxeDevice {
    data_reader: FramedRead<TracingReader<SerialReader>, bm13xx::FrameCodec>,
    data_writer: FramedWrite<SerialWriter, bm13xx::FrameCodec>,
    emc2101: Arc<Mutex<Emc2101<BitaxeRawI2c>>>,
    regulator: Arc<Mutex<Tps546<BitaxeRawI2c>>>,
    reset_line: BitaxeResetLine,
    serial_number: Option<String>,
}

impl BitaxeDevice {
    /// Claims the USB device and assembles the board's hardware.
    async fn attach(device: UsbDeviceInfo, firmware: Firmware) -> Result<Self> {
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
        let regulator = Arc::new(Mutex::new(init_power_controller(i2c.clone()).await?));

        let reset_line = BitaxeResetLine {
            nrst_pin: reset_pin,
            released_since: Arc::new(StdMutex::new(None)),
        };

        Ok(Self {
            data_reader,
            data_writer,
            emc2101,
            regulator,
            reset_line,
            serial_number: device.serial_number,
        })
    }

    /// Spawns the board monitor task.
    fn spawn_monitor(
        &self,
        board_name: String,
        thread_shutdown: watch::Sender<()>,
        telemetry_tx: watch::Sender<BoardTelemetry>,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        let monitor = BitaxeMonitor {
            emc2101: self.emc2101.clone(),
            regulator: self.regulator.clone(),
            thread_shutdown,
            board_name,
            board_model: "Bitaxe Gamma",
            board_serial: self.serial_number.clone(),
            bad_thermal_count: 0,
            reset_line: self.reset_line.clone(),
            fan_controller: FanController::new(FanControllerConfig::default()),
        };
        tokio::spawn(monitor.run(telemetry_tx, cancel))
    }
}

/// Internal state owned by the board monitor task.
///
/// The device assembles this and moves it into the spawned task.
struct BitaxeMonitor {
    emc2101: Arc<Mutex<Emc2101<BitaxeRawI2c>>>,
    regulator: Arc<Mutex<Tps546<BitaxeRawI2c>>>,

    /// Shutdown signal to the hash threads. A send requests
    /// shutdown; a thread's exit drops its receiver.
    thread_shutdown: watch::Sender<()>,
    board_name: String,
    board_model: &'static str,
    board_serial: Option<String>,
    /// Consecutive bad thermal readings (I2C error, out-of-range, or
    /// above emergency threshold). Triggers emergency shutdown.
    bad_thermal_count: u32,
    reset_line: BitaxeResetLine,
    /// PI fan speed controller.
    fan_controller: FanController,
}

impl BitaxeMonitor {
    /// The fan controller's gains are tuned for this interval.
    const TICK_INTERVAL: Duration = Duration::from_secs(2);

    async fn run(mut self, telemetry_tx: watch::Sender<BoardTelemetry>, cancel: CancellationToken) {
        let mut tick = time::interval(Self::TICK_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_log = Instant::now();

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(e) = self.monitor_tick(&telemetry_tx, &mut last_log).await {
                        error!(error = %e, "Board monitor failed");
                        self.shutdown().await;
                        return;
                    }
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
    async fn monitor_tick(
        &mut self,
        tx: &watch::Sender<BoardTelemetry>,
        last_log: &mut Instant,
    ) -> Result<()> {
        // Read all sensors in one pass
        let (raw_temp, fan_percent, fan_rpm) = {
            let mut fan = self.emc2101.lock().await;
            (
                fan.get_external_temperature().await,
                fan.get_fan_speed().await.ok().map(u8::from),
                fan.get_rpm().await.ok(),
            )
        };

        let (vin, vout, iout_ma, power_mw, vr_temp) = {
            let mut reg = self.regulator.lock().await;

            if let Err(e) = reg.check_status().await {
                error!("Power controller fault: {}", e);
                if let Err(e) = reg.clear_faults().await {
                    error!("Failed to clear faults: {}", e);
                }
            }

            (
                reg.get_vin().await.ok(),
                reg.get_vout().await.ok(),
                reg.get_iout().await.ok(),
                reg.get_power().await.ok(),
                reg.get_temperature().await.ok(),
            )
        };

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

        // Fail safe with full fan when the temperature is in doubt. The
        // controller still sees valid readings so it resumes from
        // current state when the override ends.
        let fan_target = match asic_temp {
            Some(t) => {
                let speed = self.fan_controller.update_speed(t, Self::TICK_INTERVAL);
                Some(if t >= EMERGENCY_TEMP_C {
                    Percent::FULL
                } else {
                    speed
                })
            }
            None if diode_ready => Some(Percent::FULL),
            None => None,
        };
        if let Some(speed) = fan_target
            && let Err(e) = self.emc2101.lock().await.set_fan_speed(speed).await
        {
            warn!("Failed to set fan speed: {}", e);
        }

        // Publish telemetry
        let _ = tx.send(BoardTelemetry {
            name: self.board_name.clone(),
            model: self.board_model.into(),
            serial: self.board_serial.clone(),
            fans: vec![Fan {
                name: "fan".into(),
                rpm: fan_rpm,
                percent: fan_percent,
                target_percent: fan_target.map(u8::from),
            }],
            temperatures: vec![
                TemperatureSensor {
                    name: "asic".into(),
                    temperature: asic_temp.map(Temperature::from_celsius),
                },
                TemperatureSensor {
                    name: "vr".into(),
                    temperature: vr_temp.map(|t| Temperature::from_celsius(t as f32)),
                },
            ],
            powers: vec![
                PowerMeasurement {
                    name: "input".into(),
                    voltage_v: vin.map(|v| v.volts()),
                    current_a: None,
                    power_w: None,
                },
                PowerMeasurement {
                    name: "core".into(),
                    voltage_v: vout.map(|v| v.volts()),
                    current_a: iout_ma.map(|ma| ma as f32 / 1000.0),
                    power_w: power_mw.map(|mw| mw as f32 / 1000.0),
                },
            ],
            threads: Vec::new(), // TODO: populate from hash thread telemetry
        });

        // Periodic log
        const LOG_INTERVAL: Duration = Duration::from_secs(30);
        if last_log.elapsed() >= LOG_INTERVAL {
            *last_log = Instant::now();
            info!(
                board = %self.board_model,
                serial = ?self.board_serial,
                asic_temp_c = ?asic_temp,
                fan_percent = ?fan_percent,
                fan_rpm = ?fan_rpm,
                vr_temp_c = ?vr_temp,
                power_w = ?power_mw.map(|mw| mw as f32 / 1000.0),
                current_a = ?iout_ma.map(|ma| ma as f32 / 1000.0),
                vin_v = ?vin.map(|v| v.volts()),
                vout_v = ?vout.map(|v| v.volts()),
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

        match self.regulator.lock().await.disable_output().await {
            Ok(()) => debug!("Core voltage turned off"),
            Err(e) => warn!("Failed to disable output: {}", e),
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

async fn init_power_controller(i2c: BitaxeRawI2c) -> Result<Tps546<BitaxeRawI2c>> {
    let config = Tps546Config {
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

        vout_ov_fault_limit: Ratio::from_factor(1.25),
        vout_ov_warn_limit: Ratio::from_factor(1.16),
        vout_margin_high: Ratio::from_factor(1.10),
        vout_margin_low: Ratio::from_factor(0.90),
        vout_uv_warn_limit: Ratio::from_factor(0.90),
        vout_uv_fault_limit: Ratio::from_factor(0.75),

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
    };

    let mut tps546 = Tps546::new(i2c, config);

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
