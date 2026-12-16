use std::sync::atomic::Ordering;

use futures::stream;
use tokio::time::{self, Duration};

use super::super::*;
use super::harness::*;

#[tokio::test(start_paused = true)]
async fn exits_when_response_stream_ends() {
    let (mut thread, _shutdown_tx, flags) = spawn_thread(stream::iter(Vec::new()), NullSink);
    let mut events = thread.take_event_receiver().unwrap();

    // The actor disables the chain before it drops its event
    // sender, so a closed event channel implies the cleanup ran
    let closed = time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(closed.expect("actor should exit").is_none());

    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_enabled.load(Ordering::SeqCst));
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
    assert!(!flags.rail_enabled.load(Ordering::SeqCst));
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
    assert!(!flags.rail_enabled.load(Ordering::SeqCst));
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
    assert!(!flags.rail_enabled.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn shutdown_aborts_bring_up() {
    // StallSink parks bring-up at its first chip command until the
    // shutdown signal arrives.
    let (mut thread, shutdown_tx, flags) = spawn_thread(
        stream::pending::<Result<Response, std::io::Error>>(),
        StallSink,
    );

    let assign = thread.update_task(test_task());
    let signal = async {
        // Bring-up has begun once the startup reset assertion
        // is released
        while !flags.reset_asserted.load(Ordering::SeqCst) {
            time::sleep(Duration::from_millis(1)).await;
        }
        while flags.reset_asserted.load(Ordering::SeqCst) {
            time::sleep(Duration::from_millis(1)).await;
        }
        shutdown_tx.send(()).unwrap();
    };
    let (result, _) = time::timeout(Duration::from_secs(60), async {
        tokio::join!(assign, signal)
    })
    .await
    .expect("bring-up should abort");

    assert!(result.is_err());

    // The actor exits, disabling the chain on the way out
    time::timeout(Duration::from_secs(5), shutdown_tx.closed())
        .await
        .expect("actor should drop its shutdown receiver");
    assert!(flags.reset_asserted.load(Ordering::SeqCst));
    assert!(!flags.rail_enabled.load(Ordering::SeqCst));
}
