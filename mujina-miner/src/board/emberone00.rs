//! emberOne/00 hash board support
//!
//! The emberOne/00 has 12 BM1362 ASIC chips, communicating via USB
//! using the bitaxe-raw protocol (same as Bitaxe boards).

use std::{ops::RangeInclusive, sync::Arc, time::Duration};

use crate::tracing::prelude::*;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant, MissedTickBehavior};
use tokio_serial::SerialPortBuilderExt;
use tokio_util::{
    codec::{FramedRead, FramedWrite},
    sync::CancellationToken,
};

use super::{
    BackplaneConnector, BoardAttributes, BoardDescriptor, BoardInfo, BoardModel, BoardShutdown,
    ShutdownReason,
    attributes::fault_temperature,
    fault::{BadPasses, BoardFault, CHIP_0, FaultLatch, ThermalStop, cool_enough},
    pattern::{BoardPattern, Match, StringMatch},
    shutdown::ChainShutdown,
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
        I2c,
        gpio::{Gpio, GpioPin, PinValue},
        rgb_led::{RgbColor, RgbLed},
    },
    mgmt_protocol::{
        ControlChannel,
        bitaxe_raw::{
            DeviceVersion, ResponseFormat,
            gpio::{BitaxeRawGpioController, BitaxeRawGpioPin},
            i2c::BitaxeRawI2c,
            led::BitaxeRawLed,
            system,
        },
    },
    peripheral::{
        led::{CalibratedLed, ColorProfile, Status, StatusLed},
        tmp451::Tmp451,
        tmp1075::Tmp1075,
        tps546::{PowerStageTuning, TelemetryStatus, Tps546, Tps546Config, Tps546Regulator},
    },
    regulator::{ClientRequest, Constraints, Regulator, RegulatorAttributes, RegulatorReadings},
    systree::{Cursor, Fault, Report, Setting, WriteGuard, in_range},
    transport::{
        UsbDeviceInfo,
        serial::{SerialStream, TracingReader},
    },
    types::{Ratio, RunningMean, Temperature, Voltage},
};

/// Board model reported by the emberOne/00.
const MODEL: BoardModel = BoardModel {
    name: "emberOne/00",
    key: "emberone-00",
};

/// Allowed output voltage range for the core power rail.
///
/// The rail feeds 12 chips in series, so each chip receives one-twelfth
/// of the rail voltage. The top chip's LDOs drop out above 4.20 V
/// across the stack, so 4.0 V keeps margin below that limit.
const CORE_VOLTAGE_LIMITS: RangeInclusive<Voltage> =
    Voltage::from_volts(3.0)..=Voltage::from_volts(4.0);

/// Initial core rail voltage before a hash thread requests more.
///
/// Provides 0.25 V per chip, enough to operate the chain at its reset
/// frequency.
const INITIAL_CORE_VOLTAGE: Voltage = Voltage::from_volts(3.0);

/// Number of ASIC chips in the hash chain.
const CHIP_COUNT: usize = 12;

/// Default chip diode fault temperature, also the client upper bound.
///
/// Set conservatively until thermal behavior at full clock is measured.
const CHIP_FAULT: Temperature = Temperature::from_celsius(85.0);

/// Default PCB sensor fault temperature, also the client upper bound.
const PCB_FAULT: Temperature = Temperature::from_celsius(70.0);

/// Default chip temperature above which the board throttles power.
///
/// Set well below [`CHIP_FAULT`] so throttling settles before tripping
/// a fault. On the sous vide test rig the die runs about 40 C above
/// water temperature at 150 W.
const CHIP_THROTTLE: Temperature = Temperature::from_celsius(68.0);

/// Minimum chip throttle temperature a client may configure.
const CHIP_THROTTLE_MIN: Temperature = Temperature::from_celsius(40.0);

/// Minimum margin in degrees C between throttle and fault temperatures
/// so throttling can stabilize the chain before tripping a fault.
const CHIP_THROTTLE_HEADROOM_C: f32 = 5.0;

/// Integral gain for the power ceiling per degree C of temperature
/// error on each 2 s monitor pass.
///
/// The die responds within seconds while the running mean lags by 8 s,
/// so a proportional loop would oscillate by 30% over 10--20 s and
/// force frequency re-planning every pass. An integral step settles at
/// the throttle temperature while averaging out diode noise.
const CEILING_GAIN_PER_C: f32 = 0.005;

/// Minimum power ceiling change before notifying the hash thread,
/// avoiding frequency re-planning on small fluctuations.
const CEILING_DEADBAND: f32 = 0.05;

