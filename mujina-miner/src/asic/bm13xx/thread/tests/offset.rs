//! Tests for client voltage-curve offset tuning.

use super::super::mover::Direction;
use super::harness::*;
use crate::asic::bm13xx::chip_config::{self, ChipConfig, OperatingPoint, VoltageCurve};
use crate::asic::hash_thread::HashThread;
use crate::systree::AttributeValue;
use crate::types::{Frequency, Voltage};

/// Returns the rail voltage the mock chain needs at `freq` with
/// its curve offset by `offset` for each chip.
fn rail_need_with(offset: Voltage, freq: Frequency) -> Voltage {
    let curve = chip_config::bm1370().core_voltage.unwrap();
    let per_chip = curve.shifted(offset).voltage_at(freq).volts();
    Voltage::from_volts(per_chip * MOCK_CHIPS as f32)
}

/// Returns the most one transition changes the mock chain's
/// rail by, in microvolts, with room for rounding.
fn curve_step_uv() -> u64 {
    let config = chip_config::bm1370();
    let reset = *config.freq_range.start();
    let next = Frequency::from_hz(reset.hz() + config.ramp_step.hz());
    rail_need(next).uv().abs_diff(rail_need(reset).uv()) + 10
}

/// Asserts that rail writes take the rail from `start` to `end`
/// one ramp interval apart from `at_ms` on, each no more than
/// one curve step from the last and each nearer the end.
fn assert_in_curve_steps(start: Voltage, end: Voltage, at_ms: u64, writes: &[(u64, Voltage)]) {
    let mut last = start;
    for (i, &(at, voltage)) in writes.iter().enumerate() {
        assert_eq!(at, at_ms + i as u64 * STEP_MS, "write {i}");
        let moved = voltage.uv().abs_diff(last.uv());
        assert!(moved <= curve_step_uv(), "write {i} moves {moved} uV");
        assert!(
            voltage.uv().abs_diff(end.uv()) < last.uv().abs_diff(end.uv()),
            "write {i} moves away"
        );
        last = voltage;
    }
    assert_eq!(last, end);
}

/// Brings the mock chain up at full power, changes the offset at
/// [`SETTLED_MS`], and returns the record of what followed.
async fn offset_at_rest(board: &mut UnderAClient, offset: Voltage) -> Vec<Did> {
    let log = board.flags.log.clone();
    bring_up(&mut board.thread, &log, 1.0).await;
    log.at(SETTLED_MS).await;
    board.set_offset(offset);
    log.at(2 * SETTLED_MS).await;
    log.take()
}

/// Returns the writes of a rising move through `clocks` on the
/// curve offset by `offset`, as [`rising`] does on the curve
/// alone.
fn rising_with(offset: Voltage, clocks: &[Frequency], at_ms: u64, apart_ms: u64) -> Vec<Did> {
    let mut writes = Vec::new();
    for (i, &freq) in clocks.iter().enumerate() {
        let at = at_ms + i as u64 * apart_ms;
        if i > 0 {
            writes.push(Did::Rail(at, rail_need_with(offset, freq)));
        }
        writes.push(clock(at + LEAD_MS, freq));
    }
    writes
}

/// Brings the mock chain up at full power, asks for `fraction`
/// of it at [`SETTLED_MS`], changes the offset between the
/// second and the third step of the fall, and returns the record
/// from the change on and the clock the chain came to rest at.
async fn offset_in_a_fall(
    board: &mut UnderAClient,
    fraction: f32,
    offset: Voltage,
) -> (Vec<Did>, Frequency) {
    let log = board.flags.log.clone();
    bring_up(&mut board.thread, &log, 1.0).await;
    log.at(SETTLED_MS).await;
    board.thread.set_power_fraction(fraction).await.unwrap();
    log.at(SETTLED_MS + 2 * STEP_MS - STEP_MS / 4).await;
    let before = log.take();
    board.set_offset(offset);
    log.at(2 * SETTLED_MS).await;

    let after = log.take();
    let settled = last_clock(&after);
    assert!(settled < last_clock(&before));
    (after, settled)
}

#[tokio::test(start_paused = true)]
async fn an_offset_change_at_rest_raises_the_rail_alone_in_curve_steps() {
    let mut board = UnderAClient::spawn();
    let full = clock_at(1.0);
    let offset = Voltage::from_mv(20);

    let did = offset_at_rest(&mut board, offset).await;

    let writes = rail_writes(&did);
    assert_eq!(writes.len(), did.len(), "only the rail moves: {did:?}");
    assert!(writes.len() > 1);
    assert_in_curve_steps(
        rail_need(full),
        rail_need_with(offset, full),
        SETTLED_MS,
        &writes,
    );
}

