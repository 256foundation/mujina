//! Tests for the regulator, against a fake driver.

use std::time::Duration;

use tokio::time::{Instant, sleep, timeout};

use super::fake::{FakeChip, Health, Write};
use super::*;
use crate::types::Voltage;

/// The output's ramp rate in the tests, 100 mV in 10 ms.
const RAMP_RATE: RampRate = RampRate::from_uv_per_us(10);

/// The output's turn-on time in the tests.
const TURN_ON_TIME: Duration = Duration::from_millis(5);

fn mv(mv: i32) -> Voltage {
    Voltage::from_mv(mv)
}

/// Returns a regulator for 1.0--1.3 V and its fake chip.
fn rail() -> (Regulator, FakeChip) {
    rail_ramping_at(RAMP_RATE)
}

fn rail_ramping_at(ramp_rate: RampRate) -> (Regulator, FakeChip) {
    let chip = FakeChip::default();
    let constraints = Constraints {
        voltage: mv(1000)..=mv(1300),
        ramp_rate,
        turn_on_time: TURN_ON_TIME,
    };
    (Regulator::new(Box::new(chip.clone()), constraints), chip)
}

/// Returns the consumer's next event, if one is waiting.
async fn next_event(consumer: &mut Consumer) -> Option<Event> {
    timeout(Duration::from_secs(1), consumer.event()).await.ok()
}

/// Waits long enough for a task that a drop started to finish.
async fn let_the_drop_finish() {
    sleep(Duration::from_secs(1)).await;
}

// The decision

#[tokio::test(start_paused = true)]
async fn the_set_point_is_the_highest_minimum_of_the_requests() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    let alone = a.set_voltage(mv(1100)..=mv(1250)).await.unwrap();
    let together = b.set_voltage(mv(1150)..=mv(1300)).await.unwrap();

    assert_eq!(alone, mv(1100));
    assert_eq!(together, mv(1150));
    assert_eq!(chip.set_point(), Some(mv(1150)));
    assert_eq!(a.voltage(), mv(1150));
}

#[tokio::test(start_paused = true)]
async fn a_lower_minimum_from_another_consumer_does_not_lower_the_set_point() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1200)..=mv(1250)).await.unwrap();

    let given = b.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(given, mv(1200));
    assert_eq!(chip.set_point(), Some(mv(1200)));
}

#[tokio::test(start_paused = true)]
async fn a_minimum_above_the_lowest_maximum_is_refused() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1250)).await.unwrap();

    let refused = b.set_voltage(mv(1260)..=mv(1300)).await;

    assert!(matches!(
        refused,
        Err(Error::Refused { asked, available })
            if asked == (mv(1260)..=mv(1300)) && available == (mv(1100)..=mv(1250))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_refusal_leaves_the_earlier_request_and_writes_nothing() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    b.set_voltage(mv(1050)..=mv(1150)).await.unwrap();
    let before = chip.writes();

    let refused = b.set_voltage(mv(1250)..=mv(1300)).await;

    assert!(matches!(refused, Err(Error::Refused { .. })));
    assert_eq!(chip.writes(), before);
    assert_eq!(b.voltage(), mv(1100));
    // The earlier maximum of `b` still limits `a`.
    let limited = a.set_voltage(mv(1160)..=mv(1200)).await;
    assert!(matches!(limited, Err(Error::Refused { .. })));
}

#[tokio::test(start_paused = true)]
async fn a_request_below_the_constraint_minimum_is_raised_to_it() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    let given = a.set_voltage(mv(500)..=mv(1100)).await.unwrap();

    assert_eq!(given, mv(1000));
    assert_eq!(chip.set_point(), Some(mv(1000)));
}

#[tokio::test(start_paused = true)]
async fn a_maximum_above_the_constraint_maximum_is_lowered_to_it() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let b = regulator.consumer("b");

    let given = a.set_voltage(mv(1200)..=mv(2000)).await.unwrap();

    assert_eq!(given, mv(1200));
    assert_eq!(regulator.available_to(b.id()), mv(1200)..=mv(1300));
}

