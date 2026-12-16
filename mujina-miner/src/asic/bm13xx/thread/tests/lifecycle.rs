//! Tests for thread lifecycle (shutdown, stop and run signals,
//! ceilings, and faults).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use futures::stream;
use tokio::sync::{mpsc, watch};
use tokio::time::{self, Duration};

use super::super::{BM13xxThread, signal_other_than};
use super::harness::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::bm13xx::peripherals::RunSignal;
use crate::asic::bm13xx::response::Response;
use crate::asic::hash_thread::{HashTask, HashThread, HashThreadEvent};
use crate::systree::{Cursor, Tree, Unconfigured};
use crate::types::{HashRate, Voltage};

/// Brings the mock chain up at full power and stops it at
/// [`SETTLED_MS`].
///
/// Clears prior log entries once the chain is off.
async fn bring_up_and_stop(thread: &mut BM13xxThread, flags: &PeripheralFlags) {
    bring_up(thread, &flags.log, 1.0).await;
    flags.log.at(SETTLED_MS).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    flags.log.at(SETTLED_MS + STEP_MS).await;
    flags.log.take();
}

/// Makes the writes that turn the mock chain off fail.
fn fail_the_turn_off(flags: &PeripheralFlags, fail: bool) {
    flags.reset_fails.store(fail, Ordering::SeqCst);
    flags.rail_off_fails.store(fail, Ordering::SeqCst);
}

/// Asserts that a turn-off whose writes fail leaves the chain on,
/// and that the thread tries the writes again each second until
/// they succeed, and then no more.
async fn assert_the_turn_off_is_tried_again(flags: &PeripheralFlags) {
    let log = &flags.log;
    log.at(log.now_ms() + 5_000).await;
    assert_eq!(log.take(), []);
    assert!(flags.rail_on.load(Ordering::SeqCst));

    fail_the_turn_off(flags, false);
    log.at(log.now_ms() + 1_000).await;
    assert!(ends_with_turn_off(&log.take()));
    assert!(!flags.rail_on.load(Ordering::SeqCst));

    log.at(log.now_ms() + 5_000).await;
    assert_eq!(log.take(), []);
}

/// Assigns a task while the mock chain is silent so bring-up fails
/// with power enabled.
///
/// Waits for the asynchronous failure to settle and returns the
/// scheduler's reply.
async fn fail_to_start(
    thread: &mut BM13xxThread,
    flags: &PeripheralFlags,
) -> Result<Option<HashTask>> {
    flags.chips_silent.store(true, Ordering::SeqCst);
    let answer = thread.update_task(test_task()).await;
    flags.log.at(flags.log.now_ms() + 2_000).await;
    answer
}

#[tokio::test(start_paused = true)]
async fn exits_when_response_stream_ends() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread(stream::iter(Vec::new()), NullSink);
    let mut events = thread.take_event_receiver().unwrap();

    // The actor disables the chain before it drops its event
    // sender, so a closed event channel implies the cleanup ran
    let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(closed.expect("actor should exit").is_none());

    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_thread_whose_response_stream_ends_reports_itself_gone() {
    let root = Tree::new(Arc::new(Unconfigured)).root();
    let sys = root.child("threads").child("0");
    let (responses_tx, mut responses_rx) = mpsc::unbounded_channel();
    let responses = stream::poll_fn(move |cx| responses_rx.poll_recv(cx).map(|r| r.map(Ok)));
    let (mut thread, _shutdown_tx, _flags) = spawn_thread_in(&sys, responses, NullSink);
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let Some(HashThreadEvent::ExpectedHashRate(declared)) = events.recv().await else {
        panic!("the thread declares its hashrate");
    };
    assert!(declared > HashRate::default());

    drop(responses_tx);
    let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(closed.expect("actor should exit").is_none());

    assert_eq!(
        sys.child("hashes_per_s").render_json(),
        Some(serde_json::json!(0))
    );
    assert_eq!(
        sys.child("status").render_json(),
        Some(serde_json::json!("absent"))
    );
}