#[tokio::test(start_paused = true)]
async fn a_negative_offset_lowers_the_rail_alone_in_curve_steps() {
    let mut board = UnderAClient::spawn();
    let full = clock_at(1.0);
    let offset = Voltage::from_mv(-20);

    let did = offset_at_rest(&mut board, offset).await;

    let writes = rail_writes(&did);
    assert_eq!(writes.len(), did.len(), "only the rail moves: {did:?}");
    assert!(writes.len() > 1);
    assert!(rail_need_with(offset, full) < rail_need(full));
    assert_in_curve_steps(
        rail_need(full),
        rail_need_with(offset, full),
        SETTLED_MS,
        &writes,
    );
}

#[tokio::test(start_paused = true)]
async fn an_offset_from_the_configuration_is_in_force_from_bring_up() {
    let offset = Voltage::from_mv(10);
    let mut board = UnderAClient::spawn_with(PeripheralFlags::default(), Some(offset));
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);

    board.thread.update_task(test_task()).await.unwrap();
    wait_active(&board.thread).await;

    let (powered, ramped) = split_at_reset_release(board.flags.log.take());
    assert_eq!(
        powered,
        [
            Did::ResetAsserted,
            Did::Rail(0, rail_need_with(offset, reset)),
            Did::RailEnabled
        ]
    );
    // Full power is still the default clock
    let mut expected = vec![deadline(full)];
    expected.extend(rising_with(offset, &clocks(reset, full), 0, STEP_MS));
    assert_eq!(ramped, expected);
}