#[tokio::test(start_paused = true)]
async fn a_request_wholly_outside_the_constraints_is_refused() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    let above = a.set_voltage(mv(1400)..=mv(1500)).await;
    let below = a.set_voltage(mv(500)..=mv(900)).await;

    assert!(matches!(above, Err(Error::Refused { .. })));
    assert!(matches!(below, Err(Error::Refused { .. })));
    assert_eq!(chip.writes(), []);
}

#[tokio::test(start_paused = true)]
async fn a_request_with_its_minimum_above_its_maximum_is_refused() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");

    let refused = a.set_voltage(mv(1200)..=mv(1100)).await;

    assert!(matches!(refused, Err(Error::Refused { .. })));
}

#[tokio::test(start_paused = true)]
async fn with_no_requests_the_set_point_is_the_constraint_minimum() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    assert_eq!(regulator.voltage(), mv(1000));

    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    a.clear_voltage().await.unwrap();

    assert_eq!(regulator.voltage(), mv(1000));
    assert_eq!(chip.set_point(), Some(mv(1000)));
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_with_no_request_writes_nothing() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    a.clear_voltage().await.unwrap();

    assert_eq!(chip.writes(), []);
    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn an_enable_with_no_requests_writes_the_constraint_minimum_first() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    a.enable().await.unwrap();

    assert_eq!(chip.writes(), [Write::SetPoint(mv(1000)), Write::Enable]);
}

// The output

#[tokio::test(start_paused = true)]
async fn the_output_is_on_while_one_consumer_wants_it() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    a.enable().await.unwrap();
    b.enable().await.unwrap();
    a.disable().await.unwrap();
    assert!(chip.is_on());

    b.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn one_disable_undoes_two_enables_of_a_consumer() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    a.enable().await.unwrap();
    a.enable().await.unwrap();
    assert!(chip.is_on());

    a.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn the_regulator_says_the_output_is_on_while_a_consumer_has_it_enabled() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    assert!(!regulator.is_enabled());

    a.enable().await.unwrap();
    b.enable().await.unwrap();
    a.disable().await.unwrap();
    assert!(regulator.is_enabled());

    b.disable().await.unwrap();
    assert!(!regulator.is_enabled());

    // The answer comes from the record, so a chip that cannot be
    // read changes nothing.
    a.enable().await.unwrap();
    chip.turn(Health::NotReady);
    assert!(regulator.is_enabled());
}

#[tokio::test(start_paused = true)]
async fn the_output_is_off_on_record_after_a_failed_enable() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::Failing);

    a.enable().await.unwrap_err();

    assert!(!regulator.is_enabled());
}

#[tokio::test(start_paused = true)]
async fn a_request_counts_without_an_enable() {
    let (regulator, chip) = rail();
    let mut user = regulator.consumer("user");
    let mut bystander = regulator.consumer("bystander");
    user.enable().await.unwrap();
    user.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    let given = bystander.set_voltage(mv(1200)..=mv(1300)).await.unwrap();

    assert_eq!(given, mv(1200));
    assert_eq!(chip.set_point(), Some(mv(1200)));
    assert!(chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn a_dropped_consumer_withdraws_its_request_and_its_enable() {
    let (regulator, chip) = rail();
    let mut going = regulator.consumer("going");
    let mut staying = regulator.consumer("staying");
    staying.set_voltage(mv(1100)..=mv(1300)).await.unwrap();
    going.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    going.enable().await.unwrap();

    drop(going);
    let_the_drop_finish().await;

    assert!(!chip.is_on());
    assert_eq!(chip.set_point(), Some(mv(1100)));
    assert_eq!(staying.voltage(), mv(1100));
}

#[test]
fn a_consumer_dropped_outside_a_runtime_withdraws_its_request() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let (regulator, chip) = rail();
    let mut going = regulator.consumer("going");
    let mut staying = regulator.consumer("staying");
    runtime
        .block_on(going.set_voltage(mv(1200)..=mv(1300)))
        .unwrap();

    drop(going);

    // The chip follows at the next call on the regulator.
    let given = runtime
        .block_on(staying.set_voltage(mv(1050)..=mv(1100)))
        .unwrap();
    assert_eq!(given, mv(1050));
    assert_eq!(chip.set_point(), Some(mv(1050)));
}

// The waits

#[tokio::test(start_paused = true)]
async fn a_set_point_change_waits_for_the_output_to_ramp() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    a.enable().await.unwrap();

    let start = Instant::now();
    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();
    let small = start.elapsed();
    let start = Instant::now();
    a.set_voltage(mv(1300)..=mv(1300)).await.unwrap();
    let large = start.elapsed();
    let start = Instant::now();
    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();
    let down = start.elapsed();

    assert_eq!(small, Duration::from_millis(10));
    assert_eq!(large, 2 * small);
    assert_eq!(down, large);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_keeps_the_set_point_does_not_wait() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.enable().await.unwrap();
    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap();

    let start = Instant::now();
    b.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_set_point_change_with_the_output_off_does_not_wait() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    let start = Instant::now();
    a.set_voltage(mv(1300)..=mv(1300)).await.unwrap();

    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(chip.set_point(), Some(mv(1300)));
}

