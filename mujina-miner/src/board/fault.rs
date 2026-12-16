//! Thermal fault handling shared across hashboards.
//!
//! Each board's monitor evaluates its own sensors on each pass. This
//! module implements the shared fault lifecycle: fault reasons reported
//! to clients, consecutive bad-pass counting, hash thread stop
//! signaling, and fault-clear validation.

use serde_json::Value;
use tokio::sync::watch;

use super::BoardAttributes;
use crate::asic::bm13xx::peripherals::RunSignal;
use crate::systree::{AttributeValue, Fault};
use crate::tracing::prelude::*;
use crate::types::Temperature;

/// Consecutive bad thermal passes required to trigger a thermal stop.
const BAD_PASS_LIMIT: u32 = 3;

/// Sensor label for the first chip's diode in fault logs and clear
/// refusals.
pub(super) const CHIP_0: &str = "chip 0";

/// Reason a board stopped its hash chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BoardFault {
    /// A temperature sensor reached or exceeded its fault threshold.
    OverTemperature,

    /// The chip temperature could not be read for [`BAD_PASS_LIMIT`]
    /// consecutive monitor passes.
    TemperatureUnknown,
}

impl BoardFault {
    /// Returns the fault identifier string reported to clients.
    fn as_str(self) -> &'static str {
        match self {
            Self::OverTemperature => "over_temperature",
            Self::TemperatureUnknown => "temperature_unknown",
        }
    }
}

impl AttributeValue for BoardFault {
    fn to_json(&self) -> Value {
        self.as_str().into()
    }
}

/// Thermal fault condition detected during a monitor pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ThermalStop {
    pub reason: BoardFault,

    /// Name of the sensor that triggered the stop.
    pub sensor: &'static str,

    /// Measured temperature, or `None` when the sensor failed to read.
    pub reading: Option<Temperature>,

    /// Active fault threshold for the sensor.
    pub fault_temperature: Temperature,
}

impl ThermalStop {
    /// Creates a stop for a sensor at or above its fault temperature.
    pub fn over(
        sensor: &'static str,
        reading: Temperature,
        fault_temperature: Temperature,
    ) -> Self {
        Self {
            reason: BoardFault::OverTemperature,
            sensor,
            reading: Some(reading),
            fault_temperature,
        }
    }

    /// Creates a stop for a sensor that failed to produce a reading.
    pub fn unknown(sensor: &'static str, fault_temperature: Temperature) -> Self {
        Self {
            reason: BoardFault::TemperatureUnknown,
            sensor,
            reading: None,
            fault_temperature,
        }
    }
}

/// Counter for consecutive bad thermal monitor passes.
#[derive(Default)]
pub(super) struct BadPasses(u32);

impl BadPasses {
    /// Records one monitor pass and returns a stop once the bad-pass
    /// limit is reached.
    ///
    /// Passing `Some(stop)` increments the counter; once it reaches
    /// [`BAD_PASS_LIMIT`], this method resets the counter and returns
    /// that stop. A mixed run of bad reasons therefore triggers with
    /// the reason from the final pass. Passing `None` resets the
    /// counter to zero.
    pub fn count(&mut self, bad: Option<ThermalStop>) -> Option<ThermalStop> {
        let Some(stop) = bad else {
            self.0 = 0;
            return None;
        };

        self.0 += 1;
        if self.0 < BAD_PASS_LIMIT {
            warn!(
                reason = stop.reason.as_str(),
                sensor = stop.sensor,
                reading_c = ?stop.reading.map(Temperature::as_degrees_c),
                consecutive = self.0,
                "Bad thermal pass"
            );
            return None;
        }

        self.at_once(stop)
    }

    /// Resets the bad-pass counter and returns `stop` immediately.
    ///
    /// Used when a sensor condition requires an immediate stop without
    /// waiting for [`BAD_PASS_LIMIT`] passes. Resetting the counter
    /// ensures counting starts from zero after the fault is cleared.
    pub fn at_once(&mut self, stop: ThermalStop) -> Option<ThermalStop> {
        self.0 = 0;
        Some(stop)
    }

    /// Resets the consecutive bad-pass count to zero.
    pub fn reset(&mut self) {
        self.0 = 0;
    }
}

/// Coordinates a board's systree fault with its hash thread run signal.
///
/// Owned by the board's monitor task. Calling [`stop`](Self::stop)
/// raises the fault and signals the hash thread to stop the chain. The
/// chain remains stopped until a client clears the fault.
pub(super) struct FaultLatch {
    board: BoardAttributes,
    fault: Fault<BoardFault>,
    run_signal: watch::Sender<RunSignal>,

    /// Watch receiver notified whenever the fault is raised or cleared.
    changes: watch::Receiver<Option<BoardFault>>,
}

impl FaultLatch {
    /// Creates a fault latch and returns it with the hash thread's run
    /// signal receiver.
    pub fn new(
        board: BoardAttributes,
        fault: Fault<BoardFault>,
    ) -> (Self, watch::Receiver<RunSignal>) {
        let (run_signal, thread_signal) = watch::channel(RunSignal::Run);
        let latch = Self {
            changes: fault.subscribe(),
            board,
            fault,
            run_signal,
        };
        (latch, thread_signal)
    }