/// Sensor label for the left PCB sensor in fault logs and clear
/// refusals.
const PCB_LEFT: &str = "pcb left";
/// Sensor label for the right PCB sensor in fault logs and clear
/// refusals.
const PCB_RIGHT: &str = "pcb right";

/// Number of 2 s monitor passes averaged for the published chip
/// temperature (16 s window).
///
/// Single conversions of the die diode scatter by a few degrees under
/// load with outliers past 10 C, while the PCB sensors on the same bus
/// remain steady. Averaging eight samples keeps the reading within
/// about 1 C with an 8 s lag behind the die.
const CHIP_TEMP_WINDOW: usize = 8;

/// Consecutive remote diode read failures before clearing the chip
/// temperature running mean.
///
/// Prevents stale hot samples from before a sensor outage from
/// immediately triggering over-temperature when readings resume.
const REMOTE_OUTAGE_FAILURES: u32 = 2;

// Register this board type with the inventory system
inventory::submit! {
    BoardDescriptor {
        pattern: BoardPattern {
            vid: Match::Any,
            pid: Match::Any,
            bcd_device: Match::Any,
            manufacturer: Match::Specific(StringMatch::Exact("256F")),
            product: Match::Specific(StringMatch::Exact("EmberOne00")),
            serial_pattern: Match::Any,
        },
        name: MODEL.name,
        create_fn: |device, boards| Box::pin(create_from_usb(device, boards)),
    }
}

/// I2C device addresses on the emberOne/00 board.
mod i2c_addr {
    pub const TMP1075_LEFT: u8 = 0x4A;
    pub const TMP451_RIGHT: u8 = 0x49;
}

/// GPIO command indices exposed by the emberone-usbserial-fw firmware.
///
/// These are not physical pin numbers. The firmware maps each index
/// to the corresponding RP2040 GPIO. See the Command enum in
/// emberone-usbserial-fw/src/control/gpio.rs for the mapping.
mod gpio_cmd {
    /// Active-low hash chain reset line (released at firmware boot).
    pub const ASIC_RESET: u8 = 0x00;
    /// Core rail regulator enable pin.
    pub const PWR_EN: u8 = 0x01;
    /// Enable pin for the boost converter feeding chip IO and clock
    /// LDOs.
    pub const VDDIO_EN: u8 = 0x02;
}

/// Select response format based on firmware version.
///
/// Firmware minor >= 1 uses v1 response format with explicit
/// status byte. Older firmware uses v0.
fn response_format(version: &DeviceVersion) -> ResponseFormat {
    if version.firmware_minor() >= 1 {
        ResponseFormat::V1
    } else {
        ResponseFormat::V0
    }
}