#[tokio::test(start_paused = true)]
async fn an_instant_ramp_rate_does_not_wait() {
    let (regulator, _chip) = rail_ramping_at(RampRate::INSTANT);
    let mut a = regulator.consumer("a");
    a.enable().await.unwrap();

    let start = Instant::now();
    a.set_voltage(mv(1300)..=mv(1300)).await.unwrap();

    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn turning_the_output_on_waits_the_turn_on_time() {
    let (regulator, _chip) = rail();
    let mut first = regulator.consumer("first");
    let mut second = regulator.consumer("second");

    let start = Instant::now();
    first.enable().await.unwrap();
    let turned_on = start.elapsed();
    let start = Instant::now();
    second.enable().await.unwrap();
    let already_on = start.elapsed();

    assert_eq!(turned_on, TURN_ON_TIME);
    assert_eq!(already_on, Duration::ZERO);
}

#[test]
fn a_ramp_time_rounds_up_to_a_whole_microsecond() {
    let rate = RampRate::from_uv_per_us(1000);

    let time = rate.ramp_time(Voltage::from_uv(1_000_000), Voltage::from_uv(1_000_001));

    assert_eq!(time, Duration::from_micros(1));
}

#[test]
fn a_rate_in_millivolts_is_a_thousand_times_as_many_microvolts() {
    // 0.251 * 1000.0 rounds slightly below 251.0 in f32.
    let inexact = RampRate::from_mv_per_us(0.251);
    let whole = RampRate::from_mv_per_us(1.0);

    assert_eq!(inexact, RampRate::from_uv_per_us(251));
    assert_eq!(whole, RampRate::from_uv_per_us(1000));
}

#[tokio::test(start_paused = true)]
async fn a_write_after_a_failed_one_waits_as_for_the_longest_move() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    a.enable().await.unwrap();
    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();
    chip.turn(Health::Failing);
    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap_err();
    chip.turn(Health::Ready);

    // The failed write may have moved the output anywhere, and the
    // constraint maximum is the farthest it can be from 1.1 V.
    let start = Instant::now();
    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(start.elapsed(), Duration::from_millis(20));
}

// A driver that is not ready, or fails

#[tokio::test(start_paused = true)]
async fn a_request_is_recorded_while_the_driver_is_not_ready() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    chip.turn(Health::NotReady);

    let given = a.set_voltage(mv(1200)..=mv(1250)).await.unwrap();

    assert_eq!(given, mv(1200));
    assert_eq!(a.voltage(), mv(1200));
    assert_eq!(chip.writes(), []);
    // The recorded request limits the other consumer.
    let refused = b.set_voltage(mv(1260)..=mv(1300)).await;
    assert!(matches!(refused, Err(Error::Refused { .. })));
}