#[tokio::test(start_paused = true)]
async fn exits_when_shutdown_sender_drops() {
    let (mut thread, shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        NullSink,
    );
    let mut events = thread.take_event_receiver().unwrap();

    // Drop the sender without a signal, as a dying board task
    // would
    drop(shutdown_tx);

    let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(closed.expect("actor should exit").is_none());

    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn exits_on_shutdown_signal() {
    let (_thread, shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        NullSink,
    );

    shutdown_tx.send(()).unwrap();

    // The actor drops its shutdown receiver only after disabling
    // the chain, so a closed sender implies the cleanup ran
    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");

    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test]
async fn publishes_a_node_per_chip() {
    let root = Tree::new(Arc::new(Unconfigured)).root();
    let (_thread, _shutdown_tx, _flags) = spawn_thread_in(
        &root.child("threads").child("0"),
        stream::pending::<Result<Response, std::io::Error>>(),
        NullSink,
    );

    assert_eq!(
        root.render_json(),
        Some(serde_json::json!({
            "threads": {"0": {
                "status": "present",
                "fault": null,
                "hashes_per_s": 1_200_000_000_000_u64,
                "target_power_fraction": null,
                "chip_voltage_offset_v": 0.0,
                "power_fraction": 1.0,
                "power_ceiling_fraction": 1.0,
                "chips": {"0": {
                    "address": 0,
                    "nonces": 0,
                    "hardware_errors": 0,
                    "core_register_reports": 0,
                    "estimated_hashes_per_s": 0,
                }},
            }}
        }))
    );
}

#[tokio::test(start_paused = true)]
async fn the_board_ceiling_caps_the_share_and_can_hold_the_chain_off() {
    let root = Tree::new(Arc::new(Unconfigured)).root();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_in(
        &root.child("threads").child("0"),
        stream::pending::<Result<Response, std::io::Error>>(),
        StallSink,
    );
    let sys = root.child("threads").child("0");
    let config = chip_config::bm1370();
    let held = |sys: &Cursor| sys.child("power_fraction").render_json();
    let modeled = |fraction: f32| {
        use crate::systree::AttributeValue;
        config.power_fraction_at(clock_at(fraction), None).to_json()
    };

    thread.configure().await.unwrap();
    time::sleep(Duration::from_millis(50)).await;
    assert_eq!(held(&sys), Some(serde_json::json!(1.0)));

    flags.power_ceiling.send(0.5).unwrap();
    time::sleep(Duration::from_millis(50)).await;
    assert_eq!(held(&sys), Some(modeled(0.5)));
    assert_eq!(
        sys.child("power_ceiling_fraction").render_json(),
        Some(serde_json::json!(0.5))
    );

    // A client asking for less than the ceiling gets what it asked.
    // Asking for more gets the ceiling.
    thread.set_power_fraction(0.25).await.unwrap();
    time::sleep(Duration::from_millis(50)).await;
    assert_eq!(held(&sys), Some(modeled(0.25)));
    thread.set_power_fraction(1.0).await.unwrap();
    time::sleep(Duration::from_millis(50)).await;
    assert_eq!(held(&sys), Some(modeled(0.5)));

    // A ceiling of zero keeps the chain off. Accepting the task
    // without blocking on StallSink proves bring-up did not run.
    flags.power_ceiling.send(0.0).unwrap();
    time::sleep(Duration::from_millis(50)).await;
    let result = time::timeout(Duration::from_secs(5), thread.update_task(test_task()))
        .await
        .expect("a chain held off takes the task at once");
    assert!(result.unwrap().is_none());
    assert!(!thread.status().is_active);
    assert_eq!(held(&sys), Some(serde_json::json!(0.0)));
}

#[tokio::test]
async fn a_zero_power_fraction_holds_the_chain_off() {
    // The stalling sink would park bring-up at its first chip
    // command, so a task that returns proves no bring-up ran
    let (mut thread, _shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        StallSink,
    );
    thread.set_power_fraction(0.0).await.unwrap();

    let result = time::timeout(Duration::from_secs(5), thread.update_task(test_task()))
        .await
        .expect("a chain held off takes the task at once");

    assert!(result.unwrap().is_none());
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!thread.status().is_active);
}

