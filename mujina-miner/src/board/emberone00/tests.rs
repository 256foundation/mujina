use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::{
    CHIP_FAULT, CHIP_TEMP_WINDOW, DisconnectedLed, EmberOne00Attributes, EmberOne00Monitor, MODEL,
    PCB_FAULT, PCB_LEFT, PCB_RIGHT, cleanup_partial_init, configure_power_controller,
    core_rail_constraints, i2c_addr, judge_pass, power_controller_config,
};
use crate::board::BoardAttributes;
use crate::board::fault::{BadPasses, BoardFault, CHIP_0, FaultLatch, ThermalStop};
use crate::board::testing::BoardInTree;
use crate::hw_trait::gpio::{GpioPin, PinMode, PinValue};
use crate::hw_trait::rgb_led::{RgbColor, RgbLed};
use crate::hw_trait::{HwError, I2c, Result as HwResult};
use crate::peripheral::led::{Status, StatusLed};
use crate::peripheral::pmbus::PmbusCommand;
use crate::peripheral::tmp451::Tmp451;
use crate::peripheral::tmp1075::Tmp1075;
use crate::peripheral::tps546::{Tps546, Tps546Regulator};
use crate::regulator::{ClientRequest, Regulator, fake::FakeChip};
use crate::systree::{MemberStatus, Tree};
use crate::types::{RunningMean, Temperature, Voltage};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[test]
fn a_client_sets_the_throttle_temperature_under_the_built_in_fault_temperature() {
    use super::{CHIP_THROTTLE, CHIP_THROTTLE_MIN};
    use crate::systree::{Selector, Unconfigured};

    let tree = Tree::new(Arc::new(Unconfigured));
    let (board, _claim) = BoardAttributes::attach(&tree.root().collection("boards"), MODEL, "x");
    let regulator = Regulator::new(Box::new(FakeChip::default()), core_rail_constraints());
    let _attrs = EmberOne00Attributes::attach(board, &regulator);
    let throttle: Selector = "/boards/emberone-00-x/threads/0/chip_temperature_throttle_c"
        .parse()
        .expect("a valid selector");
    let takes = |degrees: f32| tree.check(&throttle, &json!(degrees)).is_ok();
    let (lowest, built_in, fault) = (
        CHIP_THROTTLE_MIN.as_degrees_c(),
        CHIP_THROTTLE.as_degrees_c(),
        CHIP_FAULT.as_degrees_c(),
    );

    assert!(takes(built_in));
    assert!(takes(lowest));
    assert!(!takes(lowest - 1.0), "under the lowest");
    assert!(!takes(fault), "the built-in fault temperature itself");
    assert!(!takes(fault - 1.0), "too near it to settle");
}

/// Systree path for the chip throttle temperature setting.
const THROTTLE: &str = "threads/0/chip_temperature_throttle_c";
const CHIP_FAULT_SETTING: &str = "threads/0/chip_temperature_fault_c";
const PCB_FAULT_SETTING: &str = "pcb_temperature_fault_c";

/// Test harness pairing emberOne/00 attributes with a systree and
/// default configuration.
struct Board {
    tree: BoardInTree,
    attrs: EmberOne00Attributes,
    _client_request: ClientRequest,
}

impl Board {
    fn attach() -> Self {
        let tree = BoardInTree::attach(MODEL);
        let regulator = Regulator::new(Box::new(FakeChip::default()), core_rail_constraints());
        let (attrs, client_request) = EmberOne00Attributes::attach(tree.board.clone(), &regulator);
        Self {
            tree,
            attrs,
            _client_request: client_request,
        }
    }

    /// Writes temperature settings under the board in one request.
    ///
    /// Mirrors a PATCH request and returns refusal messages on
    /// failure.
    fn request(&self, writes: &[(&str, f64)]) -> Result<(), String> {
        let writes: Vec<_> = writes
            .iter()
            .map(|(path, degrees)| (*path, json!(degrees)))
            .collect();
        self.tree.store(&writes)
    }

    /// Returns the configured temperature at `path` in degrees C.
    fn degrees(&self, path: &str) -> f64 {
        self.tree
            .read(path)
            .as_f64()
            .unwrap_or_else(|| panic!("no temperature at {path}"))
    }

    /// Publishes chip, left PCB, and right PCB temperatures in
    /// degrees C.
    fn publish(&self, chip: f32, left: f32, right: f32) {
        let attrs = &self.attrs;
        let celsius = |degrees| Some(Temperature::from_celsius(degrees));
        let mut published = attrs.write();
        published.set(&attrs.chip_0_temperature, celsius(chip));
        published.set(&attrs.pcb_left_temperature, celsius(left));
        published.set(&attrs.pcb_right_temperature, celsius(right));
    }