#[tokio::test(start_paused = true)]
async fn an_enable_fails_while_the_driver_is_not_ready() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::NotReady);

    let refused = a.enable().await;

    assert!(matches!(refused, Err(Error::Driver(DriverError::NotReady))));
    // The enable was not recorded, so the sync leaves the output off.
    chip.turn(Health::Ready);
    regulator.sync().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn a_sync_writes_the_requests_recorded_while_the_driver_was_not_ready() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::NotReady);
    a.set_voltage(mv(1200)..=mv(1250)).await.unwrap();
    assert!(matches!(
        regulator.sync().await,
        Err(Error::Driver(DriverError::NotReady))
    ));

    chip.turn(Health::Ready);
    regulator.sync().await.unwrap();
    a.enable().await.unwrap();

    assert_eq!(chip.writes(), [Write::SetPoint(mv(1200)), Write::Enable]);
}

#[tokio::test(start_paused = true)]
async fn a_sync_that_writes_the_chip_tells_the_consumers_it_is_ready() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::NotReady);
    assert!(matches!(
        regulator.sync().await,
        Err(Error::Driver(DriverError::NotReady))
    ));
    assert_eq!(next_event(&mut a).await, None);

    chip.turn(Health::Ready);
    regulator.sync().await.unwrap();

    assert_eq!(next_event(&mut a).await, Some(Event::Ready));
}