#[tokio::test(start_paused = true)]
async fn exits_when_handle_dropped() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        NullSink,
    );
    let mut events = thread.take_event_receiver().unwrap();

    drop(thread);

    let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(closed.expect("actor should exit").is_none());

    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn shutdown_aborts_bring_up() {
    // StallSink parks bring-up at its first chip command until the
    // shutdown signal arrives.
    let (mut thread, shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        StallSink,
    );

    // update_task returns promptly before bring-up reaches the stall
    let result = time::timeout(Duration::from_secs(5), thread.update_task(test_task()))
        .await
        .expect("update_task should not block on bring-up");
    assert!(result.unwrap().is_none());

    // Bring-up has begun once the startup reset assertion is released
    while !flags.reset_asserted.load(Ordering::SeqCst) {
        time::sleep(Duration::from_millis(1)).await;
    }
    while flags.reset_asserted.load(Ordering::SeqCst) {
        time::sleep(Duration::from_millis(1)).await;
    }
    shutdown_tx.send(()).unwrap();

    // The actor exits, disabling the chain on the way out
    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_stop_turns_a_running_chain_off_and_declares_zero() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    let published = |name: &str| sys.child(name).render_json();
    bring_up(&mut thread, &flags.log, 1.0).await;
    assert!(thread.status().is_active);
    assert!(last_declared(&mut events) > Some(HashRate::default()));

    flags.log.at(SETTLED_MS).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    flags.log.at(SETTLED_MS + STEP_MS).await;

    assert_eq!(flags.log.take(), turn_off(SETTLED_MS));
    assert!(!thread.status().is_active);
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));
    assert_eq!(published("hashes_per_s"), Some(serde_json::json!(0)));
    assert_eq!(published("power_fraction"), Some(serde_json::json!(0.0)));
    // The thread did not fail
    assert_eq!(published("status"), Some(serde_json::json!("present")));
}

#[tokio::test(start_paused = true)]
async fn a_stop_whose_turn_off_fails_tries_again_until_it_succeeds() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    bring_up(&mut thread, &flags.log, 1.0).await;
    fail_the_turn_off(&flags, true);

    flags.log.at(SETTLED_MS).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();

    assert_the_turn_off_is_tried_again(&flags).await;
}

#[tokio::test(start_paused = true)]
async fn a_zero_power_fraction_whose_turn_off_fails_tries_again_until_it_succeeds() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    bring_up(&mut thread, &flags.log, 1.0).await;
    fail_the_turn_off(&flags, true);

    flags.log.at(SETTLED_MS).await;
    thread.set_power_fraction(0.0).await.unwrap();

    assert_the_turn_off_is_tried_again(&flags).await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_thread_keeps_a_new_task_and_does_not_start() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(STEP_MS).await;
    log.take();

    // On the mock chain, a bring-up would run to its end
    let old_task = thread.update_task(test_task()).await.unwrap();
    log.at(SETTLED_MS).await;

    assert!(old_task.is_none());
    assert_eq!(log.take(), []);
    assert!(!thread.status().is_active);

    // The chain comes up only with work, so the thread has the
    // task
    flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(2 * SETTLED_MS).await;
    assert!(thread.status().is_active);
    assert!(flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn run_after_a_stop_brings_the_chain_up_again_with_the_work_it_kept() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let mut events = thread.take_event_receiver().unwrap();
    let log = &flags.log;
    let config = chip_config::bm1370();
    let (reset, full) = (*config.freq_range.start(), config.default_freq);
    bring_up(&mut thread, log, 1.0).await;
    let full_rate = last_declared(&mut events);
    log.at(SETTLED_MS).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();

    let run = 2 * SETTLED_MS;
    log.at(run).await;
    log.take();
    flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(run + SETTLED_MS).await;

    // The chain comes up as it does from a power fraction of
    // zero
    let (powered, ramped) = split_at_reset_release(log.take());
    assert_eq!(powered, [rail(run, reset), Did::RailEnabled]);
    let mut expected = vec![deadline(full)];
    expected.extend(rising(&clocks(reset, full), 0, STEP_MS));
    assert_eq!(ramped, expected);
    assert!(thread.status().is_active);
    assert_eq!(last_declared(&mut events), full_rate);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_bring_up_cuts_it_short_and_leaves_the_chain_off() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    thread.configure().await.unwrap();
    let log = &flags.log;

    // update_task returns promptly while bring-up ramps asynchronously
    let result = thread.update_task(test_task()).await;
    assert_eq!(log.now_ms(), 0);
    assert!(result.unwrap().is_none());

    // The stop arrives while the clock ramps
    let stop_ms = 30 * STEP_MS;
    log.at(stop_ms).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(stop_ms + STEP_MS).await;

    let did = log.take();
    assert!(did.iter().any(|did| matches!(did, Did::Clock(..))));
    assert!(did.ends_with(&turn_off(stop_ms)), "{did:?}");
    assert!(!thread.status().is_active);

    // The bring-up does not go on, and the thread did not fail
    log.at(SETTLED_MS).await;
    assert_eq!(log.take(), []);
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));
    assert_eq!(
        sys.child("fault").render_json(),
        Some(serde_json::json!(null))
    );
    assert_eq!(
        sys.child("status").render_json(),
        Some(serde_json::json!("present"))
    );

    // The chain comes up only with work, so the thread has the
    // task
    flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(2 * SETTLED_MS).await;
    assert!(thread.status().is_active);
}

