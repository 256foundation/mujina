//! Tests for shared regulator bounds, caps, floors, and write failures.

use std::sync::atomic::Ordering;

use tokio::time::{self, Duration};

use super::super::BM13xxThread;
use super::harness::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::hash_thread::{HashThread, HashThreadEvent};
use crate::regulator::{self, Consumer};
use crate::types::{HashRate, Voltage};

/// Brings the mock chain up at `fraction` of full power, then adds a
/// consumer that keeps the rail at or above `floor`.
///
/// Returns the added consumer and the log entries recorded while the
/// chain settles.
async fn settle_under_a_floor(
    thread: &mut BM13xxThread,
    flags: &PeripheralFlags,
    fraction: f32,
    floor: Voltage,
) -> (Consumer, Vec<Did>) {
    bring_up(thread, &flags.log, fraction).await;
    flags.log.at(SETTLED_MS).await;
    let mut other = flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    flags.log.at(2 * SETTLED_MS).await;
    (other, flags.log.take())
}

#[tokio::test(start_paused = true)]
async fn another_consumer_keeps_the_rail_above_what_the_chain_needs() {
    let (mut thread, _shutdown_tx, log, regulator) = spawn_thread_on_mock_chain_and_regulator();
    let (half, full) = (clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, &log, 0.5).await;

    // The other consumer asks for what the chain needs half way
    // up the ramp
    let between = clocks(half, full);
    let floor = rail_need(between[between.len() / 2]);
    assert!(rail_need(half) < floor && floor < rail_need(full));
    let mut other = regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    assert_eq!(log.take(), [Did::Rail(log.now_ms(), floor)]);

    // On the higher rail the chain draws its power at a slower
    // clock, and goes there first
    let t = SETTLED_MS;
    log.at(t).await;
    let slowed = last_clock(&log.take());
    assert!(slowed < half);
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The chain's steps keep their times, and the rail moves
    // only once the chain needs more than the other consumer
    let ramp = clocks(slowed, full);
    let mut expected = vec![deadline(full)];
    for (i, &freq) in ramp[1..].iter().enumerate() {
        let at = t + i as u64 * STEP_MS;
        if rail_need(freq) > floor {
            expected.push(rail(at, freq));
        }
        expected.push(clock(at + LEAD_MS, freq));
    }
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_forced_turn_off_leaves_the_exiting_thread_nothing_to_turn_off() {
    let (mut thread, shutdown_tx, log, regulator) = spawn_thread_on_mock_chain_and_regulator();
    bring_up(&mut thread, &log, 1.0).await;

    // A board's emergency stop
    regulator.force_disable().await.unwrap();
    assert_eq!(log.take(), [Did::RailDisabled]);

    shutdown_tx.send(()).unwrap();
    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");

    // The regulator knows the rail is off, so the thread's own
    // turn-off writes nothing. The set point may still move as
    // the thread's request goes away.
    let did: Vec<Did> = log
        .take()
        .into_iter()
        .filter(|did| !matches!(did, Did::Rail(..)))
        .collect();
    assert_eq!(did, [Did::ResetAsserted]);
}

#[tokio::test(start_paused = true)]
async fn a_rising_move_stops_at_the_last_clock_a_capped_rail_feeds() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let (low, full, top) = (clock_at(0.2), clock_at(1.0), part_way());
    bring_up(&mut thread, log, 0.2).await;
    let _cap = cap_rail_at(&flags.regulator, top).await;

    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The move wrote the deadline for the clock wanted, which
    // is too short for the clock reached, so the deadline for
    // that clock comes last
    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(&clocks(low, top), t, STEP_MS));
    expected.push(deadline(top));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_thread_stopped_short_reports_the_clock_it_reached() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    let published = |name: &str| sys.child(name).render_json();

    // What the thread reports when it is asked for a clock and
    // runs at it
    let reached = part_way();
    let here = chip_config::bm1370().power_fraction_at(reached, None);
    assert_eq!(clock_at(here), reached);
    bring_up(&mut thread, &flags.log, here).await;
    let rate = last_declared(&mut events);
    let hashes = published("hashes_per_s");
    let fraction = published("power_fraction");

    // Asked for full power under a cap at that clock, it stays
    let _cap = cap_rail_at(&flags.regulator, reached).await;
    flags.log.at(SETTLED_MS).await;
    thread.set_power_fraction(1.0).await.unwrap();
    let asked = next_declared(&mut events).await;
    flags.log.at(2 * SETTLED_MS).await;

    // The move declared the rate of the clock wanted, and the
    // stop declares the rate of the clock reached
    assert!(Some(asked) > rate);
    assert_eq!(last_declared(&mut events), rate);
    assert_eq!(published("hashes_per_s"), hashes);
    assert_eq!(published("power_fraction"), fraction);
}

