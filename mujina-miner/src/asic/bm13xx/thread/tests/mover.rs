//! Tests for clock stepping, bring-up ramp, and operating-point moves.

use std::sync::atomic::Ordering;

use super::super::BM13xxThread;
use super::super::mover::step_toward;
use super::harness::*;
use crate::asic::bm13xx::{chip_config, reader};
use crate::asic::hash_thread::{HashThread, HashThreadEvent};
use crate::types::Frequency;

/// Returns the clocks `step_toward` visits after `from` on the
/// way to `wanted`.
fn steps_toward(from: Frequency, wanted: Frequency) -> Vec<Frequency> {
    let mut steps = Vec::new();
    let mut current = from;
    while current != wanted {
        current = step_toward(current, wanted, Frequency::from_mhz(6.25));
        steps.push(current);
    }
    steps
}

#[test]
fn steps_cover_the_range_on_the_ramp_grid() {
    let config = chip_config::bm1370();
    let steps = steps_toward(Frequency::from_mhz(56.25), Frequency::from_mhz(525.0));

    // 75 steps of 6.25 MHz above the starting frequency, each a
    // clock the PLL can make
    assert_eq!(steps.len(), 75);
    for (i, freq) in steps.iter().enumerate() {
        let expected = Frequency::from_hz(56_250_000 + (i as u64 + 1) * 6_250_000);
        assert_eq!(*freq, expected, "step {i}");
        assert!(config.calculate_pll(*freq).is_some(), "step {i}");
    }
}

#[test]
fn steps_descend_to_a_lower_clock() {
    let steps = steps_toward(Frequency::from_mhz(525.0), Frequency::from_mhz(500.0));

    let freqs: Vec<u64> = steps.iter().map(|f| f.hz()).collect();
    assert_eq!(freqs, [518_750_000, 512_500_000, 506_250_000, 500_000_000]);
}

#[test]
fn a_step_stays_put_on_the_wanted_clock() {
    let at = Frequency::from_mhz(400.0);
    assert_eq!(step_toward(at, at, Frequency::from_mhz(6.25)), at);
}

#[test]
fn a_step_ends_on_the_wanted_clock_when_it_would_overshoot() {
    let (low, high) = (Frequency::from_mhz(56.25), Frequency::from_mhz(60.0));
    let step = Frequency::from_mhz(6.25);

    assert_eq!(step_toward(low, high, step), high);
    assert_eq!(step_toward(high, low, step), low);
}

#[tokio::test(start_paused = true)]
async fn bring_up_ramps_from_the_reset_clock() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);

    thread.update_task(test_task()).await.unwrap();
    wait_active(&thread).await;
    let did = log.take();

    // The rail is up at the reset clock's voltage before the
    // chips leave reset
    let (powered, ramped) = split_at_reset_release(did);
    assert_eq!(
        powered,
        [Did::ResetAsserted, rail(0, reset), Did::RailEnabled]
    );

    // The first step writes the reset clock itself, and the actor
    // loop drives subsequent steps one ramp interval apart.
    let mut expected = vec![deadline(full)];
    expected.extend(rising(&clocks(reset, full), 0, STEP_MS));
    assert_eq!(ramped, expected);
}

#[tokio::test(start_paused = true)]
async fn bring_up_counts_more_core_register_reports_than_the_channel_takes() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let config = chip_config::bm1370();
    let ramp = clocks(*config.freq_range.start(), config.default_freq);
    let per_clock = 5;
    let sent = ramp.len() * per_clock;
    assert!(sent > reader::CHANNEL_CAPACITY, "{sent}");
    flags.reports_per_clock.store(per_clock, Ordering::SeqCst);

    thread.update_task(test_task()).await.unwrap();
    wait_active(&thread).await;
    flags.log.at(flags.log.now_ms() + 2_000).await;

    assert!(thread.status().is_active);
    let reports = sys.child("chips").child("0").child("core_register_reports");
    assert_eq!(reports.render_json(), Some(serde_json::json!(sent)));
}

#[tokio::test(start_paused = true)]
async fn bring_up_at_the_reset_clock_takes_one_rising_step() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let reset = *chip_config::bm1370().freq_range.start();
    assert_eq!(clock_at(0.001), reset);

    thread.set_power_fraction(0.001).await.unwrap();
    thread.update_task(test_task()).await.unwrap();
    wait_active(&thread).await;

    let (_, ramped) = split_at_reset_release(log.take());
    assert_eq!(ramped, [deadline(reset), clock(LEAD_MS, reset)]);
}