#[tokio::test(start_paused = true)]
async fn a_stop_cuts_short_the_bring_up_that_a_run_started() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    bring_up_and_stop(&mut thread, &flags).await;

    let run = 2 * SETTLED_MS;
    log.at(run).await;
    flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(run + 30 * STEP_MS).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(run + SETTLED_MS).await;

    let did = log.take();
    let stop = run + 30 * STEP_MS;
    let Some(Did::Clock(last_ms, _)) = did[..did.len() - 3].last() else {
        panic!("the bring-up was in its ramp: {did:?}");
    };
    assert!(*last_ms < stop);
    assert!(did.ends_with(&turn_off(stop)), "{did:?}");
    assert!(!thread.status().is_active);
}

#[tokio::test(start_paused = true)]
async fn the_exit_signal_cuts_short_the_bring_up_that_a_run_started() {
    let (mut thread, shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    bring_up_and_stop(&mut thread, &flags).await;

    let run = 2 * SETTLED_MS;
    log.at(run).await;
    flags.run_signal.send(RunSignal::Run).unwrap();
    let exit = run + 30 * STEP_MS;
    log.at(exit).await;
    shutdown_tx.send(()).unwrap();

    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");
    assert_eq!(log.now_ms(), exit);
    let did = log.take();
    let Some(Did::Clock(last_ms, _)) = did.iter().rev().find(|d| matches!(d, Did::Clock(..)))
    else {
        panic!("the bring-up was in its ramp: {did:?}");
    };
    assert!(*last_ms < exit);
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_stop_cuts_a_ramp_step_short_and_ends_the_ramp() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    let ramp = clocks(clock_at(0.5), clock_at(1.0));
    bring_up(&mut thread, log, 0.5).await;

    // A rising step sets the rail and waits a lead before it
    // writes the clock. The stop arrives in that wait of the
    // third step.
    let t = SETTLED_MS;
    log.at(t).await;
    thread.set_power_fraction(1.0).await.unwrap();
    log.at(t + 2 * STEP_MS + LEAD_MS / 2).await;
    flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(t + SETTLED_MS).await;

    let mut expected = vec![deadline(clock_at(1.0))];
    expected.extend(rising_steps(&ramp[..3], t, STEP_MS));
    expected.push(rail(t + 2 * STEP_MS, ramp[3]));
    expected.extend(turn_off(t + 2 * STEP_MS + LEAD_MS / 2));
    assert_eq!(log.take(), expected);
}

#[tokio::test(start_paused = true)]
async fn a_stop_wins_over_a_handler_that_waits_on_a_full_event_channel() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let moment = Duration::from_millis(1);
    // The scheduler's end of the events, which nothing reads here
    let mut events = thread.take_event_receiver().unwrap();
    bring_up(&mut thread, &flags.log, 1.0).await;

    // The thread declares its hashrate for each of these, since
    // each changes the rate. The last one finds the channel full
    // and waits.
    let mut fractions = [0.9, 1.0].into_iter().cycle();
    while events.len() < events.max_capacity() {
        let fraction = fractions.next().unwrap();
        thread.set_power_fraction(fraction).await.unwrap();
        time::sleep(moment).await;
    }
    let fraction = fractions.next().unwrap();
    thread.set_power_fraction(fraction).await.unwrap();
    time::sleep(moment).await;

    flags.log.take();
    let stopped = flags.log.now_ms();
    flags.run_signal.send(RunSignal::Stop).unwrap();
    time::sleep(moment).await;

    assert_eq!(flags.log.take(), turn_off(stopped));
    assert!(!thread.status().is_active);

    // Zero is what the thread declares next, once the scheduler
    // reads again
    assert!(last_declared(&mut events) > Some(HashRate::default()));
    time::sleep(moment).await;
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));
}