async fn create_from_usb(device: UsbDeviceInfo, boards: Cursor) -> Result<BackplaneConnector> {
    let serial_ports = device.get_serial_ports(2).await?;

    debug!(
        serial = ?device.serial_number,
        control = %serial_ports[0],
        data = %serial_ports[1],
        "Opening emberOne/00 serial ports"
    );

    let control_port = tokio_serial::new(&serial_ports[0], 115200)
        .open_native_async()
        .context("failed to open control port")?;
    let version = DeviceVersion::from_bcd(device.bcd_device);
    let format = response_format(&version);
    let control = ControlChannel::new(control_port, format);

    let i2c = BitaxeRawI2c::new(control.clone());

    let data_stream =
        SerialStream::new(&serial_ports[1], 115200).context("failed to open data port")?;
    let (data_reader, data_writer, _data_control) = data_stream.split();
    let data_reader = FramedRead::new(
        TracingReader::new(data_reader, "Data"),
        bm13xx::FrameCodec::new(ChipModel::BM1362),
    );
    let data_writer = FramedWrite::new(data_writer, bm13xx::FrameCodec::new(ChipModel::BM1362));

    let mut gpio = BitaxeRawGpioController::new(control.clone());

    // Keep the chips in reset before enabling any power rails.
    let mut reset_line = EmberOne00ResetLine {
        nrst_pin: gpio.pin(gpio_cmd::ASIC_RESET).await?,
    };
    reset_line.assert().await?;

    let mut vddio_en = gpio.pin(gpio_cmd::VDDIO_EN).await?;
    vddio_en.write(PinValue::High).await?;
    // TPS61041 soft start is ~0.5 ms and MCP1824 LDOs settle in ~0.2 ms.
    const VDDIO_SETTLE: Duration = Duration::from_millis(5);
    time::sleep(VDDIO_SETTLE).await;

    let hardware_gone = CancellationToken::new();
    let led = BitaxeRawLed::new(control.clone());
    let led = CalibratedLed::new(Box::new(led), ColorProfile::SK6812);
    let led = DisconnectedLed {
        inner: Box::new(led),
        hardware_gone: hardware_gone.clone(),
    };
    let mut status_led = StatusLed::new(Box::new(led), Status::Initializing);

    let (temp_left, temp_right, mut pwr_en) =
        match init_board_peripherals(i2c.clone(), &mut gpio).await {
            Ok(peripherals) => peripherals,
            Err(e) => {
                cleanup_partial_init(&mut vddio_en, &mut status_led).await;
                return Err(e);
            }
        };

    let (tps546, regulator_ready) = init_power_controller(i2c.clone(), &mut pwr_en).await;
    let tps546 = Arc::new(Mutex::new(tps546));
    let regulator = Regulator::new(
        Box::new(Tps546Regulator::new(tps546.clone())),
        core_rail_constraints(),
    );

    let (board, claim) = BoardAttributes::attach_usb(&boards, MODEL, &device);
    let thread_name = board.thread_name("EmberOne00");
    let (attrs, mut client_request) = EmberOne00Attributes::attach(board.clone(), &regulator);

    let info = BoardInfo {
        model: MODEL.name.to_string(),
        key: board.key().to_string(),
        serial_number: device.serial_number.clone(),
    };

    // Apply configured voltage bounds before starting the hash thread
    // or spawning the follower task.
    client_request.apply_initial().await;

    let status_led = Arc::new(Mutex::new(status_led));
    let cancel = CancellationToken::new();
    // Track client voltage bounds as a separate regulator consumer
    // alongside the hash thread until board shutdown.
    let client_request_task = tokio::spawn(client_request.follow(cancel.clone()));
    let (thread_shutdown_tx, thread_shutdown_rx) = watch::channel(());
    let (power_ceiling_tx, power_ceiling_rx) = watch::channel(1.0);
    let (latch, run_signal) = FaultLatch::new(board.clone(), attrs.fault.clone());
    let monitor_task = EmberOne00Monitor {
        temp_left,
        temp_right,
        tps546,
        regulator: regulator.clone(),
        pwr_en: pwr_en.clone(),
        status_led: status_led.clone(),
        led_status: Status::Initializing,
        regulator_ready,
        attrs,
        latch,
        ceiling: 1.0,
        power_ceiling: power_ceiling_tx,
        bad_passes: BadPasses::default(),
        chip_0_mean: RunningMean::new(CHIP_TEMP_WINDOW),
        chip_0_read_failures: 0,
    }
    .spawn(cancel.clone());

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line.clone()),
        regulator: regulator.consumer("hash thread"),
        power_ceiling: power_ceiling_rx,
        run_signal,
    };

    let chip = chip_config::bm1362();
    let sys_thread = board.cursor().child("threads").child("0");
    let thread_attrs = ThreadAttributes::attach(&sys_thread);

    // Each chip occupies its own voltage domain stacked in series.
    // As observed on the S19j Pro chain, BM1362 chips cross domain
    // boundaries without boundary register configuration.
    let thread = BM13xxThread::new(
        thread_name,
        thread_attrs,
        chip,
        TopologySpec::individual_domains(CHIP_COUNT, false),
        data_reader,
        data_writer,
        peripherals,
        thread_shutdown_rx,
    );
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let hardware = EmberOne00 {
        control,
        chain: ChainShutdown::new(thread_shutdown_tx, Box::new(reset_line), regulator),
        pwr_en,
        vddio_en,
        status_led,
        hardware_gone,
        monitor_cancel: cancel,
        monitor_task,
        client_request_task,
    };

    let shutdown: BoardShutdown = Box::new(move |reason| {
        Box::pin(async move {
            hardware.shutdown(reason).await;
        })
    });

    Ok(BackplaneConnector {
        info,
        claim,
        threads,
        shutdown: Some(shutdown),
    })
}

/// Initializes the temperature sensors and drives `PWR_EN` low.
async fn init_board_peripherals<I, G>(
    i2c: I,
    gpio: &mut G,
) -> Result<(Tmp1075<I>, Tmp451<I>, G::Pin)>
where
    I: I2c + Clone,
    G: Gpio,
{
    let mut temp_left = Tmp1075::new(i2c.clone(), i2c_addr::TMP1075_LEFT);
    temp_left
        .init()
        .await
        .context("TMP1075 (left) init failed")?;

    let mut temp_right = Tmp451::new(i2c, i2c_addr::TMP451_RIGHT);
    temp_right
        .init()
        .await
        .context("TMP451 (right) init failed")?;
    // The remote diode reads high. With the core rail off and the die
    // at water temperature, three boards read +13.5--+14.7 C at 22.6 C
    // and +11.2--+12.1 C at 43.1 C, agreeing within 1.2 C. Two points
    // do not determine the slope, so this offset sits nearer the hot
    // end where the fault threshold applies. Reading 2 C high at
    // ambient is harmless, whereas reading low at 85 C delays a
    // thermal stop.
    const REMOTE_OFFSET_C: i8 = -12;
    temp_right
        .set_remote_offset(REMOTE_OFFSET_C)
        .await
        .context("TMP451 remote offset failed")?;

    // Keep PWR_EN low until the regulator is configured during startup
    // or by the monitor once 12 V power appears. After PWR_EN rises,
    // the output stays off until a hash thread enables it over PMBus.
    let mut pwr_en = gpio.pin(gpio_cmd::PWR_EN).await?;
    pwr_en.write(PinValue::Low).await?;

    Ok((temp_left, temp_right, pwr_en))
}