#[tokio::test(start_paused = true)]
async fn a_rising_move_sets_the_rail_ahead_of_each_clock() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (half, full) = (clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, &log, 0.5).await;

    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The deadline for the faster clock goes in first, and the
    // first step moves straight to the next clock without rewriting
    // the current one.
    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(&clocks(half, full), t, STEP_MS));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_falling_move_lowers_the_rail_after_each_clock() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (half, full) = (clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, &log, 1.0).await;

    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(0.5).await.unwrap();
    log.at(t + SETTLED_MS).await;

    // The deadline for the slower clock waits for arrival
    let mut expected = falling_steps(&clocks(full, half), t, STEP_MS);
    expected.push(deadline(half));
    assert_eq!(log.take(), expected);
}

/// Steps a move takes before the tests below change its target.
const STEPS_BEFORE_CHANGE: usize = 5;

/// Starts a move at [`SETTLED_MS`] by setting `first`, then
/// sets `second` between two steps, and returns the time of the
/// step after the change, once the chain has come to rest.
async fn change_target_mid_move(
    thread: &mut BM13xxThread,
    log: &ChainLog,
    first: f32,
    second: f32,
) -> u64 {
    let next_step = SETTLED_MS + STEPS_BEFORE_CHANGE as u64 * STEP_MS;
    log.at(SETTLED_MS).await;
    thread.set_power_fraction(first).await.unwrap();
    log.at(next_step - STEP_MS / 4).await;
    thread.set_power_fraction(second).await.unwrap();
    log.at(next_step + SETTLED_MS).await;
    next_step
}

#[tokio::test(start_paused = true)]
async fn a_rising_move_turns_to_a_new_target_above_the_clock_reached() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, middle, full) = (clock_at(0.2), clock_at(0.6), clock_at(1.0));
    bring_up(&mut thread, &log, 0.2).await;

    let turn = change_target_mid_move(&mut thread, &log, 1.0, 0.6).await;

    let before = &clocks(low, full)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    assert!(reached < middle);
    // Retargeting updates `wanted` in place. The deadline for `full`
    // is already shorter than `middle`, so the ramp steps straight to
    // `middle` and relaxes the deadline on arrival.
    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(before, SETTLED_MS, STEP_MS));
    expected.extend(rising_steps(&clocks(reached, middle), turn, STEP_MS));
    expected.push(deadline(middle));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_rising_move_turns_to_a_new_target_below_the_clock_reached() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, half, full) = (clock_at(0.2), clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, &log, 0.5).await;

    let turn = change_target_mid_move(&mut thread, &log, 1.0, 0.2).await;

    let before = &clocks(half, full)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    assert!(low < reached);
    // The deadline for the abandoned target is the shorter one,
    // so it stays until the chain arrives
    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(before, SETTLED_MS, STEP_MS));
    expected.extend(falling_steps(&clocks(reached, low), turn, STEP_MS));
    expected.push(deadline(low));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_move_rests_at_a_new_target_equal_to_the_clock_reached() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, full) = (clock_at(0.2), clock_at(1.0));
    bring_up(&mut thread, &log, 0.2).await;
    let before = &clocks(low, full)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    let here = chip_config::bm1370().power_fraction_at(reached, None);
    assert_eq!(clock_at(here), reached);

    let _turn = change_target_mid_move(&mut thread, &log, 1.0, here).await;

    // Retargeting to the clock already reached writes no redundant
    // PLL write, only relaxing the sweep deadline and resting.
    let mut expected = vec![deadline(full)];
    expected.extend(rising_steps(before, SETTLED_MS, STEP_MS));
    expected.push(deadline(reached));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_falling_move_turns_to_a_new_target_above_the_clock_reached() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, full) = (clock_at(0.2), clock_at(1.0));
    bring_up(&mut thread, &log, 1.0).await;

    let turn = change_target_mid_move(&mut thread, &log, 0.2, 1.0).await;

    let before = &clocks(full, low)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    assert!(reached < full);
    // The deadline for `full` is still programmed, so reversing back
    // to `full` needs no deadline rewrite.
    let mut expected = falling_steps(before, SETTLED_MS, STEP_MS);
    expected.extend(rising_steps(&clocks(reached, full), turn, STEP_MS));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_falling_move_turns_to_a_new_target_below_the_clock_reached() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, half, full) = (clock_at(0.2), clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, &log, 1.0).await;

    let turn = change_target_mid_move(&mut thread, &log, 0.5, 0.2).await;

    let before = &clocks(full, half)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    assert!(low < reached);
    let mut expected = falling_steps(before, SETTLED_MS, STEP_MS);
    expected.extend(falling_steps(&clocks(reached, low), turn, STEP_MS));
    expected.push(deadline(low));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn frequent_retargeting_makes_steady_progress_without_livelock() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, high) = (clock_at(0.2), clock_at(0.9));
    bring_up(&mut thread, &log, 0.2).await;

    // Retarget every 50 ms (faster than the 100 ms ramp tick) between
    // two higher targets. Without in-place retargeting, each update
    // would reset to a redundant PLL write and livelock at `low`.
    let start = SETTLED_MS;
    log.at(start).await;
    for i in 0..20 {
        let fraction = if i % 2 == 0 { 0.8 } else { 0.9 };
        thread.set_power_fraction(fraction).await.unwrap();
        log.at(start + (i + 1) * (STEP_MS / 2)).await;
    }

    let did = log.take();
    let written_clocks: Vec<Frequency> = did
        .iter()
        .filter_map(|d| match *d {
            Did::Clock(_, pll) => Some(clock_of(pll)),
            _ => None,
        })
        .collect();
    // 20 * 50 ms = 1000 ms = 10 ramp ticks. Each tick advances
    // strictly upward with no duplicate PLL writes.
    assert!(
        written_clocks.len() >= 10,
        "expected steady progress, got {written_clocks:?}"
    );
    assert!(written_clocks[0] > low);
    for pair in written_clocks.windows(2) {
        assert!(pair[1] > pair[0], "stalled or repeated clock: {pair:?}");
    }

    // Settling at 0.9 completes cleanly.
    log.at(start + SETTLED_MS).await;
    let tail = log.take();
    assert_eq!(last_clock(&tail), high);
}