#[tokio::test(start_paused = true)]
async fn the_exit_signal_ends_a_stopped_thread() {
    let (mut thread, shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    bring_up_and_stop(&mut thread, &flags).await;
    assert!(!flags.rail_on.load(Ordering::SeqCst));

    shutdown_tx.send(()).unwrap();

    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_client_can_cap_the_rail_of_a_stopped_chain_under_what_its_clock_needed() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let low = clock_at(0.2);
    bring_up_and_stop(&mut board.thread, &board.flags).await;

    board.write("max", rail_need(low)).unwrap();

    // The chain comes up again under the cap
    let run = 2 * SETTLED_MS;
    log.at(run).await;
    board.flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(run + SETTLED_MS).await;
    assert!(board.thread.status().is_active);
    assert_eq!(last_clock(&log.take()), low);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_chain_stays_off_through_changes_of_power_and_voltage() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let sys = board.tree.root().child("boards").child("mock");
    let hashes = sys.child("threads").child("0").child("hashes_per_s");
    bring_up_and_stop(&mut board.thread, &board.flags).await;

    // The thread has work, so each of these would start a chain
    // that a power fraction of zero had turned off, or move one
    // that runs
    board.thread.set_power_fraction(0.5).await.unwrap();
    log.at(2 * SETTLED_MS).await;
    board.flags.power_ceiling.send(0.8).unwrap();
    log.at(3 * SETTLED_MS).await;
    board.set_offset(Voltage::from_mv(10));
    log.at(4 * SETTLED_MS).await;
    let floor = Voltage::from_uv(rail_need(clock_at(1.0)).uv() + 200_000);
    let mut other = board.flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    log.at(5 * SETTLED_MS).await;
    other.clear_voltage().await.unwrap();
    log.at(6 * SETTLED_MS).await;

    // The rail's set point follows the other consumer, with the
    // output off
    let did = log.take();
    assert_eq!(rail_writes(&did).len(), did.len(), "{did:?}");
    assert!(!board.flags.rail_on.load(Ordering::SeqCst));
    assert!(board.flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!board.thread.status().is_active);
    assert_eq!(hashes.render_json(), Some(serde_json::json!(0)));
}

#[tokio::test(start_paused = true)]
async fn a_start_that_fails_raises_the_fault_and_turns_the_chain_off() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    let published = |name: &str| sys.child(name).render_json();
    thread.configure().await.unwrap();
    assert!(next_declared(&mut events).await > HashRate::default());

    // The scheduler receives Ok rather than an error, which would
    // make it discard the kept task.
    let answer = fail_to_start(&mut thread, &flags).await;
    assert!(answer.unwrap().is_none());

    // The bring-up had the power on and the chips out of reset
    let did = flags.log.take();
    assert!(did.contains(&Did::RailEnabled) && did.contains(&Did::ResetReleased));
    assert!(ends_with_turn_off(&did), "{did:?}");
    assert!(!thread.status().is_active);
    assert_eq!(published("fault"), Some(serde_json::json!("start_failed")));
    assert_eq!(published("status"), Some(serde_json::json!("faulted")));
    assert_eq!(published("hashes_per_s"), Some(serde_json::json!(0)));
    assert_eq!(published("power_fraction"), Some(serde_json::json!(0.0)));
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_whose_turn_off_fails_tries_again_until_it_succeeds() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    fail_the_turn_off(&flags, true);

    fail_to_start(&mut thread, &flags).await.unwrap();
    flags.log.take();
    assert_eq!(
        sys.child("fault").render_json(),
        Some(serde_json::json!("start_failed"))
    );

    assert_the_turn_off_is_tried_again(&flags).await;
}