#[tokio::test(start_paused = true)]
async fn an_offset_written_before_the_thread_first_runs_is_in_force_from_bring_up() {
    let mut board = UnderAClient::spawn();
    let offset = Voltage::from_mv(10);
    let reset = *chip_config::bm1370().freq_range.start();

    // The thread's task has not run yet
    board.set_offset(offset);
    board.thread.update_task(test_task()).await.unwrap();
    wait_active(&board.thread).await;

    let (powered, _) = split_at_reset_release(board.flags.log.take());
    assert_eq!(
        powered,
        [
            Did::ResetAsserted,
            Did::Rail(0, rail_need_with(offset, reset)),
            Did::RailEnabled
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_power_model_works_from_the_curve_with_the_offset() {
    let offset = Voltage::from_mv(-30);
    let board = UnderAClient::spawn_with(PeripheralFlags::default(), Some(offset));
    let sys = board.tree.root().child("boards").child("mock");
    let mut actor = idle_actor_at(&board.flags, &sys.child("threads").child("1"));
    let chip = chip_config::bm1370();
    let shifted = ChipConfig {
        core_voltage: chip.core_voltage.map(|curve| curve.shifted(offset)),
        ..chip.clone()
    };

    actor.scheduled_fraction = 1.0;
    assert_eq!(actor.target_frequency(), Some(chip.default_freq));
    let mut moved = false;
    for percent in (5..=100).step_by(5) {
        actor.scheduled_fraction = percent as f32 / 100.0;
        let target = actor.target_frequency();
        assert_eq!(
            target,
            shifted.frequency_for_power_fraction(actor.scheduled_fraction, None),
            "{percent}%"
        );
        moved |= target != chip.frequency_for_power_fraction(actor.scheduled_fraction, None);
    }
    assert!(moved, "the offset changes the clock for some fraction");
}

#[tokio::test(start_paused = true)]
async fn an_offset_that_changes_in_a_ramp_keeps_the_rail_ahead_of_the_clock() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let (low, full) = (clock_at(0.2), clock_at(1.0));
    let offset = Voltage::from_mv(20);
    bring_up(&mut board.thread, &log, 0.2).await;

    let t = SETTLED_MS;
    log.at(t).await;
    board.thread.set_power_fraction(1.0).await.unwrap();
    let changed = t + 5 * STEP_MS - STEP_MS / 4;
    log.at(changed).await;
    board.set_offset(offset);
    log.at(t + SETTLED_MS).await;

    let did = log.take();
    let mut rail = rail_need(low);
    let (mut rail_steps, mut clock_steps) = (0, 0);
    for entry in &did {
        match *entry {
            Did::Rail(at, voltage) => {
                let moved = voltage.uv().abs_diff(rail.uv());
                assert!(moved <= curve_step_uv(), "{moved} uV at {at} ms");
                rail = voltage;
                rail_steps += usize::from(at > changed);
            }
            // A step that began before the change wrote its
            // clock for the curve alone
            Did::Clock(at, pll) => {
                let in_force = if at < changed + LEAD_MS {
                    Voltage::default()
                } else {
                    offset
                };
                let need = rail_need_with(in_force, clock_of(pll));
                assert!(rail >= need, "{rail} under {need} at {at} ms");
                clock_steps += usize::from(at > changed);
            }
            _ => {}
        }
    }
    // The rail took steps of its own to catch up with the offset
    assert!(rail_steps > clock_steps, "{rail_steps} and {clock_steps}");
    assert_eq!(last_clock(&did), full);
    assert_eq!(rail, rail_need_with(offset, full));
}

#[tokio::test(start_paused = true)]
async fn an_offset_under_the_boards_minimum_gets_the_boards_minimum() {
    let reset = *chip_config::bm1370().freq_range.start();
    let minimum = Voltage::from_uv(rail_need(reset).uv() - 50_000);
    let offset = Voltage::from_mv(-50);
    assert!(rail_need_with(offset, reset) < minimum);
    let flags = PeripheralFlags::with_limits(minimum..=RAIL_TOP);
    let mut board = UnderAClient::spawn_with(flags, Some(offset));

    board.thread.set_power_fraction(0.001).await.unwrap();
    board.thread.update_task(test_task()).await.unwrap();
    wait_active(&board.thread).await;

    let (powered, _) = split_at_reset_release(board.flags.log.take());
    assert_eq!(
        powered,
        [Did::ResetAsserted, Did::Rail(0, minimum), Did::RailEnabled]
    );
}

#[tokio::test(start_paused = true)]
async fn a_ramp_stops_at_the_last_clock_whose_offset_voltage_the_chip_allows() {
    let offset = Voltage::from_mv(200);
    let mut board = UnderAClient::spawn_with(PeripheralFlags::default(), Some(offset));
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);
    let fits = |freq: &Frequency| rail_need_with(offset, *freq) <= rail_limit();
    let top = *clocks(reset, full).iter().rfind(|freq| fits(freq)).unwrap();
    assert!(reset < top && top < full);

    board.thread.update_task(test_task()).await.unwrap();
    wait_active(&board.thread).await;

    assert!(board.thread.status().is_active);
    let (_, ramped) = split_at_reset_release(board.flags.log.take());
    let mut expected = vec![deadline(full)];
    expected.extend(rising_with(offset, &clocks(reset, top), 0, STEP_MS));
    expected.push(deadline(top));
    assert_eq!(ramped, expected);
}

#[tokio::test(start_paused = true)]
async fn an_offset_past_the_chips_limit_stops_the_rail_where_it_is() {
    let mut board = UnderAClient::spawn();
    let mut events = board.thread.take_event_receiver().unwrap();
    let log = board.flags.log.clone();
    let full = clock_at(1.0);
    let offset = Voltage::from_mv(200);
    assert!(rail_need_with(offset, full) > rail_limit());

    let did = offset_at_rest(&mut board, offset).await;

    // The rail goes up in steps as far as the limit lets it, and
    // nothing else is written
    let writes = rail_writes(&did);
    let reached = writes.last().expect("a rail write").1;
    assert_eq!(writes.len(), did.len(), "only the rail moves: {did:?}");
    assert_in_curve_steps(rail_need(full), reached, SETTLED_MS, &writes);
    assert!(reached <= rail_limit());
    assert!(rail_limit().uv().abs_diff(reached.uv()) < curve_step_uv());

    log.at(3 * SETTLED_MS).await;
    assert_eq!(log.take(), []);

    // Asked again while the limit stands, the thread writes
    // nothing and declares nothing new
    last_declared(&mut events);
    board.thread.set_power_fraction(1.0).await.unwrap();
    log.at(4 * SETTLED_MS).await;
    assert_eq!(log.take(), []);
    assert_eq!(last_declared(&mut events), None);

    // Asked again with an offset that fits, the thread ramps the
    // rail to it
    let back = 4 * SETTLED_MS;
    board.set_offset(Voltage::default());
    log.at(back + SETTLED_MS).await;

    let did = log.take();
    let writes = rail_writes(&did);
    assert_eq!(writes.len(), did.len(), "only the rail moves: {did:?}");
    assert_in_curve_steps(reached, rail_need(full), back, &writes);
}

#[tokio::test(start_paused = true)]
async fn an_offset_larger_than_the_span_of_the_boards_limits_is_refused() {
    let board = UnderAClient::spawn();
    let span = Voltage::from_uv(RAIL_TOP.uv() / MOCK_CHIPS as i64);
    let over = Voltage::from_uv(span.uv() + 1_000);
    let under = Voltage::from_uv(-over.uv());
    let write = |offset: Voltage| {
        let write = (UnderAClient::offset(), offset.to_json());
        board.configuration.store(&board.tree, vec![write])
    };

    let too_high = write(over).expect_err("an offset over the span");
    assert!(
        too_high[0].to_string().contains(&span.to_string()),
        "{}",
        too_high[0]
    );
    assert!(write(under).is_err());
    assert!(write(Voltage::from_mv(20)).is_ok());
    assert!(write(Voltage::from_mv(-20)).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_lowered_offset_in_a_fall_brings_the_rail_down_behind_the_clock() {
    let mut board = UnderAClient::spawn();
    let offset = Voltage::from_mv(-20);

    let (did, settled) = offset_in_a_fall(&mut board, 0.5, offset).await;

    // Each step lowers the rail by no more than a curve step, so
    // the rail is still on its way when the clock arrives, and
    // goes on alone after the sweep deadline of the arrival
    let writes = rail_writes(&did);
    for pair in writes.windows(2) {
        let moved = pair[0].1.uv() - pair[1].1.uv();
        assert!((0..=curve_step_uv() as i64).contains(&moved), "{moved} uV");
    }
    assert_eq!(writes.last().unwrap().1, rail_need_with(offset, settled));
    let arrival = did.iter().rposition(|did| matches!(did, Did::Clock(..)));
    let tail = &did[arrival.unwrap() + 1..];
    assert_eq!(tail[1], deadline(settled));
    assert!(tail.len() > 3, "{tail:?}");
    assert!(tail[2..].iter().all(|did| matches!(did, Did::Rail(..))));
}

#[tokio::test(start_paused = true)]
async fn a_raised_offset_in_a_short_fall_waits_for_the_clock_to_arrive() {
    let mut board = UnderAClient::spawn();
    let offset = Voltage::from_mv(40);

    // The fall is shorter than the offset, so the chain needs
    // more voltage where it arrives than it had where it began
    let (did, settled) = offset_in_a_fall(&mut board, 0.9, offset).await;
    assert!(rail_need_with(offset, settled) > rail_need(clock_at(1.0)));

    // The rail stays while the clock falls, and then goes up
    // alone to what the clock needs with the offset
    let arrival = did.iter().rposition(|did| matches!(did, Did::Clock(..)));
    let (fall, tail) = did.split_at(arrival.unwrap() + 1);
    assert_eq!(rail_writes(fall), []);
    assert_eq!(tail[0], deadline(settled));
    let writes = rail_writes(&tail[1..]);
    assert_eq!(writes.len(), tail.len() - 1, "{tail:?}");
    for pair in writes.windows(2) {
        let moved = pair[1].1.uv() - pair[0].1.uv();
        assert!((0..=curve_step_uv() as i64).contains(&moved), "{moved} uV");
    }
    assert_eq!(writes.last().unwrap().1, rail_need_with(offset, settled));
}

#[tokio::test(start_paused = true)]
async fn a_flat_curve_moves_its_voltage_in_one_request() {
    let flags = PeripheralFlags::default();
    let mut actor = idle_actor(&flags);
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);
    let flat_at = |voltage: Voltage| {
        let point = |frequency| OperatingPoint { frequency, voltage };
        Some(VoltageCurve {
            low: point(reset),
            high: point(full),
        })
    };
    actor.config.core_voltage = flat_at(Voltage::from_volts(1.0));
    let need = actor.wanted_voltage(full).unwrap();
    actor.ask_for_voltage(need, full).await.unwrap();

    // A flat curve has a zero step size, which would never converge.
    actor.config.core_voltage = flat_at(Voltage::from_volts(1.1));
    let reach = actor.step_core_voltage(full, Direction::Either).await;

    assert_eq!(reach.unwrap(), Some(std::cmp::Ordering::Equal));
    assert_eq!(actor.mover.rail_asked, actor.wanted_voltage(full));

    // Direction::Down must not raise voltage even on a flat curve
    let before = actor.mover.rail_asked;
    actor.config.core_voltage = flat_at(Voltage::from_volts(1.2));
    let down = actor.step_core_voltage(full, Direction::Down).await;
    assert_eq!(down.unwrap(), Some(std::cmp::Ordering::Less));
    assert_eq!(actor.mover.rail_asked, before);
}