/// Tears down `VDDIO_EN` and turns off the status LED when board
/// initialization fails after `VDDIO_EN` has been raised.
async fn cleanup_partial_init(vddio_en: &mut impl GpioPin, status_led: &mut StatusLed) {
    let _ = vddio_en.write(PinValue::Low).await;
    status_led.off().await;
}

/// Systree attributes owned by an emberOne/00 board.
///
/// Thermal limit settings omit the `target_` prefix because nothing
/// regulates temperature toward them.
struct EmberOne00Attributes {
    board: BoardAttributes,
    pcb_left_temperature: Report<Option<Temperature>>,
    pcb_right_temperature: Report<Option<Temperature>>,
    pcb_fault: Setting<Temperature>,

    /// Chip 0 diode temperature, published under chip 0 alongside
    /// hash-thread metrics.
    chip_0_temperature: Report<Option<Temperature>>,

    /// Chain-wide chip throttle threshold, attached on the thread.
    chip_throttle: Setting<Temperature>,

    /// Chain-wide chip fault threshold, attached on the thread.
    chip_fault: Setting<Temperature>,

    fault: Fault<BoardFault>,
    core: RegulatorAttributes,
}

impl EmberOne00Attributes {
    /// Attaches emberOne/00 attributes under `board`'s cursor.
    ///
    /// The throttle validator checks against [`CHIP_FAULT`] only. If a
    /// client lowers `chip_fault`, [`throttle_in_effect`] still keeps
    /// headroom below the active fault temperature.
    ///
    /// Fault clears are rejected while any readable sensor is at or
    /// above its limit. Because the TMP451 can still read chip 0's
    /// diode with the core rail off, this check works after a thermal
    /// stop.
    fn attach(board: BoardAttributes, regulator: &Regulator) -> (Self, ClientRequest) {
        let sys = board.cursor().clone();
        let thread = sys.child("threads").child("0");
        let (core, client_request) =
            RegulatorAttributes::attach(&sys.child("regulators").child("core"), regulator);
        let pcb_left_temperature = sys.report("pcb_left_temperature", None);
        let pcb_right_temperature = sys.report("pcb_right_temperature", None);
        let pcb_fault = fault_temperature(&sys, "pcb_temperature_fault", PCB_FAULT);
        let chip_0_temperature = thread.child("chips").child("0").report("temperature", None);
        let chip_fault = fault_temperature(&thread, "chip_temperature_fault", CHIP_FAULT);

        let attributes = Self {
            fault: sys.fault_checked("fault", &board.status, {
                let (chip, chip_fault) = (chip_0_temperature.clone(), chip_fault.clone());
                let (left, right) = (pcb_left_temperature.clone(), pcb_right_temperature.clone());
                let pcb_fault = pcb_fault.clone();
                move || {
                    cool_enough(CHIP_0, chip.get(), chip_fault.get())?;
                    cool_enough(PCB_LEFT, left.get(), pcb_fault.get())?;
                    cool_enough(PCB_RIGHT, right.get(), pcb_fault.get())
                }
            }),
            pcb_left_temperature,
            pcb_right_temperature,
            pcb_fault,
            chip_0_temperature,
            chip_throttle: thread.setting_checked(
                "chip_temperature_throttle",
                CHIP_THROTTLE,
                in_range(
                    CHIP_THROTTLE_MIN
                        ..=Temperature::from_celsius(
                            CHIP_FAULT.as_degrees_c() - CHIP_THROTTLE_HEADROOM_C,
                        ),
                ),
            ),
            chip_fault,
            core,
            board,
        };
        (attributes, client_request)
    }

    /// Acquires a write guard on the systree.
    fn write(&self) -> WriteGuard<'_> {
        self.board.write()
    }
}