#[tokio::test(start_paused = true)]
async fn a_thread_stopped_short_does_not_try_again_by_itself() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let _cap = stop_short_at(&mut thread, &flags, part_way()).await;
    last_declared(&mut events);

    flags.log.at(20 * SETTLED_MS).await;

    assert_eq!(flags.log.take(), []);
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn asking_again_under_a_standing_cap_writes_nothing() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let top = part_way();
    let _cap = stop_short_at(&mut thread, &flags, top).await;
    assert!(clock_at(0.9) > top);

    // Each of these asks for a clock above the one reached
    let t = 2 * SETTLED_MS;
    thread.set_power_fraction(0.9).await.unwrap();
    log.at(t + SETTLED_MS).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + 2 * SETTLED_MS).await;
    flags.power_ceiling.send(0.9).unwrap();
    log.at(t + 3 * SETTLED_MS).await;
    flags.power_ceiling.send(1.0).unwrap();
    log.at(t + 4 * SETTLED_MS).await;

    assert_eq!(log.take(), []);
}

#[tokio::test(start_paused = true)]
async fn a_thread_stopped_short_goes_on_when_the_cap_rises_and_when_it_lifts() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    let log = &flags.log;
    let (top, full) = (part_way(), clock_at(1.0));
    let mut cap = stop_short_at(&mut thread, &flags, top).await;
    let rest = clocks(top, full);
    let higher = rest[rest.len() / 2];

    // A higher cap lets the chain go on as far as the cap
    let raised = 2 * SETTLED_MS;
    cap.set_voltage(Voltage::default()..=rail_need(higher))
        .await
        .unwrap();
    log.at(raised + SETTLED_MS).await;

    let mut expected = going_on(&clocks(top, higher), raised, full);
    expected.push(deadline(higher));
    assert_eq!(log.take(), expected);
    assert!(last_declared(&mut events) < Some(full_rate));

    // With the cap gone it reaches the clock wanted, and
    // declares that clock's rate as soon as the regulator gives
    // the voltage for the next step
    let lifted = raised + SETTLED_MS;
    cap.clear_voltage().await.unwrap();
    assert_eq!(next_declared(&mut events).await, full_rate);
    assert_eq!(log.now_ms(), lifted + LEAD_MS);
    log.at(lifted + SETTLED_MS).await;

    // The arrival changes nothing the thread declared
    assert_eq!(log.take(), going_on(&clocks(higher, full), lifted, full));
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn a_cap_under_the_reset_clock_keeps_the_chain_off_until_it_lifts() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    let reset = *chip_config::bm1370().freq_range.start();
    let under = Voltage::from_uv(rail_need(reset).uv() - 1_000);
    let mut cap = flags.regulator.consumer("cap");
    cap.set_voltage(Voltage::default()..=under).await.unwrap();

    // The thread takes the work and leaves the chain off
    let result = time::timeout(Duration::from_secs(5), thread.update_task(test_task()))
        .await
        .expect("a chain kept off takes the task at once");
    assert!(result.unwrap().is_none());
    assert!(!thread.status().is_active);
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));
    assert_eq!(
        sys.child("hashes_per_s").render_json(),
        Some(serde_json::json!(0))
    );

    // With the cap gone the chain comes up on the work it kept
    cap.clear_voltage().await.unwrap();
    flags.log.at(SETTLED_MS).await;

    assert!(thread.status().is_active);
    assert!(!flags.reset_asserted.load(Ordering::SeqCst));
    assert!(flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(last_declared(&mut events), Some(full_rate));
}