#[tokio::test(start_paused = true)]
async fn a_faulted_thread_keeps_its_work_and_starts_nothing_by_itself() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let sys = board.thread_sys();
    fail_to_start(&mut board.thread, &board.flags)
        .await
        .unwrap();
    log.take();

    // The chips answer again, so each of these would start a
    // chain that a power fraction of zero had turned off. The
    // new task replaces the one whose start failed, which the
    // thread kept.
    board.flags.chips_silent.store(false, Ordering::SeqCst);
    let kept = board.thread.update_task(test_task()).await.unwrap();
    assert!(kept.is_some());
    log.at(SETTLED_MS).await;
    board.thread.set_power_fraction(0.5).await.unwrap();
    log.at(2 * SETTLED_MS).await;
    board.flags.power_ceiling.send(0.8).unwrap();
    log.at(3 * SETTLED_MS).await;
    board.set_offset(Voltage::from_mv(10));
    log.at(4 * SETTLED_MS).await;
    let floor = Voltage::from_uv(rail_need(clock_at(1.0)).uv() + 200_000);
    let mut other = board.flags.regulator.consumer("other");
    other.set_voltage(floor..=RAIL_TOP).await.unwrap();
    log.at(5 * SETTLED_MS).await;
    board.flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(6 * SETTLED_MS).await;
    board.flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(7 * SETTLED_MS).await;

    let did = log.take();
    let started = |did: &Did| matches!(did, Did::RailEnabled | Did::ResetReleased);
    assert!(!did.iter().any(started), "{did:?}");
    assert!(!board.thread.status().is_active);
    assert_eq!(
        sys.child("fault").render_json(),
        Some(serde_json::json!("start_failed"))
    );
    assert_eq!(
        sys.child("hashes_per_s").render_json(),
        Some(serde_json::json!(0))
    );
}

#[tokio::test(start_paused = true)]
async fn a_clients_clear_starts_the_chain_again_with_the_work_it_kept() {
    let mut board = UnderAClient::spawn();
    let mut events = board.thread.take_event_receiver().unwrap();
    let log = board.flags.log.clone();
    let sys = board.thread_sys();
    let published = |name: &str| sys.child(name).render_json();
    board.thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;
    fail_to_start(&mut board.thread, &board.flags)
        .await
        .unwrap();

    board.flags.chips_silent.store(false, Ordering::SeqCst);
    log.at(SETTLED_MS).await;
    board.clear_fault();
    log.at(2 * SETTLED_MS).await;

    // The chain comes up only with work, so the thread has the
    // task
    assert!(board.thread.status().is_active);
    assert!(board.flags.rail_on.load(Ordering::SeqCst));
    assert!(!board.flags.reset_asserted.load(Ordering::SeqCst));
    assert_eq!(published("fault"), Some(serde_json::json!(null)));
    assert_eq!(published("status"), Some(serde_json::json!("present")));
    assert_eq!(last_declared(&mut events), Some(full_rate));
}

#[tokio::test(start_paused = true)]
async fn a_second_failure_after_a_clear_raises_the_fault_again() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let sys = board.thread_sys();
    let published = |name: &str| sys.child(name).render_json();
    fail_to_start(&mut board.thread, &board.flags)
        .await
        .unwrap();
    log.at(SETTLED_MS).await;
    log.take();

    // The chips are still silent
    board.clear_fault();
    log.at(2 * SETTLED_MS).await;

    let did = log.take();
    assert!(did.contains(&Did::RailEnabled) && did.contains(&Did::ResetReleased));
    assert!(ends_with_turn_off(&did), "{did:?}");
    assert!(!board.thread.status().is_active);
    assert_eq!(published("fault"), Some(serde_json::json!("start_failed")));
    assert_eq!(published("status"), Some(serde_json::json!("faulted")));
    assert_eq!(published("hashes_per_s"), Some(serde_json::json!(0)));
}

