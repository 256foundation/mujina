//! Backplane for board communication and lifecycle management.
//!
//! The Backplane acts as the communication substrate between mining boards and
//! the scheduler. Like a hardware backplane, it provides connection points for
//! boards to plug into, routes events between components, and manages board
//! lifecycle (hotplug, emergency shutdown, etc.).

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::Stream;
use tokio::sync::mpsc;
use tokio_stream::{StreamExt, StreamMap};
use tokio_util::sync::CancellationToken;

use crate::{
    board::{
        BackplaneConnector, BoardDescriptor, BoardInfo, BoardShutdown, ShutdownReason,
        VirtualBoardRegistry,
    },
    scheduler::ThreadRegistration,
    systree::{Claim, Cursor},
    tracing::prelude::*,
    transport::{Device, DeviceKey, TransportEvent, UsbDeviceInfo},
};

/// Board registry that uses inventory to find registered boards.
pub struct BoardRegistry;

impl BoardRegistry {
    /// Find the best matching board descriptor for this USB device.
    ///
    /// Uses pattern matching with specificity scoring to select the most
    /// appropriate board handler. When multiple patterns match, the one
    /// with the highest specificity score wins. Logs a warning if
    /// multiple descriptors tie for the highest specificity.
    ///
    /// Returns None if no registered boards match the device.
    pub fn find_descriptor(&self, device: &UsbDeviceInfo) -> Option<&'static BoardDescriptor> {
        select_best_descriptor(inventory::iter::<BoardDescriptor>(), device)
    }
}

/// Selects the highest-specificity matching descriptor, logging a
/// warning if multiple descriptors tie for the maximum score.
fn select_best_descriptor<'a>(
    descriptors: impl IntoIterator<Item = &'a BoardDescriptor>,
    device: &UsbDeviceInfo,
) -> Option<&'a BoardDescriptor> {
    let mut best: Option<(&'a BoardDescriptor, u32)> = None;
    let mut tied: Vec<&'static str> = Vec::new();

    for desc in descriptors {
        if !desc.pattern.matches(device) {
            continue;
        }
        let score = desc.pattern.specificity();
        match best {
            Some((_, best_score)) if score < best_score => {}
            Some((_, best_score)) if score == best_score => {
                tied.push(desc.name);
            }
            _ => {
                best = Some((desc, score));
                tied.clear();
            }
        }
    }

    let (winner, score) = best?;
    if !tied.is_empty() {
        warn!(
            selected = winner.name,
            tied = ?tied,
            specificity = score,
            vid = %format!("{:04x}", device.vid),
            pid = %format!("{:04x}", device.pid),
            "Multiple board descriptors tied for highest specificity"
        );
    }
    Some(winner)
}

/// Stream wrapper around a transport receiver that yields a single
/// `None` item before closing.
///
/// Lets [`StreamMap`] callers detect when a transport closes without
/// sending `InitialEnumerationComplete`.
struct TransportStream {
    rx: mpsc::Receiver<TransportEvent>,
    closed: bool,
}

impl TransportStream {
    fn new(rx: mpsc::Receiver<TransportEvent>) -> Self {
        Self { rx, closed: false }
    }
}