#[tokio::test(start_paused = true)]
async fn bring_up_under_a_cap_stops_at_the_last_clock_the_rail_feeds() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);
    let ramp = clocks(reset, full);
    let top = ramp[ramp.len() / 2];
    let _cap = cap_rail_at(&flags.regulator, top).await;

    // The readback that ends bring-up passes at the clock reached
    thread.update_task(test_task()).await.unwrap();
    wait_active(&thread).await;

    assert!(thread.status().is_active);
    let (_, ramped) = split_at_reset_release(flags.log.take());
    let mut expected = vec![deadline(full)];
    expected.extend(rising(&clocks(reset, top), 0, STEP_MS));
    expected.push(deadline(top));
    assert_eq!(ramped, expected);
    let declared = last_declared(&mut events).expect("the thread declares the rate reached");
    assert!(HashRate::default() < declared && declared < full_rate);
}

#[tokio::test(start_paused = true)]
async fn a_failed_rail_write_stops_the_ramp_short_and_a_later_event_asks_again() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    let log = &flags.log;
    let (half, full) = (clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, log, 0.5).await;
    let half_rate = last_declared(&mut events);
    assert!(half_rate < Some(full_rate));

    flags.rail_fails.store(true, Ordering::SeqCst);
    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The first step writes the shortened deadline for `full`, then
    // its rail write fails. The mover stops short at `half` and
    // restores the sweep deadline for `half`.
    assert_eq!(log.take(), [deadline(full), deadline(half)]);
    assert_eq!(last_declared(&mut events), half_rate);

    // A change of another consumer's request makes the thread
    // ask again, as it does after a refusal
    flags.rail_fails.store(false, Ordering::SeqCst);
    let asked = t + SETTLED_MS;
    let mut other = flags.regulator.consumer("other");
    other
        .set_voltage(Voltage::default()..=RAIL_TOP)
        .await
        .unwrap();
    log.at(asked + SETTLED_MS).await;

    // The regulator writes its set point again first, since the
    // failed write left it unsure of what the chip has
    let mut expected = vec![rail(asked, half)];
    expected.extend(going_on(&clocks(half, full), asked, full));
    assert_eq!(log.take(), expected);
    assert_eq!(last_declared(&mut events), Some(full_rate));
}

#[tokio::test(start_paused = true)]
async fn a_failed_clock_write_stops_the_ramp_short_and_a_later_event_asks_again() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    let log = &flags.log;
    let (half, full) = (clock_at(0.5), clock_at(1.0));
    let ramp = clocks(half, full);
    bring_up(&mut thread, log, 0.5).await;
    let half_rate = last_declared(&mut events);

    flags.clock_writes_fail.store(true, Ordering::SeqCst);
    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The first step writes the deadline and raises the rail for the
    // next clock, then its clock write fails. The mover stops short
    // at `half` and restores the sweep deadline for `half`.
    assert_eq!(
        log.take(),
        [deadline(full), rail(t, ramp[1]), deadline(half)]
    );
    assert_eq!(last_declared(&mut events), half_rate);

    flags.clock_writes_fail.store(false, Ordering::SeqCst);
    let asked = t + SETTLED_MS;
    let mut other = flags.regulator.consumer("other");
    other
        .set_voltage(Voltage::default()..=RAIL_TOP)
        .await
        .unwrap();
    log.at(asked + SETTLED_MS).await;

    // The rail is already at `ramp[1]` from before the failed clock
    // write, so asking again skips rewriting `rail(asked, ramp[1])`.
    let mut expected = vec![deadline(full), clock(asked + LEAD_MS, ramp[1])];
    expected.extend(rising_steps(&ramp[1..], asked + STEP_MS, STEP_MS));
    assert_eq!(log.take(), expected);
    assert_eq!(last_declared(&mut events), Some(full_rate));
}