    /// Raises an over-temperature fault on the board.
    fn stop(&self) {
        let attrs = &self.attrs;
        attrs
            .write()
            .raise(&attrs.fault, BoardFault::OverTemperature);
    }

    /// Returns the board's active fault and presence status.
    fn state(&self) -> (Option<BoardFault>, MemberStatus) {
        (self.attrs.fault.get(), self.attrs.board.status.get())
    }
}

#[test]
fn a_client_lowers_the_chip_fault_temperature_alone_past_the_throttle_setting() {
    let board = Board::attach();
    let throttle = board.degrees(THROTTLE);

    board
        .request(&[(CHIP_FAULT_SETTING, throttle - 10.0)])
        .expect("a fault temperature under the throttle setting");
    assert_eq!(board.degrees(CHIP_FAULT_SETTING), throttle - 10.0);
    assert_eq!(board.degrees(THROTTLE), throttle);

    board
        .request(&[(CHIP_FAULT_SETTING, 0.0)])
        .expect("the lowest fault temperature");
    assert_eq!(board.degrees(CHIP_FAULT_SETTING), 0.0);
}

#[test]
fn the_board_throttles_under_any_fault_temperature_a_client_sets() {
    use super::{CHIP_THROTTLE, throttle_in_effect};

    let setting = CHIP_THROTTLE.as_degrees_c();
    for fault in (0..=CHIP_FAULT.as_degrees_c() as u8).map(f32::from) {
        let in_effect =
            throttle_in_effect(CHIP_THROTTLE, Temperature::from_celsius(fault)).as_degrees_c();

        assert!(
            in_effect < fault,
            "{in_effect} C under a fault at {fault} C"
        );
        assert!(in_effect <= setting, "{in_effect} C at most the setting");
    }
    assert_eq!(
        throttle_in_effect(CHIP_THROTTLE, CHIP_FAULT),
        CHIP_THROTTLE,
        "the setting stands under the built-in fault temperature"
    );
}

#[test]
fn the_ceiling_steps_by_the_chip_temperature_error_within_the_range() {
    use super::{CHIP_THROTTLE, next_ceiling};
    use crate::types::Temperature;

    let throttle = CHIP_THROTTLE.as_degrees_c();
    let step = |current: f32, over: f32| {
        next_ceiling(
            current,
            Temperature::from_celsius(throttle + over),
            CHIP_THROTTLE,
        )
    };

    let (fall_by_5, fall_by_10) = (1.0 - step(1.0, 5.0), 1.0 - step(1.0, 10.0));
    assert!(fall_by_5 > 0.0, "over the throttle temperature it falls");
    assert!(
        (fall_by_10 - 2.0 * fall_by_5).abs() < 1e-6,
        "by twice as much for twice the error"
    );
    assert_eq!(step(0.5, 0.0), 0.5, "at the throttle temperature it stays");
    assert!(step(0.5, -8.0) > 0.5, "under it the ceiling climbs");
    assert_eq!(step(1.0, -30.0), 1.0, "and never past full");
    assert_eq!(step(0.01, 30.0), 0.0, "nor below nothing");
}

#[test]
fn a_clear_is_refused_while_any_of_the_three_sensors_reads_at_its_fault_temperature() {
    let board = Board::attach();
    board
        .request(&[
            (THROTTLE, 50.0),
            (CHIP_FAULT_SETTING, 60.0),
            (PCB_FAULT_SETTING, 45.0),
        ])
        .expect("lower fault temperatures");
    board.stop();

    for (chip, left, right, refusal) in [
        (60.0, 30.0, 30.0, "chip 0 reads 60.0 C"),
        (50.0, 45.0, 30.0, "pcb left reads 45.0 C"),
        (50.0, 30.0, 45.0, "pcb right reads 45.0 C"),
    ] {
        board.publish(chip, left, right);

        let reason = board.tree.clear().expect_err("a sensor too hot");

        assert!(reason.contains(refusal), "{reason}");
        assert_eq!(
            board.state(),
            (Some(BoardFault::OverTemperature), MemberStatus::Faulted)
        );
    }

    board.publish(59.5, 44.5, 44.5);
    board.tree.clear().expect("all three sensors under it");
    assert_eq!(board.state(), (None, MemberStatus::Present));
}