/// Returns the active chip throttle temperature.
///
/// Clamps `setting` to at most [`CHIP_THROTTLE_HEADROOM_C`] below
/// `chip_fault` so throttling still activates before a fault even when
/// a client lowers the fault threshold alone. Rejecting that pair
/// during config load would revert both settings to defaults and raise
/// the fault threshold higher than configured.
fn throttle_in_effect(setting: Temperature, chip_fault: Temperature) -> Temperature {
    let highest = Temperature::from_celsius(chip_fault.as_degrees_c() - CHIP_THROTTLE_HEADROOM_C);
    if setting < highest { setting } else { highest }
}

/// Background task that polls sensors, manages the core regulator, and
/// enforces thermal limits.
struct EmberOne00Monitor<
    I: I2c + Send + 'static = BitaxeRawI2c,
    P: GpioPin + Send + 'static = BitaxeRawGpioPin,
> {
    temp_left: Tmp1075<I>,
    temp_right: Tmp451<I>,
    tps546: Arc<Mutex<Tps546<I>>>,
    regulator: Regulator,
    pwr_en: P,
    status_led: Arc<Mutex<StatusLed>>,

    /// Last LED status applied, so unchanged passes do not restart the
    /// animation.
    led_status: Status,

    /// True once the regulator is initialized, `pwr_en` is high, and
    /// `regulator.sync()` has succeeded. Cleared on 12 V loss.
    regulator_ready: bool,

    attrs: EmberOne00Attributes,
    latch: FaultLatch,

    /// Current thermal power ceiling in `0.0..=1.0`.
    ceiling: f32,
    power_ceiling: watch::Sender<f32>,
    bad_passes: BadPasses,
    chip_0_mean: RunningMean,

    /// Consecutive remote diode read failures, used to clear stale
    /// samples after a sensor outage.
    chip_0_read_failures: u32,
}

impl<I: I2c + Send + 'static, P: GpioPin + Send + 'static> EmberOne00Monitor<I, P> {
    fn spawn(self, cancel: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(self.run(cancel))
    }