#[tokio::test(start_paused = true)]
async fn a_voltage_change_too_small_to_change_the_clock_writes_nothing_to_the_chain() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let log = &flags.log;
    bring_up(&mut thread, log, 0.5).await;
    last_declared(&mut events);

    // A millivolt more leaves the chain's clock the nearest to
    // the power it was asked for
    let floor = Voltage::from_uv(rail_need(clock_at(0.5)).uv() + 1_000);
    let moved = log.now_ms();
    let mut other = flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    log.at(SETTLED_MS).await;

    assert_eq!(log.take(), [Did::Rail(moved, floor)]);
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn a_thread_asked_for_the_clock_it_stopped_at_is_where_it_is_wanted() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let log = &flags.log;
    let top = part_way();
    let here = chip_config::bm1370().power_fraction_at(top, None);
    assert_eq!(clock_at(here), top);
    let mut cap = stop_short_at(&mut thread, &flags, top).await;

    thread.set_power_fraction(here).await.unwrap();
    log.at(3 * SETTLED_MS).await;
    last_declared(&mut events);

    // With nothing left to go on to, the thread does not look
    // again when the cap lifts
    cap.clear_voltage().await.unwrap();
    log.at(4 * SETTLED_MS).await;

    assert_eq!(log.take(), []);
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn a_thread_stopped_short_falls_to_a_slower_clock_as_any_move_does() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let (low, top) = (clock_at(0.2), part_way());
    let _cap = stop_short_at(&mut thread, &flags, top).await;

    let t = 2 * SETTLED_MS;
    thread.set_power_fraction(0.2).await.unwrap();
    log.at(t + SETTLED_MS).await;

    let mut expected = falling_steps(&clocks(top, low), t, STEP_MS);
    expected.push(deadline(low));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_clients_maximum_stops_the_ramp_until_the_client_deletes_it() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let (low, full, top) = (clock_at(0.2), clock_at(1.0), part_way());
    bring_up(&mut board.thread, &log, 0.2).await;

    board.write("max", rail_need(top)).unwrap();
    let t = SETTLED_MS;
    log.at(t).await;
    board.thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(&clocks(low, top), t, STEP_MS));
    expected.push(deadline(top));
    assert_eq!(log.take(), expected);

    // The thread goes on by itself once the maximum is gone
    let deleted = t + SETTLED_MS;
    board.delete("max");
    log.at(deleted + SETTLED_MS).await;

    assert_eq!(log.take(), going_on(&clocks(top, full), deleted, full));
}

#[tokio::test(start_paused = true)]
async fn a_client_cannot_cap_the_rail_under_what_the_running_chain_needs() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    bring_up(&mut board.thread, &log, 0.5).await;

    let refused = board.write("max", rail_need(clock_at(0.2)));
    log.at(SETTLED_MS).await;

    let reasons = refused.expect_err("less than the chain needs at its clock");
    let needed = rail_need(clock_at(0.5)).to_string();
    assert!(reasons[0].to_string().contains(&needed), "{}", reasons[0]);
    assert_eq!(log.take(), []);
}

#[tokio::test(start_paused = true)]
async fn a_clients_minimum_raises_the_rail_and_the_chain_slows_to_draw_what_it_was_asked() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    bring_up(&mut board.thread, &log, 0.5).await;

    let floor = rail_need(clock_at(1.0));
    let wrote = log.now_ms();
    board.write("min", floor).unwrap();
    log.at(SETTLED_MS).await;

    let did = log.take();
    let settled = last_clock(&did);
    assert_eq!(did.first(), Some(&Did::Rail(wrote, floor)));
    assert!(settled < clock_at(0.5), "{settled}");
    assert_nearest_under(floor, 0.5, settled);
}

#[tokio::test(start_paused = true)]
async fn the_thread_lets_the_rail_go_no_higher_than_the_chip_models_limit() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    bring_up(&mut thread, &flags.log, 0.5).await;
    let limit = rail_limit();
    let over = Voltage::from_uv(limit.uv() + 1_000);
    let mut other = flags.regulator.consumer("other");

    let refused = other.set_voltage(over..=RAIL_TOP).await;
    let given = other.set_voltage(limit..=RAIL_TOP).await;

    assert!(
        matches!(refused, Err(regulator::Error::Refused { .. })),
        "{refused:?}"
    );
    assert_eq!(given.unwrap(), limit);
}

#[tokio::test(start_paused = true)]
async fn a_client_cannot_set_a_minimum_above_the_chip_models_limit() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    bring_up(&mut board.thread, &log, 0.5).await;
    let limit = rail_limit();
    let over = Voltage::from_uv(limit.uv() + 10_000);

    let refused = board.write("min", over);
    log.at(SETTLED_MS).await;

    let reasons = refused.expect_err("a minimum over the limit");
    assert!(
        reasons[0].to_string().contains(&limit.to_string()),
        "{}",
        reasons[0]
    );
    assert_eq!(log.take(), []);

    assert!(board.write("min", limit).is_ok());
}