/// Normal PCB temperature well below [`PCB_FAULT`].
const MILD: Option<f32> = Some(40.0);

/// Normal chip temperature well below [`CHIP_FAULT`].
const COOL_CHIP: Option<f32> = Some(50.0);

/// Monitor pass inputs as `(rail_on, chip_c, pcb_left_c,
/// pcb_right_c)`.
type Pass = (bool, Option<f32>, Option<f32>, Option<f32>);

/// Evaluates a sequence of passes through [`judge_pass`].
fn judge(run: &[Pass]) -> Vec<Option<ThermalStop>> {
    let celsius = |degrees: Option<f32>| degrees.map(Temperature::from_celsius);
    let mut bad_passes = BadPasses::default();
    run.iter()
        .map(|(rail_on, chip, left, right)| {
            judge_pass(
                &mut bad_passes,
                *rail_on,
                celsius(*chip),
                [(PCB_LEFT, celsius(*left)), (PCB_RIGHT, celsius(*right))],
                CHIP_FAULT,
                PCB_FAULT,
            )
        })
        .collect()
}

#[test]
fn a_chip_at_its_fault_temperature_stops_the_board_at_once() {
    let hot_chip = Some(CHIP_FAULT.as_degrees_c());

    let found = judge(&[(true, hot_chip, MILD, MILD)]);

    let stop = ThermalStop::over(CHIP_0, CHIP_FAULT, CHIP_FAULT);
    assert_eq!(found, [Some(stop)]);
}

#[test]
fn a_board_sensor_at_its_fault_temperature_stops_the_board_on_the_third_pass() {
    let hot = Some(PCB_FAULT.as_degrees_c());

    let found = judge(&[
        (true, COOL_CHIP, MILD, hot),
        (true, COOL_CHIP, hot, MILD),
        (true, COOL_CHIP, MILD, hot),
    ]);

    let stop = ThermalStop::over(PCB_RIGHT, PCB_FAULT, PCB_FAULT);
    assert_eq!(found, [None, None, Some(stop)]);
}

#[test]
fn a_chip_that_does_not_read_stops_the_board_on_the_third_pass_with_the_rail_on() {
    let found = judge(&[(true, None, MILD, MILD); 3]);

    let stop = ThermalStop::unknown(CHIP_0, CHIP_FAULT);
    assert_eq!(found, [None, None, Some(stop)]);
}

#[test]
fn a_chip_that_does_not_read_counts_nothing_with_the_rail_off() {
    let found = judge(&[(false, None, MILD, MILD); 4]);
    assert_eq!(found, [None; 4]);

    // A pass with the rail off resets the consecutive bad-pass
    // count.
    let unread = |rail_on| (rail_on, None, MILD, MILD);
    let found = judge(&[unread(true), unread(true), unread(false), unread(true)]);
    assert_eq!(found, [None; 4]);
}

#[test]
fn a_hot_chip_stops_the_board_with_the_rail_off() {
    let hot = Temperature::from_celsius(CHIP_FAULT.as_degrees_c() + 5.0);

    let found = judge(&[(false, Some(hot.as_degrees_c()), MILD, MILD)]);

    assert_eq!(found, [Some(ThermalStop::over(CHIP_0, hot, CHIP_FAULT))]);
}

#[test]
fn a_hot_board_sensor_counts_with_the_rail_off() {
    let hot = Temperature::from_celsius(PCB_FAULT.as_degrees_c() + 5.0);

    let found = judge(&[(false, COOL_CHIP, Some(hot.as_degrees_c()), MILD); 3]);

    let stop = ThermalStop::over(PCB_LEFT, hot, PCB_FAULT);
    assert_eq!(found, [None, None, Some(stop)]);
}

#[test]
fn a_pass_that_is_bad_both_ways_counts_for_the_hot_sensor() {
    let hot = Some(PCB_FAULT.as_degrees_c() + 1.0);

    let found = judge(&[
        (true, None, MILD, MILD),
        (true, None, MILD, MILD),
        (true, None, hot, MILD),
    ]);

    let reasons: Vec<_> = found
        .iter()
        .map(|stop| stop.map(|stop| stop.reason))
        .collect();
    assert_eq!(reasons, [None, None, Some(BoardFault::OverTemperature)]);
}

/// Simulated I2C bus responding as a TPS546D24S when 12 V is on
/// and returning errors when 12 V is off.
struct RegulatorBus {
    powered: bool,
}