    async fn run(mut self, cancel: CancellationToken) {
        const INTERVAL: Duration = Duration::from_secs(2);
        let mut ticker = time::interval(INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_log = Instant::now();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if let Some(stop) = self.monitor_tick(&mut last_log).await {
                        self.latch.stop(stop);
                        self.update_led().await;
                    }
                }
                _ = self.latch.cleared() => {
                    self.bad_passes.reset();
                    self.chip_0_mean.clear();
                    self.chip_0_read_failures = 0;
                    self.update_led().await;
                }
            }
        }
    }

    /// Updates the status LED when the board's operating state changes.
    async fn update_led(&mut self) {
        let desired = if self.latch.is_faulted() {
            Status::Fault
        } else if self.regulator_ready && self.regulator.is_enabled() {
            Status::Hashing
        } else {
            Status::Idle
        };

        if desired != self.led_status {
            self.status_led.lock().await.set(desired).await;
            self.led_status = desired;
        }
    }

    /// Runs one monitoring pass and returns any triggered thermal stop.
    ///
    /// Monitoring continues while faulted so systree readings and the
    /// power ceiling stay current with the chain off. While the board
    /// is not faulted, [`judge_pass`] evaluates the readings for a
    /// thermal stop.
    async fn monitor_tick(&mut self, last_log: &mut Instant) -> Option<ThermalStop> {
        // Read enable state from the regulator cache rather than over
        // I2C, which can fail. Sample before reading the diode so a
        // rail enabled mid-pass does not taint an earlier reading.
        let rail_on = self.regulator_ready && self.regulator.is_enabled();

        let t_left = match self.temp_left.read().await {
            Ok(reading) => Some(reading.into()),
            Err(e) => {
                warn!("TMP1075 (left) read failed: {}", e);
                None
            }
        };

        let t_right = match self.temp_right.read_local().await {
            Ok(reading) => Some(reading.into()),
            Err(e) => {
                warn!("TMP451 (right) local read failed: {}", e);
                None
            }
        };

        // A single failed read leaves the window alone. Consecutive
        // failures clear it so pre-outage hot samples cannot re-trip
        // over-temperature when the sensor recovers.
        let t_chip0: Option<Temperature> = match self.temp_right.read_remote().await {
            Ok(reading) => {
                self.chip_0_read_failures = 0;
                self.chip_0_mean.push(reading.as_degrees_c());
                self.chip_0_mean.mean().map(Temperature::from_celsius)
            }
            Err(e) => {
                if !matches!(e, crate::peripheral::tmp451::Error::RemoteDiodeOpen) {
                    warn!("TMP451 remote read failed: {}", e);
                }
                self.chip_0_read_failures = self.chip_0_read_failures.saturating_add(1);
                if self.chip_0_read_failures >= REMOTE_OUTAGE_FAILURES {
                    self.chip_0_mean.clear();
                }
                None
            }
        };

        self.configure_late().await;

        let core = if self.regulator_ready {
            let telemetry = self.tps546.lock().await.read_telemetry().await;
            match telemetry.status {
                TelemetryStatus::Ok => telemetry.readings,
                TelemetryStatus::Fault(ref msg) => {
                    warn!(
                        board = %self.attrs.board.key(),
                        fault = %msg,
                        "Core rail regulator reported a fault"
                    );
                    telemetry.readings
                }
                TelemetryStatus::Unreachable => {
                    warn!(
                        board = %self.attrs.board.key(),
                        "Core rail regulator unreachable; 12 V supply lost"
                    );
                    if let Err(e) = self.pwr_en.write(PinValue::Low).await {
                        warn!(
                            board = %self.attrs.board.key(),
                            error = %e,
                            "Failed to lower PWR_EN after 12 V loss"
                        );
                    }
                    self.tps546.lock().await.mark_unconfigured();
                    self.regulator_ready = false;
                    RegulatorReadings::default()
                }
            }
        } else {
            RegulatorReadings::default()
        };

        // Publish all readings under one write guard so snapshots
        // never mix values from different passes. Failed reads publish
        // `None` instead of leaving stale values in the tree.
        {
            let attrs = &self.attrs;
            let mut published = attrs.write();
            published.set(&attrs.pcb_left_temperature, t_left);
            published.set(&attrs.pcb_right_temperature, t_right);
            published.set(&attrs.chip_0_temperature, t_chip0);
            attrs.core.publish(&mut published, &core);
        }

        self.cap_power(t_chip0);
        self.update_led().await;

        const LOG_INTERVAL: Duration = Duration::from_secs(30);
        if last_log.elapsed() >= LOG_INTERVAL {
            *last_log = Instant::now();
            info!(
                board = %self.attrs.board.key(),
                chip_temp_c = ?t_chip0.map(Temperature::as_degrees_c),
                pcb_left_c = ?t_left.map(Temperature::as_degrees_c),
                pcb_right_c = ?t_right.map(Temperature::as_degrees_c),
                vr_temp_c = ?core.temperature.map(Temperature::as_degrees_c),
                power_w = ?core.power.map(|p| p.watts()),
                current_a = ?core.current.map(|c| c.amperes()),
                vin_v = ?core.input_voltage.map(|v| v.volts()),
                vout_v = ?core.voltage.map(|v| v.volts()),
                "Board status"
            );
        }

        if self.latch.is_faulted() {
            None
        } else {
            judge_pass(
                &mut self.bad_passes,
                rail_on,
                t_chip0,
                [(PCB_LEFT, t_left), (PCB_RIGHT, t_right)],
                self.attrs.chip_fault.get(),
                self.attrs.pcb_fault.get(),
            )
        }
    }

    /// Retries regulator setup and sync once 12 V power appears.
    ///
    /// Rolls back `pwr_en` and marks the chip unconfigured on a sync
    /// failure so the next pass retries from the beginning.
    async fn configure_late(&mut self) {
        if self.regulator_ready {
            return;
        }
        {
            let mut tps546 = self.tps546.lock().await;
            if let Err(e) = configure_power_controller(&mut tps546, &mut self.pwr_en).await {
                trace!(
                    board = %self.attrs.board.key(),
                    error = %e,
                    "Core rail regulator still not answering"
                );
                return;
            }
        }

        // Drop the chip mutex before sync, which acquires it
        // internally.
        if let Err(e) = self.regulator.sync().await {
            warn!(
                board = %self.attrs.board.key(),
                error = %e,
                "Failed to sync core rail after configuration; lowering PWR_EN"
            );
            let _ = self.pwr_en.write(PinValue::Low).await;
            self.tps546.lock().await.mark_unconfigured();
            return;
        }

        self.regulator_ready = true;
        info!(
            board = %self.attrs.board.key(),
            "Core rail regulator configured; the 12 V supply is on"
        );
    }
}