    /// Returns `true` if the latch has stopped the chain or the fault
    /// is raised.
    pub fn is_faulted(&self) -> bool {
        *self.run_signal.borrow() == RunSignal::Stop || self.fault.get().is_some()
    }

    /// Signals the hash thread to stop the chain and raises the fault.
    ///
    /// Returns `true` when transitioning into the faulted state, or
    /// `false` if a fault is already active. Raising the fault marks
    /// the board faulted in the same systree write. The hash thread
    /// powers down the chips and core rail asynchronously, and this
    /// method does not wait for it. Calling `stop` while already
    /// faulted preserves the original fault reason.
    pub fn stop(&self, stop: ThermalStop) -> bool {
        if self.fault.get().is_some() {
            return false;
        }

        error!(
            board = %self.board.key(),
            reason = stop.reason.as_str(),
            sensor = stop.sensor,
            reading_c = ?stop.reading.map(Temperature::as_degrees_c),
            fault_temperature_c = stop.fault_temperature.as_degrees_c(),
            "Thermal stop. The chain stays off until a client clears the fault"
        );
        self.run_signal.send_replace(RunSignal::Stop);
        self.board.write().raise(&self.fault, stop.reason);
        true
    }

    /// Waits for a client to clear the fault, then resumes the hash
    /// thread.
    ///
    /// Resolves only when leaving `RunSignal::Stop`, ignoring redundant
    /// `null` writes while the board is not faulted. This future is
    /// cancellation-safe for use in `tokio::select!`.
    pub async fn cleared(&mut self) {
        loop {
            // The latch owns a handle to the fault, so the watch
            // channel stays open.
            let _ = self.changes.changed().await;

            // Raising the fault also wakes the receiver, and redundant
            // clears while running must not trigger a resume.
            if self.changes.borrow_and_update().is_none()
                && *self.run_signal.borrow() == RunSignal::Stop
            {
                break;
            }
        }

        info!(
            board = %self.board.key(),
            "Fault cleared. The chain may run again"
        );
        self.run_signal.send_replace(RunSignal::Run);
    }
}