#[async_trait]
impl I2c for RegulatorBus {
    async fn write(&mut self, _addr: u8, _data: &[u8]) -> HwResult<()> {
        self.answer()
    }

    async fn read(&mut self, _addr: u8, _buffer: &mut [u8]) -> HwResult<()> {
        Err(HwError::NotSupported("plain read".into()))
    }

    async fn write_read(&mut self, _addr: u8, write: &[u8], read: &mut [u8]) -> HwResult<()> {
        self.answer()?;
        let bytes: &[u8] = match write[0] {
            c if c == PmbusCommand::IcDeviceId.as_u8() => &[6, 0x54, 0x49, 0x54, 0x6D, 0x24, 0x62],
            c if c == PmbusCommand::VoutMode.as_u8() => &[0x97],
            c if c == PmbusCommand::StatusWord.as_u8() => &[0x00, 0x00],
            c => return Err(HwError::Other(format!("no register 0x{c:02x}"))),
        };
        read.copy_from_slice(&bytes[..read.len()]);
        Ok(())
    }

    async fn set_frequency(&mut self, _hz: u32) -> HwResult<()> {
        Ok(())
    }
}

impl RegulatorBus {
    fn answer(&self) -> HwResult<()> {
        if self.powered {
            Ok(())
        } else {
            Err(HwError::Other("no acknowledge".into()))
        }
    }
}

/// GPIO pin double that records each written pin state.
#[derive(Default)]
struct EnablePin {
    written: Vec<PinValue>,
}

#[async_trait]
impl GpioPin for EnablePin {
    async fn set_mode(&mut self, _mode: PinMode) -> HwResult<()> {
        Ok(())
    }

    async fn write(&mut self, value: PinValue) -> HwResult<()> {
        self.written.push(value);
        Ok(())
    }

    async fn read(&mut self) -> HwResult<PinValue> {
        Ok(self.written.last().copied().unwrap_or(PinValue::Low))
    }
}

#[tokio::test]
async fn the_enable_pin_stays_low_while_the_regulator_does_not_answer() {
    let mut tps546 = Tps546::new(RegulatorBus { powered: false }, power_controller_config());
    let mut pwr_en = EnablePin::default();

    let configured = configure_power_controller(&mut tps546, &mut pwr_en).await;

    assert!(configured.is_err());
    assert_eq!(pwr_en.written, []);
}

#[tokio::test]
async fn the_enable_pin_goes_high_once_the_regulator_is_configured() {
    let mut tps546 = Tps546::new(RegulatorBus { powered: true }, power_controller_config());
    let mut pwr_en = EnablePin::default();

    configure_power_controller(&mut tps546, &mut pwr_en)
        .await
        .expect("a regulator that answers");

    assert!(tps546.is_configured());
    assert_eq!(pwr_en.written, [PinValue::High]);
}

#[test]
fn power_controller_config_sets_11v_vin_uv_warn_limit() {
    let cfg = power_controller_config();
    assert_eq!(cfg.vin_uv_warn_limit, Some(Voltage::from_volts(11.0)));
}

/// Shared mock state for EmberOne00 monitor tests.
struct MockBoardState {
    powered_12v: bool,
    fail_clear_faults: bool,
    fail_sync_writes: bool,
    status_word: u16,
    status_vout: u8,
    operation: u8,
    pcb_left_c: u8,
    pcb_right_c: u8,
    chip_0_c: Option<u8>,
    init_count: usize,
    pwr_en_writes: Vec<PinValue>,
    led_writes: Vec<(RgbColor, f32)>,
}