#[tokio::test(start_paused = true)]
async fn a_sync_writes_the_set_point_again() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    a.set_voltage(mv(1200)..=mv(1250)).await.unwrap();

    regulator.sync().await.unwrap();

    assert_eq!(
        chip.writes(),
        [Write::SetPoint(mv(1200)), Write::SetPoint(mv(1200))]
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_restores_the_earlier_request() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    chip.turn(Health::Failing);

    let failed = a.set_voltage(mv(1250)..=mv(1300)).await;

    assert!(matches!(failed, Err(Error::Driver(_))));
    assert_eq!(a.voltage(), mv(1100));
    assert_eq!(regulator.available_to(b.id()), mv(1100)..=mv(1200));
    // The chip may have taken the failed write, so the next call
    // writes the set point again.
    chip.turn(Health::Ready);
    let given = b.set_voltage(mv(1000)..=mv(1300)).await.unwrap();
    assert_eq!(given, mv(1100));
    assert_eq!(
        chip.writes(),
        [Write::SetPoint(mv(1100)), Write::SetPoint(mv(1100))]
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_withdrawal_keeps_the_request() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    chip.turn(Health::Failing);

    let failed = a.clear_voltage().await;

    assert!(matches!(failed, Err(Error::Driver(_))));
    assert_eq!(regulator.available_to(b.id()), mv(1100)..=mv(1200));
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_shows_its_cause_as_text() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::Failing);

    let failed = a.enable().await.unwrap_err();

    let text = failed.to_string();
    assert!(text.contains("the bus did not answer"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_enable_is_not_recorded() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    chip.turn(Health::Failing);

    let failed = a.enable().await;

    assert!(matches!(failed, Err(Error::Driver(_))));
    // With the enable of `a` on record, the disable of `b` would
    // leave the output on.
    chip.turn(Health::Ready);
    b.enable().await.unwrap();
    b.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn the_output_stays_off_when_its_set_point_could_not_be_written() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::FailingSetPoints);

    let failed = a.enable().await;

    assert!(matches!(failed, Err(Error::Driver(_))));
    assert_eq!(chip.writes(), []);
}

#[tokio::test(start_paused = true)]
async fn a_failed_disable_keeps_the_enable() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    a.enable().await.unwrap();
    chip.turn(Health::Failing);

    let failed = a.disable().await;

    assert!(matches!(failed, Err(Error::Driver(_))));
    chip.turn(Health::Ready);
    a.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_tells_the_others_that_the_request_is_back() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    chip.turn(Health::Failing);

    a.set_voltage(mv(1250)..=mv(1300)).await.unwrap_err();

    // The request and its rollback coalesce into one RequestsChanged
    // while `b` has not read between them.
    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn an_enable_given_up_during_turn_on_stays_on_record() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");

    let gave_up = timeout(Duration::from_millis(1), a.enable()).await;

    assert!(gave_up.is_err());
    assert!(chip.is_on());
    a.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn an_enable_given_up_during_the_write_can_still_be_turned_off() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A chip that takes a write at once and answers it late.
    struct SlowChip {
        on: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Driver for SlowChip {
        async fn set_voltage(&mut self, _voltage: Voltage) -> Result<(), DriverError> {
            Ok(())
        }

        async fn enable(&mut self) -> Result<(), DriverError> {
            self.on.store(true, Ordering::SeqCst);
            sleep(Duration::from_millis(10)).await;
            Ok(())
        }

        async fn disable(&mut self) -> Result<(), DriverError> {
            self.on.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    let on = Arc::new(AtomicBool::new(false));
    let constraints = Constraints {
        voltage: mv(1000)..=mv(1300),
        ramp_rate: RAMP_RATE,
        turn_on_time: TURN_ON_TIME,
    };
    let regulator = Regulator::new(Box::new(SlowChip { on: on.clone() }), constraints);
    let mut a = regulator.consumer("a");

    let gave_up = timeout(Duration::from_millis(1), a.enable()).await;

    assert!(gave_up.is_err());
    assert!(on.load(Ordering::SeqCst), "the write reached the chip");
    a.disable().await.unwrap();
    assert!(!on.load(Ordering::SeqCst));
}

// The forced turn-off

#[tokio::test(start_paused = true)]
async fn a_forced_disable_turns_the_output_off_for_all_consumers() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.enable().await.unwrap();
    b.enable().await.unwrap();
    assert!(chip.is_on());

    regulator.force_disable().await.unwrap();

    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn a_disable_after_a_forced_disable_is_harmless() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    a.enable().await.unwrap();
    regulator.force_disable().await.unwrap();
    let before = chip.writes();

    a.disable().await.unwrap();

    assert_eq!(before.last(), Some(&Write::Disable));
    assert_eq!(chip.writes(), before);
}

#[tokio::test(start_paused = true)]
async fn a_consumer_may_enable_again_after_a_forced_disable() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.enable().await.unwrap();
    b.enable().await.unwrap();
    regulator.force_disable().await.unwrap();

    a.enable().await.unwrap();
    assert!(chip.is_on());

    // The enable of `b` went with the forced disable, so `a` is the
    // last consumer.
    a.disable().await.unwrap();
    assert!(!chip.is_on());
}

#[tokio::test(start_paused = true)]
async fn a_failed_forced_disable_keeps_the_enables() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.enable().await.unwrap();
    b.enable().await.unwrap();
    chip.turn(Health::Failing);

    let failed = regulator.force_disable().await;

    assert!(
        matches!(failed, Err(Error::Driver(DriverError::Failed(_)))),
        "{failed:?}"
    );
    assert!(regulator.is_enabled());
    // With the enable of `b` still on record, the disable of `a`
    // leaves the output on.
    chip.turn(Health::Ready);
    a.disable().await.unwrap();
    assert!(chip.is_on());

    // A second try turns it off and clears the enables.
    regulator.force_disable().await.unwrap();
    assert!(!chip.is_on());
    assert!(!regulator.is_enabled());
}

#[tokio::test(start_paused = true)]
async fn a_forced_disable_writes_the_chip_whatever_the_record_says() {
    let (regulator, chip) = rail();

    regulator.force_disable().await.unwrap();

    assert_eq!(chip.writes(), [Write::Disable]);
}

// Events