/// Validates that a sensor reading is below its fault temperature
/// before allowing a fault clear.
///
/// Returns `Ok(())` when `reading` is `None` or strictly below
/// `fault_temperature`, and an error message otherwise. Fault-clear
/// callbacks run while the systree lock is active, so callers pass
/// values read from attribute handles rather than querying the tree.
pub(super) fn cool_enough(
    sensor: &str,
    reading: Option<Temperature>,
    fault_temperature: Temperature,
) -> Result<(), String> {
    match reading {
        Some(reading) if reading >= fault_temperature => Err(format!(
            "{sensor} reads {reading}, which is not under its \
             fault temperature of {fault_temperature}"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use tokio::time::timeout;

    use super::*;
    use crate::board::testing::{self, BoardInTree};

    /// Test harness pairing a board in the systree with its fault
    /// latch and hash thread run signal.
    struct Board {
        tree: BoardInTree,
        latch: FaultLatch,
        run_signal: watch::Receiver<RunSignal>,
    }

    impl Board {
        fn attach() -> Self {
            let tree = BoardInTree::attach(testing::MODEL);
            let board = tree.board.clone();
            let fault = board.cursor().fault("fault", &board.status);
            let (latch, run_signal) = FaultLatch::new(board, fault);
            Self {
                tree,
                latch,
                run_signal,
            }
        }

        /// Returns the board's fault and status JSON values.
        fn state(&self) -> (Value, Value) {
            (self.tree.read("fault"), self.tree.read("status"))
        }
    }

    fn celsius(degrees: f32) -> Temperature {
        Temperature::from_celsius(degrees)
    }

    /// Returns a stop for a chip 1 C above its fault temperature.
    fn hot_chip() -> ThermalStop {
        ThermalStop::over(CHIP_0, celsius(81.0), celsius(80.0))
    }

    /// Returns a stop for an unreadable chip sensor.
    fn unread_chip() -> ThermalStop {
        ThermalStop::unknown(CHIP_0, celsius(80.0))
    }

    /// Runs a sequence of passes through [`BadPasses`] and returns the
    /// resulting fault reason for each pass.
    fn count(run: &[Option<ThermalStop>]) -> Vec<Option<BoardFault>> {
        let mut bad_passes = BadPasses::default();
        run.iter()
            .map(|bad| bad_passes.count(*bad).map(|stop| stop.reason))
            .collect()
    }

    const OVER: Option<BoardFault> = Some(BoardFault::OverTemperature);
    const UNKNOWN: Option<BoardFault> = Some(BoardFault::TemperatureUnknown);

    #[test]
    fn the_third_bad_pass_in_a_row_stops_for_the_stop_it_calls_for() {
        let mut bad_passes = BadPasses::default();

        assert_eq!(bad_passes.count(Some(hot_chip())), None);
        assert_eq!(bad_passes.count(Some(hot_chip())), None);
        assert_eq!(bad_passes.count(Some(hot_chip())), Some(hot_chip()));
    }

    #[test]
    fn a_good_pass_starts_the_count_again() {
        let bad = Some(hot_chip());

        let found = count(&[bad, bad, None, bad, bad, bad]);

        assert_eq!(found, [None, None, None, None, None, OVER]);
    }

    #[test]
    fn a_mixed_run_of_bad_passes_stops_for_the_reason_of_the_last() {
        let (hot, unread) = (Some(hot_chip()), Some(unread_chip()));

        assert_eq!(count(&[unread, unread, hot]), [None, None, OVER]);
        assert_eq!(count(&[hot, hot, unread]), [None, None, UNKNOWN]);
    }

    #[test]
    fn a_stop_starts_the_count_again() {
        let found = count(&[Some(hot_chip()); 6]);

        assert_eq!(found, [None, None, OVER, None, None, OVER]);
    }

    #[test]
    fn a_stop_that_needs_no_count_starts_the_count_again() {
        let mut bad_passes = BadPasses::default();
        bad_passes.count(Some(unread_chip()));
        bad_passes.count(Some(unread_chip()));

        assert_eq!(bad_passes.at_once(hot_chip()), Some(hot_chip()));

        assert_eq!(bad_passes.count(Some(unread_chip())), None);
        assert_eq!(bad_passes.count(Some(unread_chip())), None);
    }

    #[test]
    fn a_sensor_at_its_fault_temperature_refuses_a_clear() {
        let fault = celsius(70.0);

        let reason = cool_enough("pcb left", Some(fault), fault).expect_err("a sensor too hot");

        assert!(
            reason.contains(&format!("pcb left reads {fault}")),
            "{reason}"
        );
        assert!(
            reason.contains(&format!("fault temperature of {fault}")),
            "{reason}"
        );
    }

    #[test]
    fn a_sensor_under_its_fault_temperature_or_without_a_reading_refuses_nothing() {
        let fault = celsius(70.0);

        assert_eq!(cool_enough("pcb left", Some(celsius(69.5)), fault), Ok(()));
        assert_eq!(cool_enough("pcb left", None, fault), Ok(()));
    }

    #[test]
    fn a_stop_tells_the_thread_to_stop_and_marks_the_board_faulted() {
        let board = Board::attach();
        assert_eq!(board.state(), (json!(null), json!("present")));
        assert!(!board.latch.is_faulted());

        assert!(board.latch.stop(hot_chip()));

        assert!(board.latch.is_faulted());
        assert_eq!(*board.run_signal.borrow(), RunSignal::Stop);
        assert_eq!(board.state(), (json!("over_temperature"), json!("faulted")));
    }

    #[test]
    fn a_second_stop_leaves_the_first_reason_and_sends_nothing() {
        let mut board = Board::attach();
        assert!(board.latch.stop(unread_chip()));
        board.run_signal.mark_unchanged();

        assert!(!board.latch.stop(hot_chip()));

        assert_eq!(
            board.state(),
            (json!("temperature_unknown"), json!("faulted"))
        );
        assert!(!board.run_signal.has_changed().expect("the latch is alive"));
    }

    #[test]
    fn reset_clears_bad_passes_count() {
        let mut bad_passes = BadPasses::default();
        assert_eq!(bad_passes.count(Some(hot_chip())), None);
        assert_eq!(bad_passes.count(Some(hot_chip())), None);

        bad_passes.reset();

        assert_eq!(bad_passes.count(Some(hot_chip())), None);
        assert_eq!(bad_passes.count(Some(hot_chip())), None);
        assert_eq!(bad_passes.count(Some(hot_chip())), Some(hot_chip()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_clear_by_a_client_lets_the_thread_run() {
        let mut board = Board::attach();
        assert!(board.latch.stop(hot_chip()));

        board.tree.clear().expect("a clear the board takes");
        timeout(Duration::from_secs(1), board.latch.cleared())
            .await
            .expect("the latch saw the clear");

        assert!(!board.latch.is_faulted());
        assert_eq!(*board.run_signal.borrow(), RunSignal::Run);
        assert_eq!(board.state(), (json!(null), json!("present")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_raise_does_not_let_the_thread_run() {
        let mut board = Board::attach();
        assert!(board.latch.stop(hot_chip()));

        let waited = timeout(Duration::from_secs(60), board.latch.cleared()).await;

        assert!(waited.is_err(), "the raise read as a clear");
        assert_eq!(*board.run_signal.borrow(), RunSignal::Stop);
    }

    #[tokio::test(start_paused = true)]
    async fn a_redundant_clear_when_not_faulted_does_not_fire() {
        let mut board = Board::attach();
        board.run_signal.mark_unchanged();

        board.tree.clear().expect("redundant clear is allowed");
        let waited = timeout(Duration::from_secs(1), board.latch.cleared()).await;

        assert!(waited.is_err(), "cleared() must ignore clear when running");
        assert!(!board.run_signal.has_changed().expect("the latch is alive"));
    }
}