#[tokio::test(start_paused = true)]
async fn a_clear_while_the_board_has_the_thread_stopped_waits_for_the_run() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    fail_to_start(&mut board.thread, &board.flags)
        .await
        .unwrap();
    board.flags.chips_silent.store(false, Ordering::SeqCst);
    board.flags.run_signal.send(RunSignal::Stop).unwrap();
    log.at(SETTLED_MS).await;

    board.clear_fault();
    log.at(2 * SETTLED_MS).await;
    assert!(!board.flags.rail_on.load(Ordering::SeqCst));

    board.flags.run_signal.send(RunSignal::Run).unwrap();
    log.at(3 * SETTLED_MS).await;
    assert!(board.thread.status().is_active);
    assert!(board.flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_regulator_that_is_not_ready_raises_no_fault_and_the_chain_starts_once_it_is() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    let mut events = thread.take_event_receiver().unwrap();
    let published = |name: &str| sys.child(name).render_json();
    thread.configure().await.unwrap();
    let full_rate = next_declared(&mut events).await;

    flags.rail_not_ready.store(true, Ordering::SeqCst);
    let answer = thread.update_task(test_task()).await;

    assert!(answer.unwrap().is_none());
    assert!(!thread.status().is_active);
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(published("fault"), Some(serde_json::json!(null)));
    assert_eq!(published("status"), Some(serde_json::json!("present")));
    assert_eq!(published("hashes_per_s"), Some(serde_json::json!(0)));
    assert_eq!(published("power_fraction"), Some(serde_json::json!(0.0)));
    assert_eq!(last_declared(&mut events), Some(HashRate::default()));

    // Once the supply comes on, sync writes the regulator state and
    // notifies the thread, which starts the chain with its kept task.
    flags.rail_not_ready.store(false, Ordering::SeqCst);
    flags.regulator.sync().await.unwrap();
    flags.log.at(SETTLED_MS).await;

    assert!(thread.status().is_active);
    assert!(flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(published("status"), Some(serde_json::json!("present")));
    assert_eq!(published("power_fraction"), Some(serde_json::json!(1.0)));
    assert_eq!(last_declared(&mut events), Some(full_rate));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_sender_leaves_the_last_signal_in_force() {
    async fn next(
        mut signal: watch::Receiver<RunSignal>,
        acted_on: RunSignal,
    ) -> Option<RunSignal> {
        let other = signal_other_than(acted_on, &mut signal);
        time::timeout(Duration::from_secs(60), other).await.ok()
    }

    // A stop that the board sent before it went away stays in
    // force
    let (tx, stopped) = watch::channel(RunSignal::Run);
    tx.send(RunSignal::Stop).unwrap();
    drop(tx);
    assert_eq!(
        next(stopped.clone(), RunSignal::Run).await,
        Some(RunSignal::Stop)
    );
    assert_eq!(next(stopped, RunSignal::Stop).await, None);

    // A board that never stops its thread
    let (_, running) = watch::channel(RunSignal::Run);
    assert_eq!(next(running, RunSignal::Run).await, None);
}

#[tokio::test(start_paused = true)]
async fn assign_task_returns_promptly_while_bring_up_runs_asynchronously() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;

    let result = thread.update_task(test_task()).await.unwrap();
    assert!(result.is_none());
    assert_eq!(log.now_ms(), 0);
    assert!(!thread.status().is_active);

    // Replacing work mid-bring-up also returns promptly and replaces
    // the waiting task.
    log.at(30 * STEP_MS).await;
    assert!(!thread.status().is_active);
    let replaced = thread.replace_task(test_task()).await.unwrap();
    assert!(replaced.is_some());
    assert_eq!(log.now_ms(), 30 * STEP_MS);

    wait_active(&thread).await;
    assert!(thread.status().is_active);
}

#[tokio::test(start_paused = true)]
async fn power_ceiling_takes_effect_mid_bring_up() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;

    thread.update_task(test_task()).await.unwrap();
    // Wait until the bring-up ramp is partway up.
    log.at(30 * STEP_MS).await;
    assert!(!thread.status().is_active);

    // Lower the board power ceiling mid-bring-up. Bring-up should
    // settle and verify at the throttled clock rather than full power.
    flags.power_ceiling.send(0.5).unwrap();
    wait_active(&thread).await;

    let did = log.take();
    assert_eq!(last_clock(&did), clock_at(0.5));
}