#[tokio::test(start_paused = true)]
async fn under_another_consumers_floor_the_chain_runs_slower_for_the_power_asked() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    let own = clock_at(0.5);
    let floor = rail_need(clock_at(1.0));

    let (_other, did) = settle_under_a_floor(&mut thread, &flags, 0.5, floor).await;

    let settled = last_clock(&did);
    assert!(settled < own, "{settled}");
    assert_nearest_under(floor, 0.5, settled);

    // The rail stays at the floor, so the move writes the clock
    // alone, and the sweep deadline at the end
    let t = SETTLED_MS;
    let mut expected = vec![Did::Rail(t, floor)];
    for (i, &freq) in clocks(own, settled)[1..].iter().enumerate() {
        expected.push(clock(t + i as u64 * STEP_MS, freq));
    }
    expected.push(deadline(settled));
    assert_eq!(did, expected);

    // The thread still runs at the share it was asked for, at a
    // lower rate
    assert_eq!(
        sys.child("power_fraction").render_json(),
        Some(serde_json::json!(0.5))
    );
    let mut declared = Vec::new();
    while let Ok(HashThreadEvent::ExpectedHashRate(rate)) = events.try_recv() {
        declared.push(rate);
    }
    assert!(declared.last() < declared.first(), "{declared:?}");
}

#[tokio::test(start_paused = true)]
async fn under_a_floor_above_its_curve_the_chain_draws_full_power_below_the_default_clock() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let full = clock_at(1.0);
    let floor = Voltage::from_uv(rail_need(full).uv() + 200_000);
    assert!(floor < rail_limit());

    let (_other, did) = settle_under_a_floor(&mut thread, &flags, 1.0, floor).await;

    let settled = last_clock(&did);
    assert!(settled < full, "{settled}");
    assert_nearest_under(floor, 1.0, settled);
    assert_eq!(
        sys.child("power_fraction").render_json(),
        Some(crate::systree::AttributeValue::to_json(&power_at(
            settled, floor
        )))
    );
}

#[tokio::test(start_paused = true)]
async fn the_chain_returns_to_the_clock_of_its_curve_when_the_floor_goes() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let own = clock_at(0.5);
    let floor = rail_need(clock_at(1.0));
    let (mut other, did) = settle_under_a_floor(&mut thread, &flags, 0.5, floor).await;
    let settled = last_clock(&did);
    assert!(settled < own);

    let gone = 2 * SETTLED_MS;
    other.clear_voltage().await.unwrap();
    log.at(gone + SETTLED_MS).await;

    // The regulator lowers the rail to what the thread asked
    // for, and the thread goes up from there with no other input
    let mut expected = vec![rail(gone, settled), deadline(own)];
    expected.extend(rising_steps(&clocks(settled, own), gone, STEP_MS));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_floor_that_stays_moves_nothing() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let floor = rail_need(clock_at(1.0));
    let (mut other, _) = settle_under_a_floor(&mut thread, &flags, 0.5, floor).await;
    last_declared(&mut events);

    // A third consumer asks for the same floor, and the first
    // lets go of it, so the requests change and the rail stays
    let mut third = flags.regulator.consumer("third");
    third.set_voltage(floor..=RAIL_TOP).await.unwrap();
    other.clear_voltage().await.unwrap();
    flags.log.at(20 * SETTLED_MS).await;

    assert_eq!(flags.log.take(), []);
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn a_move_down_into_a_floor_settles_with_a_second_move() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let log = &flags.log;
    bring_up(&mut thread, log, 1.0).await;

    // The floor is under what the chain needs at full power, so
    // the rail does not move and the thread does not learn of it
    let floor = rail_need(clock_at(0.75));
    let mut other = flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    log.at(SETTLED_MS).await;
    assert_eq!(log.take(), []);
    last_declared(&mut events);

    thread.set_power_fraction(0.5).await.unwrap();
    log.at(2 * SETTLED_MS).await;

    // The first move ends at the clock of the chain's own curve,
    // which draws too much on the floor. The second ends where
    // the chain draws what was asked.
    let did = log.take();
    let (first, settled) = (clock_at(0.5), last_clock(&did));
    assert!(did.contains(&deadline(first)));
    assert!(settled < first, "{settled}");
    assert_nearest_under(floor, 0.5, settled);
    assert_eq!(did.last(), Some(&deadline(settled)));

    // The thread declares the lower rate when the regulator's
    // answer shows the floor, before the chain is there
    let mut declared = Vec::new();
    while let Ok(HashThreadEvent::ExpectedHashRate(rate)) = events.try_recv() {
        declared.push(rate);
    }
    let [planned, shown] = declared[..] else {
        panic!("two declarations, not {declared:?}");
    };
    assert!(shown < planned);
}