/// Evaluates one monitor pass for a thermal stop.
///
/// `chip` is already averaged over [`CHIP_TEMP_WINDOW`] samples, so a
/// single pass at or above `chip_fault` stops the chain at once. PCB
/// over-temperature and unreadable chip reads require [`BadPasses`]
/// consecutive passes, with PCB over-temperature taking precedence.
///
/// Over-temperature applies with the core rail on or off. An unreadable
/// chip diode counts only while the rail is on, because unpowered chips
/// generate no heat.
fn judge_pass(
    bad_passes: &mut BadPasses,
    rail_on: bool,
    chip: Option<Temperature>,
    pcb: [(&'static str, Option<Temperature>); 2],
    chip_fault: Temperature,
    pcb_fault: Temperature,
) -> Option<ThermalStop> {
    if let Some(chip) = chip.filter(|chip| *chip >= chip_fault) {
        return bad_passes.at_once(ThermalStop::over(CHIP_0, chip, chip_fault));
    }

    let hot_pcb = pcb.into_iter().find_map(|(sensor, reading)| {
        let reading = reading.filter(|reading| *reading >= pcb_fault)?;
        Some(ThermalStop::over(sensor, reading, pcb_fault))
    });
    let unread_chip = (rail_on && chip.is_none()).then(|| ThermalStop::unknown(CHIP_0, chip_fault));
    bad_passes.count(hot_pcb.or(unread_chip))
}

/// Computes the next power ceiling in `0.0..=1.0` after one pass.
fn next_ceiling(current: f32, chip: Temperature, throttle: Temperature) -> f32 {
    let over = chip.as_degrees_c() - throttle.as_degrees_c();
    (current - CEILING_GAIN_PER_C * over).clamp(0.0, 1.0)
}

impl<I: I2c + Send + 'static, P: GpioPin + Send + 'static> EmberOne00Monitor<I, P> {
    /// Steps the thermal power ceiling from `t_chip0` and notifies the
    /// hash thread when it crosses [`CEILING_DEADBAND`] or hits an
    /// endpoint.
    ///
    /// Leaves the ceiling unchanged when `t_chip0` is `None`, since
    /// sustained missing readings trip the unknown-temperature fault.
    fn cap_power(&mut self, t_chip0: Option<Temperature>) {
        if let Some(t) = t_chip0 {
            let throttle =
                throttle_in_effect(self.attrs.chip_throttle.get(), self.attrs.chip_fault.get());
            self.ceiling = next_ceiling(self.ceiling, t, throttle);
        }
        let ceiling = self.ceiling;
        let last = *self.power_ceiling.borrow();
        let moved = (ceiling - last).abs() >= CEILING_DEADBAND
            || (ceiling == 0.0 && last != 0.0)
            || (ceiling == 1.0 && last != 1.0);
        if moved {
            if ceiling < 1.0 {
                warn!(
                    ?t_chip0,
                    ceiling, "Chip near its throttle temperature; capping the thread's power"
                );
            } else {
                info!("Chip cap lifted");
            }
            // Ignore send failure when the hash thread has exited.
            let _ = self.power_ceiling.send(ceiling);
        }
    }
}

/// Returns the core rail regulator constraints derived from the
/// TPS546 configuration.
fn core_rail_constraints() -> Constraints {
    power_controller_config().constraints()
}

/// Returns the TPS546 configuration for the core power rail.
fn power_controller_config() -> Tps546Config {
    Tps546Config {
        phase: 0xFF,
        frequency_switch_khz: 325,

        vin_on: Voltage::from_volts(11.0),
        vin_off: Voltage::from_volts(10.5),
        vin_uv_warn_limit: Some(Voltage::from_volts(11.0)),
        // Set above 13.0 V so normal transients on a 12 V supply do
        // not trip the over-voltage fault.
        vin_ov_fault_limit: Voltage::from_volts(14.0),
        vin_ov_fault_response: 0xB7,

        vout_scale_loop: 0.125,
        vout_min: *CORE_VOLTAGE_LIMITS.start(),
        vout_max: *CORE_VOLTAGE_LIMITS.end(),
        vout_command: INITIAL_CORE_VOLTAGE,
        // Chip hardware default
        vout_transition_rate: 1.0,

        vout_ov_fault_limit: Ratio::from_factor(1.25),
        vout_ov_warn_limit: Ratio::from_factor(1.16),
        vout_margin_high: Ratio::from_factor(1.10),
        vout_margin_low: Ratio::from_factor(0.90),
        vout_uv_warn_limit: Ratio::from_factor(0.90),
        vout_uv_fault_limit: Ratio::from_factor(0.75),
        // Turn off immediately, retry six times, then latch off.
        // Unlimited retries can hide a faulting rail, while latching
        // off shows up in status checks.
        vout_ov_fault_response: Some(0xB7),
        vout_uv_fault_response: Some(0xB7),

        iout_oc_warn_limit: 50.0,
        iout_oc_fault_limit: 55.0,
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

        // Keep pin-strapped defaults for fields not written below.
        pin_detect_override: 0x0000,
        // PWR_EN drives the control pin against a pull-down so the
        // output turns off if the control processor loses power.
        obey_control_pin: true,

        // Loop coefficients from TI's compensation calculator for the
        // 740 nH inductor and output capacitors on this board.
        power_stage: Some(PowerStageTuning {
            compensation: [0x13, 0x20, 0xC6, 0x19, 0xC6],
            power_stage: 0x70,
            telemetry: [0x03, 0x03, 0x03, 0x03, 0x03, 0x00],
            iout_cal_gain: 0xC880,
            iout_cal_offset: 0xE000,
        }),
    }
}

/// Configures the core rail regulator and leaves its output disabled.
///
/// Returns `false` when the 12 V supply is off so the board can finish
/// USB startup and let the monitor retry once 12 V appears.
async fn init_power_controller(
    i2c: BitaxeRawI2c,
    pwr_en: &mut BitaxeRawGpioPin,
) -> (Tps546<BitaxeRawI2c>, bool) {
    let mut tps546 = Tps546::new(i2c, power_controller_config());
    let ready = match configure_power_controller(&mut tps546, pwr_en).await {
        Ok(()) => true,
        Err(e) => {
            warn!(
                error = %e,
                "Core rail regulator not answering; is the 12 V supply on?"
            );
            false
        }
    };
    (tps546, ready)
}

/// Writes regulator configuration, clears faults, and raises `pwr_en`.
///
/// `pwr_en` is raised last because a regulator powered later boots with
/// its stored settings, which may enable output as soon as the pin goes
/// high. Rolls back `pwr_en` and marks the chip unconfigured on failure.
async fn configure_power_controller<I: I2c>(
    tps546: &mut Tps546<I>,
    pwr_en: &mut impl GpioPin,
) -> Result<()> {
    tps546
        .init()
        .await
        .context("power controller init failed")?;
    if let Err(e) = tps546.clear_faults().await {
        tps546.mark_unconfigured();
        return Err(e).context("failed to clear faults");
    }

    if let Err(e) = tps546.dump_configuration().await {
        warn!("Failed to dump TPS546 configuration: {}", e);
    }

    if let Err(e) = pwr_en.write(PinValue::High).await {
        let _ = pwr_en.write(PinValue::Low).await;
        tps546.mark_unconfigured();
        return Err(e).context("failed to raise the regulator's enable pin");
    }

    Ok(())
}

/// [`RgbLed`] wrapper that suppresses hardware writes after USB
/// disconnect.
struct DisconnectedLed {
    inner: Box<dyn RgbLed>,
    hardware_gone: CancellationToken,
}

#[async_trait]
impl RgbLed for DisconnectedLed {
    async fn set(&mut self, color: RgbColor, brightness: f32) -> crate::hw_trait::Result<()> {
        if self.hardware_gone.is_cancelled() {
            return Ok(());
        }
        self.inner.set(color, brightness).await
    }
}

/// Hash chain reset line controlled via the firmware GPIO interface.
#[derive(Clone)]
struct EmberOne00ResetLine {
    nrst_pin: BitaxeRawGpioPin,
}

#[async_trait]
impl ResetLine for EmberOne00ResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::Low)
            .await
            .map_err(|e| anyhow!("failed to assert reset: {}", e))
    }

    async fn release(&mut self) -> Result<()> {
        self.nrst_pin
            .write(PinValue::High)
            .await
            .map_err(|e| anyhow!("failed to release reset: {}", e))
    }
}