#[tokio::test(start_paused = true)]
async fn target_power_fraction_takes_effect_mid_bring_up() {
    let mut board = UnderAClient::spawn();
    let log = board.flags.log.clone();
    let target_selector: crate::systree::Selector = "/boards/mock/threads/0/target_power_fraction"
        .parse()
        .expect("valid selector");

    board.thread.update_task(test_task()).await.unwrap();
    log.at(30 * STEP_MS).await;
    assert!(!board.thread.status().is_active);

    // Setting target_power_fraction to 0.0 mid-bring-up aborts the
    // ramp and turns the chain off without faulting.
    board
        .configuration
        .store(
            &board.tree,
            vec![(target_selector.clone(), serde_json::json!(0.0))],
        )
        .unwrap();
    log.at(35 * STEP_MS).await;

    assert!(!board.thread.status().is_active);
    assert!(board.flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!board.flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(
        board.thread_sys().child("fault").render_json(),
        Some(serde_json::json!(null))
    );

    // Raising target_power_fraction back to 0.5 brings the chain up
    // to 0.5 with the kept task.
    board
        .configuration
        .store(&board.tree, vec![(target_selector, serde_json::json!(0.5))])
        .unwrap();
    wait_active(&board.thread).await;

    assert_eq!(last_clock(&log.take()), clock_at(0.5));
}

#[tokio::test(start_paused = true)]
async fn go_idle_turns_chain_off_and_resets_motion() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    let log = &flags.log;
    bring_up(&mut thread, log, 1.0).await;
    assert!(thread.status().is_active);
    assert!(flags.rail_on.load(Ordering::SeqCst));
    assert!(!flags.reset_asserted.load(Ordering::SeqCst));

    let idle_at = SETTLED_MS;
    log.at(idle_at).await;
    let old = thread.go_idle().await.unwrap();

    assert!(old.is_some());
    assert!(!thread.status().is_active);
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(log.take(), turn_off(idle_at));

    // A subsequent task brings the chain cleanly back up.
    thread.update_task(test_task()).await.unwrap();
    wait_active(&thread).await;
    assert!(thread.status().is_active);
    assert!(flags.rail_on.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn bring_up_rejects_mismatched_chip_model() {
    use crate::asic::bm13xx::register::ChipModel;

    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&sys);
    *flags.reported_model.lock().unwrap() = ChipModel::BM1362;

    thread.update_task(test_task()).await.unwrap();
    flags.log.at(2_000).await;

    assert!(!thread.status().is_active);
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_on.load(Ordering::SeqCst));
    assert_eq!(
        sys.child("fault").render_json(),
        Some(serde_json::json!("start_failed"))
    );
    assert_eq!(
        sys.child("status").render_json(),
        Some(serde_json::json!("faulted"))
    );
}

#[tokio::test(start_paused = true)]
async fn reported_power_fraction_at_reset_floor_reports_modeled_power() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, _flags) = spawn_thread_on_mock_chain_in(&sys);
    let config = chip_config::bm1370();
    let reset = *config.freq_range.start();
    let modeled_floor = config.power_fraction_at(reset, None);
    assert!(modeled_floor > 0.05, "{modeled_floor}");

    thread.set_power_fraction(0.001).await.unwrap();
    time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        sys.child("power_fraction").render_json(),
        Some(crate::systree::AttributeValue::to_json(&modeled_floor))
    );
}

#[tokio::test(start_paused = true)]
async fn negative_power_ceiling_clamps_to_zero() {
    let sys = thread_cursor();
    let (mut thread, _shutdown_tx, flags) = spawn_thread_in(
        &sys,
        stream::pending::<Result<Response, std::io::Error>>(),
        StallSink,
    );

    flags.power_ceiling.send(-0.5).unwrap();
    time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        sys.child("power_ceiling_fraction").render_json(),
        Some(serde_json::json!(0.0))
    );
    assert_eq!(
        sys.child("power_fraction").render_json(),
        Some(serde_json::json!(0.0))
    );
    let answer = thread.update_task(test_task()).await.unwrap();
    assert!(answer.is_none());
    assert!(!thread.status().is_active);
}