impl Stream for TransportStream {
    type Item = Option<TransportEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.closed {
            return Poll::Ready(None);
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(event)) => Poll::Ready(Some(Some(event))),
            Poll::Ready(None) => {
                self.closed = true;
                Poll::Ready(Some(None))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Backplane that connects boards to the scheduler.
///
/// Acts as the communication substrate between mining boards and the work
/// scheduler. Boards plug into the backplane, which routes their events and
/// manages their lifecycle.
pub struct Backplane {
    registry: BoardRegistry,
    virtual_registry: VirtualBoardRegistry,
    /// Active boards, each under the key of the device it runs on
    boards: HashMap<DeviceKey, ActiveBoard>,
    /// One event receiver per transport; the count sets how many initial
    /// enumeration completions to wait for.
    event_rxs: Vec<mpsc::Receiver<TransportEvent>>,
    /// Channel to register hash threads with the scheduler
    scheduler_tx: mpsc::Sender<ThreadRegistration>,
    /// Systree cursor on the collection of boards.
    sys_boards: Cursor,
    /// Callback run once startup devices have been handled.
    enumerated: Option<Box<dyn FnOnce() + Send>>,
}

impl Backplane {
    /// Create a new backplane.
    pub fn new(
        event_rxs: Vec<mpsc::Receiver<TransportEvent>>,
        scheduler_tx: mpsc::Sender<ThreadRegistration>,
        sys_boards: Cursor,
    ) -> Self {
        Self {
            registry: BoardRegistry,
            virtual_registry: VirtualBoardRegistry,
            boards: HashMap::new(),
            event_rxs,
            scheduler_tx,
            sys_boards,
            enumerated: None,
        }
    }

    /// Sets a callback to run after initial enumeration completes and
    /// startup boards have started.
    pub fn when_enumerated(mut self, run: impl FnOnce() + Send + 'static) -> Self {
        self.enumerated = Some(Box::new(run));
        self
    }

    /// Runs the backplane until shutdown is requested, then stops all
    /// boards.
    pub async fn run(mut self, shutdown: CancellationToken) {
        self.route_events(&shutdown).await;

        // Boards outlive their transports: the CPU miner's closes as
        // soon as its board is up. Stop them only on shutdown.
        shutdown.cancelled().await;
        self.shutdown_all_boards().await;
    }

    /// Routes transport events until shutdown is requested or all
    /// transports close.
    ///
    /// Shutdown is checked only while waiting for the next event, so an
    /// in-flight connect or disconnect handler finishes cleanly instead
    /// of dropping a half-started or half-stopped board.
    async fn route_events(&mut self, shutdown: &CancellationToken) {
        // Multiplex the per-transport receivers. The number of transports is
        // how many initial-enumeration completions to wait for.
        let mut streams: StreamMap<usize, TransportStream> = StreamMap::new();
        for (i, rx) in std::mem::take(&mut self.event_rxs).into_iter().enumerate() {
            streams.insert(i, TransportStream::new(rx));
        }
        let transport_count = streams.len();
        let mut completed: HashSet<usize> = HashSet::new();
        let mut completion_sent = false;

        // No transports means nothing to enumerate; let the scheduler proceed.
        if transport_count == 0 {
            self.send_enumeration_complete().await;
            completion_sent = true;
        }

        loop {
            let next = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                next = streams.next() => next,
            };
            let Some((transport, item)) = next else {
                break;
            };

            match item {
                Some(TransportEvent::Connected(device)) => {
                    self.handle_connected(device).await;
                }
                Some(TransportEvent::Disconnected(key)) => {
                    self.handle_disconnected(key).await;
                }
                Some(TransportEvent::InitialEnumerationComplete) => {
                    completed.insert(transport);
                    if !completion_sent && completed.len() == transport_count {
                        self.send_enumeration_complete().await;
                        completion_sent = true;
                    }
                }
                None => {
                    if completed.insert(transport) {
                        warn!(
                            transport,
                            "Transport closed before initial enumeration completed"
                        );
                        if !completion_sent && completed.len() == transport_count {
                            self.send_enumeration_complete().await;
                            completion_sent = true;
                        }
                    }
                }
            }
        }
    }

    /// Shuts down all boards managed by this backplane concurrently.
    async fn shutdown_all_boards(&mut self) {
        let boards: Vec<ActiveBoard> = self.boards.drain().map(|(_, board)| board).collect();
        futures::future::join_all(boards.into_iter().map(|mut board| async move {
            board.shutdown(ShutdownReason::Graceful).await;
            info!(
                board = %board.info.key,
                model = %board.info.model,
                "Board stopped"
            );
        }))
        .await;
    }

    /// Stops and removes any active board already running on `key`.
    async fn stop_existing_board(&mut self, key: &DeviceKey) {
        if let Some(mut replaced) = self.boards.remove(key) {
            warn!(
                board = %replaced.info.key,
                model = %replaced.info.model,
                "Board replaced by another on the same device"
            );
            replaced.shutdown(ShutdownReason::Graceful).await;
        }
    }

    /// Returns another active device whose board claims `board_key`,
    /// if any.
    fn find_duplicate_systree_key(&self, key: &DeviceKey, board_key: &str) -> Option<&DeviceKey> {
        self.boards
            .iter()
            .find(|(other_key, board)| *other_key != key && board.info.key == board_key)
            .map(|(other_key, _)| other_key)
    }

    /// Routes a board connection's parts to where they belong.
    ///
    /// The board is kept under the key of the device it runs on. A
    /// board already under that key is stopped first.
    async fn start_board(&mut self, key: DeviceKey, conn: BackplaneConnector) {
        self.stop_existing_board(&key).await;

        if let Some(existing_device) = self.find_duplicate_systree_key(&key, &conn.info.key) {
            warn!(
                board = %conn.info.key,
                existing_device = ?existing_device,
                new_device = ?key,
                "Duplicate board systree key across distinct devices"
            );
        }

        let BackplaneConnector {
            info,
            claim,
            threads,
            shutdown,
        } = conn;

        let board = ActiveBoard {
            info,
            shutdown,
            _claim: claim,
        };
        info!(
            board = %board.info.key,
            model = %board.info.model,
            threads = threads.len(),
            "Board started."
        );

        for thread in threads {
            if let Err(e) = self
                .scheduler_tx
                .send(ThreadRegistration::Thread(thread))
                .await
            {
                error!(
                    board = %board.info.key,
                    error = %e,
                    "Failed to send thread to scheduler"
                );
                break;
            }
        }

        self.boards.insert(key, board);
    }

    /// Tell the scheduler that startup enumeration across all transports is
    /// done. Sent on the thread channel, after every starting thread, so FIFO
    /// ordering guarantees the scheduler has registered them all first.
    async fn send_enumeration_complete(&mut self) {
        if let Some(run) = self.enumerated.take() {
            run();
        }

        if self
            .scheduler_tx
            .send(ThreadRegistration::InitialEnumerationComplete)
            .await
            .is_err()
        {
            debug!("Scheduler dropped before initial enumeration completed");
        }
    }

    /// Starts a board for a connected device, if the device is one.
    async fn handle_connected(&mut self, device: Device) {
        let key = device.key();

        // Stop any existing board on this device before calling the
        // factory so old and new instances never open the same USB
        // serial ports concurrently or tear down the new board.
        self.stop_existing_board(&key).await;

        match device {
            Device::Usb(device_info) => {
                let Some(descriptor) = self.registry.find_descriptor(&device_info) else {
                    return;
                };

                info!(
                    board = descriptor.name,
                    vid = %format!("{:04x}", device_info.vid),
                    pid = %format!("{:04x}", device_info.pid),
                    manufacturer = ?device_info.manufacturer,
                    product = ?device_info.product,
                    serial = ?device_info.serial_number,
                    "Hash board connected via USB."
                );

                let sys_boards = self.sys_boards.clone();
                let conn = match (descriptor.create_fn)(device_info, sys_boards).await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!(
                            board = descriptor.name,
                            error = %e,
                            "Failed to create board"
                        );
                        return;
                    }
                };

                self.start_board(key, conn).await;
            }
            Device::Cpu(device_info) => {
                let Some(descriptor) = self.virtual_registry.find("cpu_miner") else {
                    error!("No virtual board descriptor found for cpu_miner");
                    return;
                };

                info!(
                    board = descriptor.name,
                    threads = device_info.thread_count,
                    "CPU miner board connected."
                );

                let conn = match (descriptor.create_fn)(self.sys_boards.clone()).await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!(
                            board = descriptor.name,
                            error = %e,
                            "Failed to create CPU miner board"
                        );
                        return;
                    }
                };