/// Hardware handles and tasks owned by an emberOne/00 board.
///
/// Moved into the shutdown callback returned by the board factory.
struct EmberOne00 {
    control: ControlChannel,
    chain: ChainShutdown,
    pwr_en: BitaxeRawGpioPin,
    vddio_en: BitaxeRawGpioPin,
    status_led: Arc<Mutex<StatusLed>>,
    hardware_gone: CancellationToken,
    monitor_cancel: CancellationToken,
    monitor_task: JoinHandle<()>,
    client_request_task: JoinHandle<()>,
}

impl EmberOne00 {
    /// Powers down the board in reverse bring-up order.
    async fn shutdown(mut self, reason: ShutdownReason) {
        if reason == ShutdownReason::Disconnected {
            self.hardware_gone.cancel();
        }
        self.monitor_cancel.cancel();
        let _ = self.monitor_task.await;
        let _ = self.client_request_task.await;

        self.chain.run(reason).await;
        if reason == ShutdownReason::Graceful {
            let _ = self.pwr_en.write(PinValue::Low).await;
            let _ = self.vddio_en.write(PinValue::Low).await;
            self.status_led.lock().await.off().await;
            let _ = system::reboot(&self.control).await;
        } else {
            // Stop the LED animation task. hardware_gone suppresses
            // writes to the disconnected USB device.
            self.status_led.lock().await.off().await;
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod integration_tests;