#[tokio::test(start_paused = true)]
async fn a_voltage_change_does_not_bring_up_a_chain_that_failed_to_come_up() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();

    // The chain keeps its work while it is off, and then fails
    // to come up
    thread.set_power_fraction(0.0).await.unwrap();
    thread.update_task(test_task()).await.unwrap();
    flags.rail_fails.store(true, Ordering::SeqCst);
    thread.set_power_fraction(1.0).await.unwrap();
    flags.log.at(SETTLED_MS).await;
    flags.rail_fails.store(false, Ordering::SeqCst);
    assert_eq!(
        sys.child("fault").render_json(),
        Some(serde_json::json!("start_failed"))
    );
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));

    let floor = Voltage::from_uv(rail_need(clock_at(1.0)).uv() + 200_000);
    let mut other = flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    flags.log.at(2 * SETTLED_MS).await;

    // The thread declares nothing new and leaves the chain off
    assert!(!flags.rail_on.load(Ordering::SeqCst));
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert_eq!(last_declared(&mut events), None);
}

#[tokio::test(start_paused = true)]
async fn a_failed_falling_rail_write_restores_deadline_and_recovers() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let full = clock_at(1.0);
    let step_down = clocks(full, clock_at(0.5))[1];
    let target_fraction = chip_config::bm1370().power_fraction_at(step_down, None);
    assert_eq!(clock_at(target_fraction), step_down);
    bring_up(&mut thread, log, 1.0).await;

    // Fail the rail write on the falling step after the clock write
    // succeeds. The mover stops short at `step_down` and restores the
    // sweep deadline for `step_down` right away.
    flags.rail_fails.store(true, Ordering::SeqCst);
    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(target_fraction).await.unwrap();
    log.at(t + SETTLED_MS).await;

    assert_eq!(log.take(), [clock(t, step_down), deadline(step_down)]);

    // Once the rail recovers, a regulator event makes the thread ask
    // again and finish lowering the voltage without rewriting the
    // clock or deadline.
    flags.rail_fails.store(false, Ordering::SeqCst);
    let asked = t + SETTLED_MS;
    let mut other = flags.regulator.consumer("other");
    other
        .set_voltage(Voltage::default()..=RAIL_TOP)
        .await
        .unwrap();
    log.at(asked + SETTLED_MS).await;

    assert_eq!(log.take(), [rail(asked, full), rail(asked, step_down)]);
}

#[test]
fn not_ready_in_ask_for_voltage_is_a_non_faulting_wait_outcome() {
    use super::super::mover::{Answer, classify_voltage_result};
    use crate::regulator::DriverError;

    let freq = clock_at(1.0);
    let need = rail_need(freq);

    let not_ready = classify_voltage_result(
        Err(regulator::Error::Driver(DriverError::NotReady)),
        need,
        freq,
    );
    assert_eq!(not_ready.unwrap(), Err(Answer::NotReady));

    let failed = classify_voltage_result(
        Err(regulator::Error::Driver(DriverError::Failed(
            anyhow::anyhow!("bus error"),
        ))),
        need,
        freq,
    );
    assert!(failed.is_err());
}

#[tokio::test(start_paused = true)]
async fn regulator_sync_while_running_restarts_the_chain_from_reset() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let target = clock_at(1.0);
    bring_up(&mut thread, log, 1.0).await;
    assert!(flags.rail_on.load(Ordering::SeqCst));
    assert!(!flags.reset_asserted.load(Ordering::SeqCst));

    // Simulate a 12 V power cycle. The regulator drops output on
    // re-initialization and notifies consumers via `sync()`
    // (`Event::Ready`).
    flags.rail_on.store(false, Ordering::SeqCst);
    flags.regulator.sync().await.unwrap();
    log.at(2 * SETTLED_MS).await;

    // The thread re-enabled the rail and ramped back up to `target`.
    let did = log.take();
    assert!(flags.rail_on.load(Ordering::SeqCst));
    assert!(!flags.reset_asserted.load(Ordering::SeqCst));
    assert_eq!(last_clock(&did), target);
}