impl Default for MockBoardState {
    fn default() -> Self {
        Self {
            powered_12v: true,
            fail_clear_faults: false,
            fail_sync_writes: false,
            status_word: 0,
            status_vout: 0,
            operation: 0,
            pcb_left_c: 35,
            pcb_right_c: 36,
            chip_0_c: Some(50),
            init_count: 0,
            pwr_en_writes: Vec::new(),
            led_writes: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct MockI2c {
    state: Arc<parking_lot::Mutex<MockBoardState>>,
}

#[async_trait]
impl I2c for MockI2c {
    async fn write(&mut self, addr: u8, data: &[u8]) -> HwResult<()> {
        let mut st = self.state.lock();
        if addr == crate::peripheral::tps546::constants::DEFAULT_ADDRESS {
            if !st.powered_12v {
                return Err(HwError::Other("no acknowledge".into()));
            }
            if data.first() == Some(&PmbusCommand::ClearFaults.as_u8()) {
                if st.fail_clear_faults {
                    return Err(HwError::Other("clear faults failed".into()));
                }
                st.status_word = 0;
                st.status_vout = 0;
            }
            if matches!(
                data.first().copied(),
                Some(c)
                    if c == PmbusCommand::Operation.as_u8()
                        || c == PmbusCommand::VoutCommand.as_u8()
            ) && st.fail_sync_writes
                && st.pwr_en_writes.last() == Some(&PinValue::High)
            {
                return Err(HwError::Other("sync write failed".into()));
            }
            if data.first() == Some(&PmbusCommand::Operation.as_u8())
                && let Some(&val) = data.get(1)
            {
                st.operation = val;
            }
        }
        Ok(())
    }

    async fn read(&mut self, _addr: u8, _buffer: &mut [u8]) -> HwResult<()> {
        Err(HwError::NotSupported("plain read".into()))
    }

    async fn write_read(&mut self, addr: u8, write: &[u8], read: &mut [u8]) -> HwResult<()> {
        let mut st = self.state.lock();
        match addr {
            a if a == i2c_addr::TMP1075_LEFT => match write[0] {
                0x00 => {
                    let raw = ((st.pcb_left_c as u16) << 4) << 4;
                    read.copy_from_slice(&raw.to_be_bytes());
                    Ok(())
                }
                0x0F => {
                    read.copy_from_slice(&0x7500u16.to_be_bytes());
                    Ok(())
                }
                c => Err(HwError::Other(format!("unexpected TMP1075 reg 0x{c:02x}"))),
            },
            a if a == i2c_addr::TMP451_RIGHT => match write[0] {
                0x00 => {
                    read[0] = st.pcb_right_c;
                    Ok(())
                }
                0x15 | 0x10 => {
                    read[0] = 0;
                    Ok(())
                }
                0x02 => {
                    read[0] = if st.chip_0_c.is_some() { 0x00 } else { 0x04 };
                    Ok(())
                }
                0x01 => {
                    read[0] = st.chip_0_c.unwrap_or(0);
                    Ok(())
                }
                0xFE => {
                    read[0] = 0x55;
                    Ok(())
                }
                c => Err(HwError::Other(format!("unexpected TMP451 reg 0x{c:02x}"))),
            },
            a if a == crate::peripheral::tps546::constants::DEFAULT_ADDRESS => {
                if !st.powered_12v {
                    return Err(HwError::Other("no acknowledge".into()));
                }
                let status_bytes = st.status_word.to_le_bytes();
                let status_vout = [st.status_vout];
                let operation = [st.operation];
                let bytes: &[u8] = match write[0] {
                    c if c == PmbusCommand::IcDeviceId.as_u8() => {
                        st.init_count += 1;
                        &[6, 0x54, 0x49, 0x54, 0x6D, 0x24, 0x62]
                    }
                    c if c == PmbusCommand::VoutMode.as_u8() => &[0x97],
                    c if c == PmbusCommand::StatusWord.as_u8() => &status_bytes,
                    c if c == PmbusCommand::StatusVout.as_u8() => &status_vout,
                    c if c == PmbusCommand::StatusIout.as_u8()
                        || c == PmbusCommand::StatusInput.as_u8()
                        || c == PmbusCommand::StatusTemperature.as_u8()
                        || c == PmbusCommand::StatusCml.as_u8() =>
                    {
                        &[0x00]
                    }
                    c if c == PmbusCommand::Operation.as_u8() => &operation,
                    c if c == PmbusCommand::ReadVin.as_u8()
                        || c == PmbusCommand::ReadVout.as_u8()
                        || c == PmbusCommand::ReadIout.as_u8()
                        || c == PmbusCommand::ReadTemperature1.as_u8() =>
                    {
                        &[0x00, 0x00]
                    }
                    c => return Err(HwError::Other(format!("no register 0x{c:02x}"))),
                };
                read.copy_from_slice(&bytes[..read.len()]);
                Ok(())
            }
            _ => Err(HwError::Other(format!("unknown addr 0x{addr:02x}"))),
        }
    }

    async fn set_frequency(&mut self, _hz: u32) -> HwResult<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct SharedEnablePin {
    state: Arc<parking_lot::Mutex<MockBoardState>>,
}

#[async_trait]
impl GpioPin for SharedEnablePin {
    async fn set_mode(&mut self, _mode: PinMode) -> HwResult<()> {
        Ok(())
    }

    async fn write(&mut self, value: PinValue) -> HwResult<()> {
        self.state.lock().pwr_en_writes.push(value);
        Ok(())
    }

    async fn read(&mut self) -> HwResult<PinValue> {
        Ok(self
            .state
            .lock()
            .pwr_en_writes
            .last()
            .copied()
            .unwrap_or(PinValue::Low))
    }
}

struct RecordingLed {
    state: Arc<parking_lot::Mutex<MockBoardState>>,
}

#[async_trait]
impl RgbLed for RecordingLed {
    async fn set(&mut self, color: RgbColor, brightness: f32) -> HwResult<()> {
        self.state.lock().led_writes.push((color, brightness));
        Ok(())
    }
}

struct TestMonitorHarness {
    state: Arc<parking_lot::Mutex<MockBoardState>>,
    tree: BoardInTree,
    regulator: Regulator,
    monitor: EmberOne00Monitor<MockI2c, SharedEnablePin>,
    _client_request: ClientRequest,
    _run_signal: watch::Receiver<crate::asic::bm13xx::peripherals::RunSignal>,
}

impl TestMonitorHarness {
    fn new(initial_state: MockBoardState, regulator_ready: bool) -> Self {
        let state = Arc::new(parking_lot::Mutex::new(initial_state));
        let i2c = MockI2c {
            state: state.clone(),
        };
        let tps546 = Arc::new(Mutex::new(Tps546::new(
            i2c.clone(),
            power_controller_config(),
        )));
        let regulator = Regulator::new(
            Box::new(Tps546Regulator::new(tps546.clone())),
            core_rail_constraints(),
        );
        let tree = BoardInTree::attach(MODEL);
        let (attrs, client_request) = EmberOne00Attributes::attach(tree.board.clone(), &regulator);
        let (latch, run_signal) = FaultLatch::new(tree.board.clone(), attrs.fault.clone());
        let (power_ceiling, _rx) = watch::channel(1.0);
        let status_led = Arc::new(Mutex::new(StatusLed::new(
            Box::new(RecordingLed {
                state: state.clone(),
            }),
            Status::Initializing,
        )));
        let monitor = EmberOne00Monitor {
            temp_left: Tmp1075::new(i2c.clone(), i2c_addr::TMP1075_LEFT),
            temp_right: Tmp451::new(i2c, i2c_addr::TMP451_RIGHT),
            tps546,
            regulator: regulator.clone(),
            pwr_en: SharedEnablePin {
                state: state.clone(),
            },
            status_led,
            led_status: Status::Initializing,
            regulator_ready,
            attrs,
            latch,
            ceiling: 1.0,
            power_ceiling,
            bad_passes: BadPasses::default(),
            chip_0_mean: RunningMean::new(CHIP_TEMP_WINDOW),
            chip_0_read_failures: 0,
        };
        Self {
            state,
            tree,
            regulator,
            monitor,
            _client_request: client_request,
            _run_signal: run_signal,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn partial_init_failure_on_clear_faults_leaves_regulator_unconfigured_and_retries() {
    let mut harness = TestMonitorHarness::new(
        MockBoardState {
            powered_12v: true,
            fail_clear_faults: true,
            ..Default::default()
        },
        false,
    );
    let mut last_log = Instant::now();

    // On the first tick, init succeeds but clear_faults fails. The
    // regulator must be marked unconfigured and stay not ready.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(!harness.monitor.regulator_ready);
    assert!(!harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(harness.state.lock().pwr_en_writes, []);

    // Once clear_faults succeeds on the next tick, initialization
    // completes and raises pwr_en.
    harness.state.lock().fail_clear_faults = false;
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.regulator_ready);
    assert!(harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(harness.state.lock().pwr_en_writes, [PinValue::High]);
    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn partial_init_failure_on_sync_lowers_pwr_en_and_retries() {
    let mut harness = TestMonitorHarness::new(
        MockBoardState {
            powered_12v: true,
            fail_sync_writes: true,
            ..Default::default()
        },
        false,
    );
    // Record a voltage request so regulator.sync() writes
    // VOUT_COMMAND.
    let mut consumer = harness.regulator.consumer("test-thread");
    let _ = consumer
        .set_voltage(Voltage::from_volts(3.5)..=Voltage::from_volts(3.5))
        .await;
    let mut last_log = Instant::now();

    // On the first tick, sync fails after pwr_en rises. The
    // monitor must lower pwr_en and mark the chip unconfigured.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(!harness.monitor.regulator_ready);
    assert!(!harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(
        harness.state.lock().pwr_en_writes,
        [PinValue::High, PinValue::Low]
    );

    // On the next tick, sync succeeds, marking the regulator ready
    // and raising pwr_en again.
    harness.state.lock().fail_sync_writes = false;
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.regulator_ready);
    assert!(harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(
        harness.state.lock().pwr_en_writes,
        [PinValue::High, PinValue::Low, PinValue::High]
    );
    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn twelve_volt_loss_drops_pwr_en_and_recovers_when_power_returns() {
    let mut harness = TestMonitorHarness::new(MockBoardState::default(), false);
    let mut last_log = Instant::now();

    // Initial bring-up with 12 V on.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.regulator_ready);
    assert_eq!(harness.state.lock().init_count, 1);
    assert_eq!(harness.state.lock().pwr_en_writes, [PinValue::High]);

    // Lose 12 V while USB remains connected. Unreachable must
    // lower pwr_en and mark the chip unconfigured.
    harness.state.lock().powered_12v = false;
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(!harness.monitor.regulator_ready);
    assert!(!harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(
        harness.state.lock().pwr_en_writes,
        [PinValue::High, PinValue::Low]
    );

    // While 12 V stays off, pwr_en stays low.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(!harness.monitor.regulator_ready);
    assert_eq!(
        harness.state.lock().pwr_en_writes,
        [PinValue::High, PinValue::Low]
    );

    // Restore 12 V so the monitor re-initializes, raises pwr_en,
    // and syncs.
    harness.state.lock().powered_12v = true;
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.regulator_ready);
    assert!(harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(harness.state.lock().init_count, 2);
    assert_eq!(
        harness.state.lock().pwr_en_writes,
        [PinValue::High, PinValue::Low, PinValue::High]
    );
    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn pmbus_fault_does_not_drop_pwr_en_or_mark_unconfigured() {
    let mut harness = TestMonitorHarness::new(MockBoardState::default(), false);
    let mut last_log = Instant::now();

    // Bring up cleanly first.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.regulator_ready);

    // Inject a PMBus VOUT OV fault while 12 V is still present.
    {
        let mut st = harness.state.lock();
        st.status_word = 0x8000;
        st.status_vout = 0x80;
    }
    harness.monitor.monitor_tick(&mut last_log).await;

    assert!(
        harness.monitor.regulator_ready,
        "PMBus fault must not be treated as 12 V loss"
    );
    assert!(harness.monitor.tps546.lock().await.is_configured());
    assert_eq!(harness.state.lock().pwr_en_writes, [PinValue::High]);
    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn consecutive_remote_diode_failures_clear_stale_chip_mean() {
    let mut harness = TestMonitorHarness::new(
        MockBoardState {
            chip_0_c: Some(84),
            ..Default::default()
        },
        false,
    );
    let mut last_log = Instant::now();

    // Fill the window with hot samples slightly below the fault
    // threshold.
    for _ in 0..4 {
        harness.monitor.monitor_tick(&mut last_log).await;
    }
    assert_eq!(
        harness.tree.read("threads/0/chips/0/temperature_c"),
        json!(84.0)
    );

    // One transient failure keeps the window intact.
    harness.state.lock().chip_0_c = None;
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(!harness.monitor.chip_0_mean.is_empty());

    // A second failure clears the stale hot samples.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert!(harness.monitor.chip_0_mean.is_empty());

    // The first reading after the outage publishes 40 C directly
    // instead of averaging with the old 84 C samples.
    harness.state.lock().chip_0_c = Some(40);
    harness.monitor.monitor_tick(&mut last_log).await;
    assert_eq!(
        harness.tree.read("threads/0/chips/0/temperature_c"),
        json!(40.0)
    );
    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn monitor_transitions_status_led_across_idle_hashing_and_fault() {
    let mut harness = TestMonitorHarness::new(MockBoardState::default(), false);
    let mut last_log = Instant::now();

    assert_eq!(harness.monitor.led_status, Status::Initializing);

    // The first tick with the rail off transitions from
    // Initializing to Idle.
    harness.monitor.monitor_tick(&mut last_log).await;
    assert_eq!(harness.monitor.led_status, Status::Idle);

    // Enabling the core rail transitions the LED to Hashing.
    let mut consumer = harness.regulator.consumer("test-thread");
    consumer.enable().await.expect("enable succeeds");
    harness.monitor.monitor_tick(&mut last_log).await;
    assert_eq!(harness.monitor.led_status, Status::Hashing);

    // Clear the window so 90 C trips immediately and transitions
    // the LED to Fault.
    harness.monitor.chip_0_mean.clear();
    harness.state.lock().chip_0_c = Some(90);
    let stop = harness
        .monitor
        .monitor_tick(&mut last_log)
        .await
        .expect("over-temperature stop");
    assert!(harness.monitor.latch.stop(stop));
    harness.monitor.update_led().await;
    assert_eq!(harness.monitor.led_status, Status::Fault);

    // Extra bad ticks while faulted do not count bad passes or return
    // another stop.
    assert_eq!(harness.monitor.monitor_tick(&mut last_log).await, None);
    assert_eq!(harness.monitor.led_status, Status::Fault);

    // Cool down and clear the fault so the board resumes and restores
    // the LED.
    consumer.disable().await.expect("disable succeeds");
    harness.state.lock().chip_0_c = Some(40);
    harness.monitor.chip_0_mean.clear();
    harness.monitor.monitor_tick(&mut last_log).await;
    harness.tree.clear().expect("clear when cool");
    harness.monitor.latch.cleared().await;
    harness.monitor.bad_passes.reset();
    harness.monitor.chip_0_mean.clear();
    harness.monitor.update_led().await;
    assert_eq!(harness.monitor.led_status, Status::Idle);

    harness.monitor.status_led.lock().await.off().await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_partial_init_lowers_vddio_en_and_turns_off_led() {
    let state = Arc::new(parking_lot::Mutex::new(MockBoardState::default()));
    let mut vddio_en = EnablePin::default();
    vddio_en.write(PinValue::High).await.unwrap();
    let mut status_led = StatusLed::new(
        Box::new(RecordingLed {
            state: state.clone(),
        }),
        Status::Initializing,
    );

    cleanup_partial_init(&mut vddio_en, &mut status_led).await;
    tokio::task::yield_now().await;

    assert_eq!(vddio_en.written, [PinValue::High, PinValue::Low]);
    assert_eq!(
        state.lock().led_writes.last().copied(),
        Some((RgbColor::BLACK, 0.0))
    );
}

#[tokio::test(start_paused = true)]
async fn monitor_run_ticks_immediately_and_clears_stale_thermal_state_on_clear() {
    let harness = TestMonitorHarness::new(
        MockBoardState {
            pcb_left_c: 35,
            pcb_right_c: 36,
            chip_0_c: Some(50),
            ..Default::default()
        },
        false,
    );
    let state = harness.state.clone();
    let tree = harness.tree;
    let status_led = harness.monitor.status_led.clone();
    let cancel = CancellationToken::new();
    let task = harness.monitor.spawn(cancel.clone());

    // The first tick runs immediately without waiting for the 2 s
    // interval.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(tree.read("threads/0/chips/0/temperature_c"), json!(50.0));
    assert_eq!(state.lock().pwr_en_writes, [PinValue::High]);

    // Run two hot PCB passes (short of the three-pass limit), then
    // trip immediately on chip temperature.
    state.lock().pcb_left_c = 75;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(tree.read("fault"), json!(null));

    state.lock().chip_0_c = Some(100);
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(tree.read("fault"), json!("over_temperature"));

    // Cool all sensors and wait for the chip mean to drop below
    // the fault threshold.
    state.lock().pcb_left_c = 35;
    state.lock().chip_0_c = Some(40);
    tokio::time::sleep(Duration::from_secs(18)).await;
    tree.clear().expect("clear when cool");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tree.read("fault"), json!(null));

    // Clearing resets chip_0_mean and bad_passes, so one hot PCB
    // pass must not immediately re-trip.
    state.lock().pcb_left_c = 75;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(tree.read("fault"), json!(null));

    cancel.cancel();
    task.await.unwrap();
    status_led.lock().await.off().await;
}

#[tokio::test]
async fn disconnected_led_suppresses_hardware_writes_after_cancel() {
    let state = Arc::new(parking_lot::Mutex::new(MockBoardState::default()));
    let hardware_gone = CancellationToken::new();
    let mut led = DisconnectedLed {
        inner: Box::new(RecordingLed {
            state: state.clone(),
        }),
        hardware_gone: hardware_gone.clone(),
    };

    led.set(RgbColor::WHITE, 1.0).await.unwrap();
    assert_eq!(state.lock().led_writes.len(), 1);

    hardware_gone.cancel();
    led.set(RgbColor::RED, 1.0).await.unwrap();
    led.off().await.unwrap();
    assert_eq!(
        state.lock().led_writes.len(),
        1,
        "disconnected LED must not issue hardware writes"
    );
}