#[tokio::test(start_paused = true)]
async fn retargeting_higher_mid_move_shortens_deadline_before_stepping_up() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let (low, middle, full) = (clock_at(0.2), clock_at(0.6), clock_at(1.0));
    bring_up(&mut thread, &log, 0.2).await;

    let turn = change_target_mid_move(&mut thread, &log, 0.6, 1.0).await;

    let before = &clocks(low, middle)[..=STEPS_BEFORE_CHANGE];
    let reached = *before.last().unwrap();
    let mut expected = vec![deadline(middle)];
    expected.extend(rising_steps(before, SETTLED_MS, STEP_MS));
    expected.push(deadline(full));
    expected.extend(rising_steps(&clocks(reached, full), turn, STEP_MS));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_zero_power_fraction_turns_the_chain_off_and_back_brings_it_up() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);
    bring_up(&mut thread, &log, 1.0).await;

    let off = SETTLED_MS;
    log.at(off).await;
    thread.set_power_fraction(0.0).await.unwrap();
    log.at(off + STEP_MS).await;
    assert_eq!(log.take(), turn_off(off));

    let on = off + SETTLED_MS;
    log.at(on).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(on + SETTLED_MS).await;

    let (powered, ramped) = split_at_reset_release(log.take());
    assert_eq!(powered, [rail(on, reset), Did::RailEnabled]);
    let mut expected = vec![deadline(full)];
    expected.extend(rising(&clocks(reset, full), 0, STEP_MS));
    assert_eq!(ramped, expected);
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_power_fraction_writes_nothing() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    bring_up(&mut thread, &log, 0.5).await;

    log.at(SETTLED_MS).await;
    thread.set_power_fraction(0.5).await.unwrap();
    log.at(2 * SETTLED_MS).await;

    assert_eq!(log.take(), []);
}

#[tokio::test(start_paused = true)]
async fn a_move_declares_the_rate_of_its_target_once_when_it_is_set() {
    let (mut thread, _shutdown_tx, log) = spawn_thread_on_mock_chain();
    let mut events = thread.take_event_receiver().unwrap();
    bring_up(&mut thread, &log, 0.5).await;
    let half_rate = last_declared(&mut events);

    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();

    let Some(HashThreadEvent::ExpectedHashRate(asked)) = events.recv().await else {
        panic!("the thread declares its hashrate");
    };
    assert_eq!(log.now_ms(), t);
    assert!(Some(asked) > half_rate);

    // The steps and the arrival change nothing the thread declared
    log.at(t + SETTLED_MS).await;
    assert_eq!(last_clock(&log.take()), clock_at(1.0));
    assert_eq!(last_declared(&mut events), None);
}