#[tokio::test(start_paused = true)]
async fn a_change_reaches_the_other_consumer_and_not_its_cause() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(
        next_event(&mut b).await,
        Some(Event::VoltageChanged(mv(1100)))
    );
    assert_eq!(next_event(&mut b).await, None);
    assert_eq!(next_event(&mut a).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_change_that_keeps_the_set_point_sends_requests_changed_alone() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    while next_event(&mut b).await.is_some() {}

    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_repeated_request_sends_no_event() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    while next_event(&mut b).await.is_some() {}

    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();

    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_refused_request_and_a_change_of_enable_send_no_event() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    a.set_voltage(mv(1400)..=mv(1500)).await.unwrap_err();
    a.enable().await.unwrap();
    a.disable().await.unwrap();

    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_refused_request_succeeds_after_the_other_consumer_lifts_its_maximum() {
    let (regulator, _chip) = rail();
    let mut thread = regulator.consumer("thread");
    let mut client = regulator.consumer("client");
    client.set_voltage(mv(1000)..=mv(1100)).await.unwrap();
    thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap_err();

    client.clear_voltage().await.unwrap();

    assert_eq!(next_event(&mut thread).await, Some(Event::RequestsChanged));
    let given = thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    assert_eq!(given, mv(1200));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_consumer_tells_the_others() {
    let (regulator, _chip) = rail();
    let mut going = regulator.consumer("going");
    let mut staying = regulator.consumer("staying");
    going.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    while next_event(&mut staying).await.is_some() {}

    drop(going);

    assert_eq!(next_event(&mut staying).await, Some(Event::RequestsChanged));
    assert_eq!(
        next_event(&mut staying).await,
        Some(Event::VoltageChanged(mv(1000)))
    );
}

#[tokio::test(start_paused = true)]
async fn a_consumer_that_falls_behind_coalesces_events_to_the_latest_state() {
    let (regulator, _chip) = rail();
    let mut busy = regulator.consumer("busy");
    let mut behind = regulator.consumer("behind");

    // More changes than a bounded queue would keep for one consumer.
    for step in 1..=300 {
        busy.set_voltage(mv(1000 + step)..=mv(1300)).await.unwrap();
    }

    assert_eq!(next_event(&mut behind).await, Some(Event::RequestsChanged));
    assert_eq!(
        next_event(&mut behind).await,
        Some(Event::VoltageChanged(mv(1300)))
    );
    assert_eq!(next_event(&mut behind).await, None);
    assert_eq!(behind.voltage(), mv(1300));
}

#[tokio::test(start_paused = true)]
async fn a_consumer_does_not_fall_behind_on_its_own_changes() {
    let (regulator, _chip) = rail();
    let mut busy = regulator.consumer("busy");
    let _other = regulator.consumer("other");

    for step in 1..=300 {
        busy.set_voltage(mv(1000 + step)..=mv(1300)).await.unwrap();
    }

    assert_eq!(next_event(&mut busy).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_consumer_that_reads_again_after_falling_behind_hears_each_new_event() {
    let (regulator, _chip) = rail();
    let mut busy = regulator.consumer("busy");
    let mut behind = regulator.consumer("behind");
    for step in 1..=300 {
        busy.set_voltage(mv(1000 + step)..=mv(1300)).await.unwrap();
    }
    assert_eq!(next_event(&mut behind).await, Some(Event::RequestsChanged));

    busy.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(next_event(&mut behind).await, Some(Event::RequestsChanged));
    assert_eq!(
        next_event(&mut behind).await,
        Some(Event::VoltageChanged(mv(1100)))
    );
    assert_eq!(next_event(&mut behind).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_wait_for_an_event_loses_none() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    // The timeout drops a wait that has found no event yet.
    assert_eq!(next_event(&mut b).await, None);
    a.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
}

#[tokio::test(start_paused = true)]
async fn a_request_given_up_during_the_ramp_still_tells_the_others() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.enable().await.unwrap();

    let gave_up = timeout(Duration::from_millis(1), a.set_voltage(mv(1300)..=mv(1300))).await;

    assert!(gave_up.is_err());
    assert_eq!(chip.set_point(), Some(mv(1300)));
    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(
        next_event(&mut b).await,
        Some(Event::VoltageChanged(mv(1300)))
    );
    assert_eq!(b.voltage(), mv(1300));
}

// The range left to a consumer

#[tokio::test(start_paused = true)]
async fn the_range_left_to_a_consumer_leaves_out_its_own_request() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    b.set_voltage(mv(1150)..=mv(1250)).await.unwrap();

    // A validator is a plain closure, which cannot await.
    let left_to = |consumer: ConsumerId| regulator.available_to(consumer);

    assert_eq!(left_to(a.id()), mv(1150)..=mv(1250));
    assert_eq!(left_to(b.id()), mv(1100)..=mv(1200));
}

#[tokio::test(start_paused = true)]
async fn the_range_left_to_a_consumer_is_readable_during_a_move() {
    let (regulator, _chip) = rail();
    let mut ramping = regulator.consumer("ramping");
    let asker = regulator.consumer("asker");
    ramping.enable().await.unwrap();

    let moving = tokio::spawn(async move {
        ramping.set_voltage(mv(1300)..=mv(1300)).await.unwrap();
        ramping
    });
    sleep(Duration::from_millis(1)).await;

    assert!(!moving.is_finished());
    assert_eq!(regulator.available_to(asker.id()), mv(1300)..=mv(1300));
    moving.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refusal_shows_as_text_what_was_asked_and_what_is_left() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");

    let refused = a.set_voltage(mv(1400)..=mv(1500)).await.unwrap_err();

    let text = refused.to_string();
    for voltage in [mv(1400), mv(1500), mv(1000), mv(1300)] {
        assert!(text.contains(&voltage.to_string()), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn sync_resets_enables_so_consumers_write_enable_again_after_ready() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    a.enable().await.unwrap();
    assert!(a.is_enabled());
    let before_sync = chip.writes().len();

    // Simulate power loss and chip re-init (which leaves the chip off
    // while the regulator previously recorded it on).
    regulator.sync().await.unwrap();

    assert!(!regulator.is_enabled());
    assert!(!a.is_enabled());
    assert_eq!(next_event(&mut a).await, Some(Event::Ready));

    // Re-enabling after Ready must write Enable to the driver.
    a.enable().await.unwrap();
    assert!(a.is_enabled());
    assert_eq!(
        chip.writes()[before_sync..],
        [Write::SetPoint(mv(1200)), Write::Enable]
    );
}

#[tokio::test(start_paused = true)]
async fn sync_does_not_sleep_when_output_is_known_off() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    chip.turn(Health::NotReady);
    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap();

    chip.turn(Health::Ready);
    let start = Instant::now();
    regulator.sync().await.unwrap();

    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn event_ready_is_never_dropped_and_pops_first_under_burst() {
    let (regulator, _chip) = rail();
    let mut busy = regulator.consumer("busy");
    let mut listener = regulator.consumer("listener");

    for step in 1..=100 {
        busy.set_voltage(mv(1000 + step)..=mv(1300)).await.unwrap();
    }
    regulator.sync().await.unwrap();
    for step in 101..=200 {
        busy.set_voltage(mv(1000 + step)..=mv(1300)).await.unwrap();
    }

    assert_eq!(next_event(&mut listener).await, Some(Event::Ready));
    assert_eq!(
        next_event(&mut listener).await,
        Some(Event::RequestsChanged)
    );
    assert_eq!(
        next_event(&mut listener).await,
        Some(Event::VoltageChanged(mv(1200)))
    );
    assert_eq!(next_event(&mut listener).await, None);
}

#[tokio::test(start_paused = true)]
async fn cancelling_enable_during_set_point_write_does_not_strand_enabled() {
    struct SlowSetVoltage {
        on: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Driver for SlowSetVoltage {
        async fn set_voltage(&mut self, _voltage: Voltage) -> Result<(), DriverError> {
            sleep(Duration::from_millis(10)).await;
            Ok(())
        }

        async fn enable(&mut self) -> Result<(), DriverError> {
            self.on.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn disable(&mut self) -> Result<(), DriverError> {
            self.on.store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let on = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let constraints = Constraints {
        voltage: mv(1000)..=mv(1300),
        ramp_rate: RAMP_RATE,
        turn_on_time: TURN_ON_TIME,
    };
    let regulator = Regulator::new(Box::new(SlowSetVoltage { on: on.clone() }), constraints);
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    // Cancel enable() while follow_requests() is suspended inside
    // set_voltage().
    let gave_up = timeout(Duration::from_millis(1), a.enable()).await;
    assert!(gave_up.is_err());
    assert!(!on.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!regulator.is_enabled());
    assert!(!a.is_enabled());

    // Another consumer can turn the rail on and off cleanly without `a`
    // keeping it stranded on.
    b.enable().await.unwrap();
    assert!(on.load(std::sync::atomic::Ordering::SeqCst));
    b.disable().await.unwrap();
    assert!(!on.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn dropping_an_idle_consumer_writes_nothing() {
    let (regulator, chip) = rail();
    let idle = regulator.consumer("idle");

    drop(idle);
    let_the_drop_finish().await;

    assert_eq!(chip.writes(), []);
}

#[test]
fn a_consumer_enabled_and_dropped_outside_a_runtime_turns_off_on_next_call() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();

    // Case 1: reconciled by a subsequent request().
    let (regulator, chip) = rail();
    let mut going = regulator.consumer("going");
    let mut staying = regulator.consumer("staying");
    runtime.block_on(going.enable()).unwrap();
    assert!(chip.is_on());

    drop(going);
    assert!(chip.is_on());

    runtime
        .block_on(staying.set_voltage(mv(1100)..=mv(1200)))
        .unwrap();
    assert!(!chip.is_on());

    // Case 2: reconciled by a subsequent sync().
    let (regulator2, chip2) = rail();
    let mut going2 = regulator2.consumer("going2");
    runtime.block_on(going2.enable()).unwrap();
    assert!(chip2.is_on());

    drop(going2);
    assert!(chip2.is_on());

    runtime.block_on(regulator2.sync()).unwrap();
    assert!(!chip2.is_on());
}

#[tokio::test(start_paused = true)]
async fn voltage_changed_fires_only_when_hardware_write_succeeds() {
    let (regulator, chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");
    chip.turn(Health::NotReady);

    // While NotReady, the request is recorded and RequestsChanged is
    // sent. VoltageChanged does not fire because the chip is not
    // written.
    a.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
    assert_eq!(a.voltage(), mv(1200));
    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(next_event(&mut b).await, None);

    // Once Ready, sync() writes the chip and emits Ready and
    // VoltageChanged.
    chip.turn(Health::Ready);
    regulator.sync().await.unwrap();
    assert_eq!(next_event(&mut b).await, Some(Event::Ready));
    assert_eq!(
        next_event(&mut b).await,
        Some(Event::VoltageChanged(mv(1200)))
    );
    assert_eq!(next_event(&mut b).await, None);
}

#[tokio::test(start_paused = true)]
async fn consumer_exposes_available_range_and_enabled_state() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let b = regulator.consumer("b");

    assert!(!a.is_enabled());
    assert_eq!(a.available(), mv(1000)..=mv(1300));

    a.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
    assert_eq!(b.available(), mv(1100)..=mv(1200));
    assert_eq!(a.available(), mv(1000)..=mv(1300));

    a.enable().await.unwrap();
    assert!(a.is_enabled());
    assert!(b.is_enabled());

    a.disable().await.unwrap();
    assert!(!a.is_enabled());
    assert!(!b.is_enabled());
}

#[tokio::test(start_paused = true)]
async fn out_of_bounds_clamping_changes_do_not_emit_spurious_requests_changed() {
    let (regulator, _chip) = rail();
    let mut a = regulator.consumer("a");
    let mut b = regulator.consumer("b");

    a.set_voltage(mv(500)..=mv(2000)).await.unwrap();
    assert_eq!(next_event(&mut b).await, Some(Event::RequestsChanged));
    assert_eq!(next_event(&mut b).await, None);

    // Both clamp to the same 1000--1300 mV range, so nothing changes.
    a.set_voltage(mv(600)..=mv(1900)).await.unwrap();
    assert_eq!(next_event(&mut b).await, None);
}