                self.start_board(key, conn).await;
            }
        }
    }

    /// Stops the board on a disconnected device.
    ///
    /// Most devices that a transport reports are not boards, and their
    /// removal changes nothing here.
    async fn handle_disconnected(&mut self, key: DeviceKey) {
        if let Some(mut board) = self.boards.remove(&key) {
            board.shutdown(ShutdownReason::Disconnected).await;
            info!(
                board = %board.info.key,
                model = %board.info.model,
                "Board disconnected"
            );
        }
    }
}

/// Per-board state the backplane keeps for lifecycle management.
///
/// Dropping it, after the board's shutdown, ends the board's claim
/// on its place in the tree. The board then leaves the tree, or
/// stays, absent, while a configuration entry includes its key.
struct ActiveBoard {
    info: BoardInfo,
    shutdown: Option<BoardShutdown>,
    _claim: Claim,
}

impl ActiveBoard {
    async fn shutdown(&mut self, reason: ShutdownReason) {
        if let Some(shutdown) = self.shutdown.take() {
            shutdown(reason).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::time;

    use super::*;
    use crate::board::{BoardAttributes, BoardModel};
    use crate::systree::{Tree, Unconfigured};
    use crate::transport::{cpu, usb::DevicePath};

    /// Returns a cursor on the boards collection of a fresh tree.
    fn test_boards() -> Cursor {
        Tree::new(Arc::new(Unconfigured))
            .root()
            .collection("boards")
    }

    /// Returns a board with no threads that sets `stopped` on shutdown.
    fn test_board(stopped: &Arc<AtomicBool>) -> BackplaneConnector {
        test_board_in(&test_boards(), stopped)
    }

    /// Returns a test board in `boards` that sets `stopped` on
    /// shutdown.
    fn test_board_in(boards: &Cursor, stopped: &Arc<AtomicBool>) -> BackplaneConnector {
        const MODEL: BoardModel = BoardModel {
            name: "Test Board",
            key: "test-board",
        };
        let (attrs, claim) = BoardAttributes::attach(boards, MODEL, "unknown");
        BackplaneConnector {
            info: BoardInfo {
                model: MODEL.name.into(),
                key: attrs.key().into(),
                serial_number: None,
            },
            claim,
            threads: Vec::new(),
            shutdown: Some(Box::new({
                let stopped = stopped.clone();
                move |_| {
                    Box::pin(async move {
                        stopped.store(true, Ordering::SeqCst);
                    })
                }
            })),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn boards_run_until_shutdown_after_transports_close() {
        // A transport that closes once its board is up, as the CPU
        // miner's does.
        let (transport_tx, transport_rx) = mpsc::channel(1);
        drop(transport_tx);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, test_boards());

        let stopped = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Cpu(cpu::DeviceId::new("test-board"));
        backplane.start_board(key, test_board(&stopped)).await;

        let shutdown = CancellationToken::new();
        let mut run = tokio::spawn(backplane.run(shutdown.clone()));

        // Time is paused, so the runtime skips straight to the timeout
        // once the backplane goes idle.
        let finished_early = time::timeout(Duration::from_secs(3600), &mut run)
            .await
            .is_ok();
        assert!(!finished_early, "backplane exited before shutdown");
        assert!(
            !stopped.load(Ordering::SeqCst),
            "board stopped before shutdown"
        );

        shutdown.cancel();
        run.await.unwrap();
        assert!(
            stopped.load(Ordering::SeqCst),
            "board not stopped on shutdown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_hook_runs_once_each_transport_has_enumerated() {
        let (first_tx, first_rx) = mpsc::channel(1);
        let (second_tx, second_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let enumerated = Arc::new(AtomicBool::new(false));
        let backplane = Backplane::new(vec![first_rx, second_rx], scheduler_tx, test_boards())
            .when_enumerated({
                let enumerated = enumerated.clone();
                move || enumerated.store(true, Ordering::SeqCst)
            });
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        first_tx
            .send(TransportEvent::InitialEnumerationComplete)
            .await
            .unwrap();
        time::sleep(Duration::from_secs(1)).await;
        let after_one = enumerated.load(Ordering::SeqCst);
        second_tx
            .send(TransportEvent::InitialEnumerationComplete)
            .await
            .unwrap();
        time::sleep(Duration::from_secs(1)).await;

        assert!(
            !after_one,
            "the hook ran with one transport still enumerating"
        );
        assert!(enumerated.load(Ordering::SeqCst));
        shutdown.cancel();
        run.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_usb_removal_leaves_boards_running() {
        let (transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, test_boards());

        let stopped = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Usb(DevicePath::new("/sys/devices/test-board"));
        backplane.start_board(key, test_board(&stopped)).await;

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        // Some other USB device, such as a keyboard, is unplugged.
        let removed = DeviceKey::Usb(DevicePath::new("/sys/devices/some-other-device"));
        transport_tx
            .send(TransportEvent::Disconnected(removed))
            .await
            .unwrap();

        // The clock is paused, so this returns once the backplane
        // has handled the event and gone idle.
        time::sleep(Duration::from_secs(1)).await;
        assert!(
            !stopped.load(Ordering::SeqCst),
            "board stopped by an unrelated removal"
        );

        shutdown.cancel();
        run.await.unwrap();
        assert!(
            stopped.load(Ordering::SeqCst),
            "board not stopped on shutdown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn usb_removal_stops_only_the_board_on_that_device() {
        let (transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, test_boards());

        let removed = Arc::new(AtomicBool::new(false));
        let removed_key = DeviceKey::Usb(DevicePath::new("/sys/devices/removed-board"));
        backplane
            .start_board(removed_key.clone(), test_board(&removed))
            .await;

        let kept = Arc::new(AtomicBool::new(false));
        let kept_key = DeviceKey::Usb(DevicePath::new("/sys/devices/kept-board"));
        backplane.start_board(kept_key, test_board(&kept)).await;

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        transport_tx
            .send(TransportEvent::Disconnected(removed_key))
            .await
            .unwrap();

        // The clock is paused, so this returns once the backplane
        // has handled the event and gone idle.
        time::sleep(Duration::from_secs(1)).await;
        assert!(
            removed.load(Ordering::SeqCst),
            "board not stopped when its device was removed"
        );
        assert!(
            !kept.load(Ordering::SeqCst),
            "board stopped by another board's removal"
        );

        shutdown.cancel();
        run.await.unwrap();
        assert!(kept.load(Ordering::SeqCst), "board not stopped on shutdown");
    }

    #[tokio::test]
    async fn a_second_board_on_a_device_stops_the_first() {
        let (_transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, test_boards());

        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Usb(DevicePath::new("/sys/devices/test-board"));
        backplane.start_board(key.clone(), test_board(&first)).await;
        backplane.start_board(key, test_board(&second)).await;

        assert!(first.load(Ordering::SeqCst), "replaced board not stopped");
        assert!(!second.load(Ordering::SeqCst), "new board stopped");
    }

    #[tokio::test]
    async fn a_replaced_board_leaves_its_successor_in_the_tree() {
        let boards = test_boards();
        let (_transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());
        let stopped = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Usb(DevicePath::new("/sys/devices/test-board"));

        backplane
            .start_board(key.clone(), test_board_in(&boards, &stopped))
            .await;
        backplane
            .start_board(key, test_board_in(&boards, &stopped))
            .await;

        assert_eq!(
            boards
                .child("test-board-unknown")
                .child("status")
                .render_json(),
            Some(serde_json::json!("present"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unplugged_board_leaves_the_tree() {
        let boards = test_boards();
        let (transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());
        let stopped = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Usb(DevicePath::new("/sys/devices/test-board"));
        backplane
            .start_board(key.clone(), test_board_in(&boards, &stopped))
            .await;
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        transport_tx
            .send(TransportEvent::Disconnected(key))
            .await
            .unwrap();

        // The clock is paused, so this returns once the backplane
        // has handled the event and gone idle.
        time::sleep(Duration::from_secs(1)).await;
        assert_eq!(boards.render_json(), Some(serde_json::json!({})));

        shutdown.cancel();
        run.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_in_flight_disconnect_handler_to_finish() {
        let (transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, test_boards());

        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let key = DeviceKey::Usb(DevicePath::new("/sys/devices/slow-board"));

        let boards = test_boards();
        const MODEL: BoardModel = BoardModel {
            name: "Test Board",
            key: "test-board",
        };
        let (attrs, claim) = BoardAttributes::attach(&boards, MODEL, "slow");
        let conn = BackplaneConnector {
            info: BoardInfo {
                model: MODEL.name.into(),
                key: attrs.key().into(),
                serial_number: None,
            },
            claim,
            threads: Vec::new(),
            shutdown: Some(Box::new({
                let started = started.clone();
                let finished = finished.clone();
                move |_| {
                    Box::pin(async move {
                        started.store(true, Ordering::SeqCst);
                        time::sleep(Duration::from_secs(2)).await;
                        finished.store(true, Ordering::SeqCst);
                    })
                }
            })),
        };
        backplane.start_board(key.clone(), conn).await;

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        transport_tx
            .send(TransportEvent::Disconnected(key))
            .await
            .unwrap();
        // Let the disconnect handler start its shutdown future
        time::sleep(Duration::from_millis(500)).await;
        assert!(started.load(Ordering::SeqCst));
        assert!(!finished.load(Ordering::SeqCst));

        // Cancel backplane mid-disconnect; the in-flight handler must
        // still finish.
        shutdown.cancel();
        run.await.unwrap();
        assert!(
            finished.load(Ordering::SeqCst),
            "in-flight disconnect shutdown was dropped on backplane cancellation"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transport_closing_before_enumeration_still_completes_startup() {
        let (first_tx, first_rx) = mpsc::channel(1);
        let (second_tx, second_rx) = mpsc::channel(1);
        let (scheduler_tx, mut scheduler_rx) = mpsc::channel(10);
        let enumerated = Arc::new(AtomicBool::new(false));
        let backplane = Backplane::new(vec![first_rx, second_rx], scheduler_tx, test_boards())
            .when_enumerated({
                let enumerated = enumerated.clone();
                move || enumerated.store(true, Ordering::SeqCst)
            });

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        // First transport enumerates and stays open (like USB hotplug).
        first_tx
            .send(TransportEvent::InitialEnumerationComplete)
            .await
            .unwrap();
        time::sleep(Duration::from_secs(1)).await;
        assert!(!enumerated.load(Ordering::SeqCst));

        // Second transport closes without sending
        // InitialEnumerationComplete.
        drop(second_tx);
        time::sleep(Duration::from_secs(1)).await;

        assert!(
            enumerated.load(Ordering::SeqCst),
            "startup stalled when a transport closed early"
        );
        assert!(matches!(
            scheduler_rx.try_recv(),
            Ok(ThreadRegistration::InitialEnumerationComplete)
        ));

        drop(first_tx);
        shutdown.cancel();
        run.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_all_boards_runs_concurrently() {
        let (_transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let boards = test_boards();
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());

        let make_slow = |serial: &str| {
            const MODEL: BoardModel = BoardModel {
                name: "Test Board",
                key: "test-board",
            };
            let (attrs, claim) = BoardAttributes::attach(&boards, MODEL, serial);
            BackplaneConnector {
                info: BoardInfo {
                    model: MODEL.name.into(),
                    key: attrs.key().into(),
                    serial_number: Some(serial.into()),
                },
                claim,
                threads: Vec::new(),
                shutdown: Some(Box::new(|_| {
                    Box::pin(async {
                        time::sleep(Duration::from_secs(2)).await;
                    })
                })),
            }
        };

        backplane
            .start_board(
                DeviceKey::Usb(DevicePath::new("/sys/devices/board-1")),
                make_slow("1"),
            )
            .await;
        backplane
            .start_board(
                DeviceKey::Usb(DevicePath::new("/sys/devices/board-2")),
                make_slow("2"),
            )
            .await;

        let start = time::Instant::now();
        backplane.shutdown_all_boards().await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(3),
            "expected concurrent shutdown in ~2s, took {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_and_shutdown_pass_distinct_shutdown_reasons() {
        use parking_lot::Mutex;

        let (transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let boards = test_boards();
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());

        let make_recording = |serial: &str, seen: Arc<Mutex<Option<ShutdownReason>>>| {
            const MODEL: BoardModel = BoardModel {
                name: "Test Board",
                key: "test-board",
            };
            let (attrs, claim) = BoardAttributes::attach(&boards, MODEL, serial);
            BackplaneConnector {
                info: BoardInfo {
                    model: MODEL.name.into(),
                    key: attrs.key().into(),
                    serial_number: Some(serial.into()),
                },
                claim,
                threads: Vec::new(),
                shutdown: Some(Box::new(move |reason| {
                    Box::pin(async move {
                        *seen.lock() = Some(reason);
                    })
                })),
            }
        };

        let unplugged_reason = Arc::new(Mutex::new(None));
        let unplugged_key = DeviceKey::Usb(DevicePath::new("/sys/devices/unplugged"));
        backplane
            .start_board(
                unplugged_key.clone(),
                make_recording("1", unplugged_reason.clone()),
            )
            .await;

        let graceful_reason = Arc::new(Mutex::new(None));
        let graceful_key = DeviceKey::Usb(DevicePath::new("/sys/devices/graceful"));
        backplane
            .start_board(graceful_key, make_recording("2", graceful_reason.clone()))
            .await;

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(backplane.run(shutdown.clone()));

        transport_tx
            .send(TransportEvent::Disconnected(unplugged_key))
            .await
            .unwrap();
        time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*unplugged_reason.lock(), Some(ShutdownReason::Disconnected));

        shutdown.cancel();
        run.await.unwrap();
        assert_eq!(*graceful_reason.lock(), Some(ShutdownReason::Graceful));
    }

    #[tokio::test]
    async fn duplicate_systree_key_across_distinct_devices_is_detected() {
        let (_transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let boards = test_boards();
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());

        let first_key = DeviceKey::Usb(DevicePath::new("/sys/devices/first"));
        let second_key = DeviceKey::Usb(DevicePath::new("/sys/devices/second"));
        let stopped_a = Arc::new(AtomicBool::new(false));
        let stopped_b = Arc::new(AtomicBool::new(false));

        backplane
            .start_board(first_key.clone(), test_board_in(&boards, &stopped_a))
            .await;
        assert_eq!(
            backplane.find_duplicate_systree_key(&second_key, "test-board-unknown"),
            Some(&first_key)
        );
        // Same device key is replacement, not a cross-device duplicate
        assert_eq!(
            backplane.find_duplicate_systree_key(&first_key, "test-board-unknown"),
            None
        );

        backplane
            .start_board(second_key.clone(), test_board_in(&boards, &stopped_b))
            .await;
        assert!(!stopped_a.load(Ordering::SeqCst));
        assert!(!stopped_b.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_connected_stops_existing_board_before_factory() {
        let (_transport_tx, transport_rx) = mpsc::channel(1);
        let (scheduler_tx, _scheduler_rx) = mpsc::channel(10);
        let boards = test_boards();
        let mut backplane = Backplane::new(vec![transport_rx], scheduler_tx, boards.clone());

        let stopped = Arc::new(AtomicBool::new(false));
        let path = DevicePath::new("/sys/devices/replaced-board");
        let key = DeviceKey::Usb(path.clone());
        backplane
            .start_board(key, test_board_in(&boards, &stopped))
            .await;

        // Connected event for the same device key stops the prior board
        // before attempting to construct a new one.
        let device = Device::Usb(UsbDeviceInfo {
            device_path: path,
            ..Default::default()
        });
        backplane.handle_connected(device).await;

        assert!(
            stopped.load(Ordering::SeqCst),
            "existing board was not stopped before factory lookup"
        );
    }

    #[test]
    fn select_best_descriptor_picks_highest_specificity_and_handles_ties() {
        use crate::board::pattern::{BoardPattern, Match, StringMatch};

        fn dummy_factory(
            _: UsbDeviceInfo,
            _: Cursor,
        ) -> futures::future::BoxFuture<'static, anyhow::Result<BackplaneConnector>> {
            Box::pin(async { Err(anyhow::anyhow!("unused")) })
        }

        let generic = BoardDescriptor {
            pattern: BoardPattern {
                vid: Match::Specific(0x1234),
                ..BoardPattern::wildcard()
            },
            name: "Generic",
            create_fn: dummy_factory,
        };
        let specific_a = BoardDescriptor {
            pattern: BoardPattern {
                vid: Match::Specific(0x1234),
                product: Match::Specific(StringMatch::Exact("Board")),
                ..BoardPattern::wildcard()
            },
            name: "Specific A",
            create_fn: dummy_factory,
        };
        let specific_b = BoardDescriptor {
            pattern: BoardPattern {
                vid: Match::Specific(0x1234),
                manufacturer: Match::Specific(StringMatch::Exact("Vendor")),
                ..BoardPattern::wildcard()
            },
            name: "Specific B",
            create_fn: dummy_factory,
        };

        let device = UsbDeviceInfo {
            vid: 0x1234,
            manufacturer: Some("Vendor".into()),
            product: Some("Board".into()),
            ..Default::default()
        };

        let best = select_best_descriptor([&generic, &specific_a], &device).unwrap();
        assert_eq!(best.name, "Specific A");

        // Tie between specific_a and specific_b selects one without
        // panicking.
        let tied = select_best_descriptor([&generic, &specific_a, &specific_b], &device).unwrap();
        assert_eq!(tied.name, "Specific A");
    }
}
