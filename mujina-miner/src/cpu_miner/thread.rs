//! CPU mining HashThread implementation.
//!
//! Provides the scheduler-facing interface for a CPU mining thread.
//! Uses the actor pattern with a dedicated `std::thread` for hashing.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use tokio::sync::{mpsc as tokio_mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::attributes::{CpuThreadAttributes, effective_duty, power_share};
use super::hasher::{self, MinerCommand};
use crate::{
    asic::hash_thread::{
        HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus,
        ThreadAttributes,
    },
    tracing::prelude::*,
    types::{HashRate, Ratio},
};

/// Messages handled by the single watcher task that serializes systree
/// publication and deduplicated `ExpectedHashRate` notifications.
enum WatcherCommand {
    SetPowerFraction {
        fraction: f32,
        ack: oneshot::Sender<()>,
    },
    Configure {
        peak: HashRate,
        ack: oneshot::Sender<Result<()>>,
    },
}

/// CPU mining thread implementing the HashThread trait.
///
/// Wraps a `std::thread` running the CPU mining loop and provides
/// the async interface expected by the scheduler.
pub struct CpuHashThread {
    /// Human-readable name for logging.
    name: String,

    /// Channel for sending commands to the mining thread.
    command_tx: mpsc::Sender<MinerCommand>,

    /// Channel to the watcher task that owns systree power publication
    /// and `ExpectedHashRate` events.
    watcher_tx: tokio_mpsc::Sender<WatcherCommand>,

    /// Event receiver (taken by scheduler).
    event_rx: Option<tokio_mpsc::Receiver<HashThreadEvent>>,

    /// Shared status for queries.
    status: Arc<RwLock<HashThreadStatus>>,

    /// Cached capabilities.
    capabilities: HashThreadCapabilities,

    /// Shutdown flag shared with mining thread.
    shutdown: Arc<AtomicBool>,

    /// Handle to the mining thread (joined on drop).
    thread_handle: Option<std::thread::JoinHandle<()>>,

    /// Watcher task owning systree publication and expected hashrate
    /// updates.
    watcher: Option<JoinHandle<()>>,

    /// Keeps the thread's systree settings registered for the
    /// thread's lifetime.
    _attrs: CpuThreadAttributes,
}

impl CpuHashThread {
    /// Create a new CPU mining thread.
    ///
    /// Spawns a dedicated `std::thread` for CPU-bound hashing.
    ///
    /// # Arguments
    ///
    /// * `name` - Human-readable name for logging
    /// * `attrs` - The thread's attributes in the tree
    /// * `start_nonce` - Initial nonce value for each new task
    pub fn new(name: String, attrs: CpuThreadAttributes, start_nonce: u32) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = tokio_mpsc::channel(100);
        let (watcher_tx, watcher_rx) = tokio_mpsc::channel(32);

        let status = Arc::new(RwLock::new(HashThreadStatus::default()));
        let shutdown = Arc::new(AtomicBool::new(false));

        // Subscribe to target_duty before reading its initial value so
        // no concurrent write is missed before the watcher starts.
        let mut watcher_duty_rx = attrs.target_duty.subscribe();
        let initial_client_duty = *watcher_duty_rx.borrow_and_update();
        let (power_tx, hasher_power_rx) = watch::channel(1.0_f32);
        let initial_duty = effective_duty(initial_client_duty, 1.0);
        Self::publish_share(&attrs.thread, initial_duty);

        // Clone for the spawned OS mining thread
        let status_clone = Arc::clone(&status);
        let shutdown_clone = Arc::clone(&shutdown);
        let thread_name = name.clone();
        let hasher_duty_rx = attrs.target_duty.subscribe();
        let hasher_attrs = attrs.thread.clone();

        // Spawn the mining thread
        let handle = std::thread::Builder::new()
            .name(format!("cpu-miner-{}", name))
            .spawn(move || {
                hasher::run_mining_loop(
                    thread_name,
                    cmd_rx,
                    status_clone,
                    hasher_duty_rx,
                    hasher_power_rx,
                    hasher_attrs,
                    start_nonce,
                    shutdown_clone,
                );
            })
            .expect("Failed to spawn CPU mining thread");

        let watcher = tokio::spawn(run_watcher(
            name.clone(),
            watcher_duty_rx,
            power_tx,
            watcher_rx,
            cmd_tx.clone(),
            attrs.thread.clone(),
            evt_tx,
            initial_duty,
        ));

        Self {
            name,
            command_tx: cmd_tx,
            watcher_tx,
            event_rx: Some(evt_rx),
            status,
            capabilities: HashThreadCapabilities::default(),
            shutdown,
            thread_handle: Some(handle),
            watcher: Some(watcher),
            _attrs: attrs,
        }
    }

    /// Signal the mining thread to shut down.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = self.command_tx.send(MinerCommand::Shutdown);
    }

    /// Returns the hashrate this thread expects to sustain at `duty`.
    fn expected(peak: HashRate, duty: Ratio) -> HashRate {
        HashRate::from_megahashes(peak.as_megahashes() * f64::from(duty.factor()))
    }

    /// Publishes the thread's active power fraction to the systree.
    fn publish_share(attrs: &ThreadAttributes, duty: Ratio) {
        attrs.write().set(&attrs.power_fraction, power_share(duty));
    }
}

/// Runs the single watcher task that serializes `power_fraction`
/// publication and deduplicated `ExpectedHashRate` notifications.
#[expect(
    clippy::too_many_arguments,
    reason = "internal watcher task receiving each channel directly"
)]
async fn run_watcher(
    name: String,
    mut duty_rx: watch::Receiver<Option<Ratio>>,
    power_tx: watch::Sender<f32>,
    mut cmd_rx: tokio_mpsc::Receiver<WatcherCommand>,
    miner_cmd_tx: mpsc::Sender<MinerCommand>,
    attrs: ThreadAttributes,
    event_tx: tokio_mpsc::Sender<HashThreadEvent>,
    initial_duty: Ratio,
) {
    let mut power_fraction = *power_tx.borrow();
    let mut peak: Option<HashRate> = None;
    let mut last_duty = initial_duty;
    let mut last_declared: Option<HashRate> = None;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    break;
                };
                match cmd {
                    WatcherCommand::SetPowerFraction { fraction, ack } => {
                        power_fraction = fraction;
                        let _ = power_tx.send(fraction);
                        let client = *duty_rx.borrow_and_update();
                        let new_duty = effective_duty(client, power_fraction);
                        if new_duty != last_duty {
                            last_duty = new_duty;
                            CpuHashThread::publish_share(&attrs, new_duty);
                            let _ = miner_cmd_tx.send(MinerCommand::Wake);
                            if let Some(peak_rate) = peak {
                                let rate = CpuHashThread::expected(peak_rate, new_duty);
                                if last_declared != Some(rate)
                                    && event_tx
                                        .send(HashThreadEvent::ExpectedHashRate(rate))
                                        .await
                                        .is_ok()
                                {
                                    last_declared = Some(rate);
                                }
                            }
                        }
                        let _ = ack.send(());
                    }
                    WatcherCommand::Configure { peak: measured, ack } => {
                        peak = Some(measured);
                        let client = *duty_rx.borrow_and_update();
                        let new_duty = effective_duty(client, power_fraction);
                        if new_duty != last_duty {
                            last_duty = new_duty;
                            let _ = miner_cmd_tx.send(MinerCommand::Wake);
                        }
                        CpuHashThread::publish_share(&attrs, new_duty);
                        let rate = CpuHashThread::expected(measured, new_duty);
                        let result = event_tx
                            .send(HashThreadEvent::ExpectedHashRate(rate))
                            .await
                            .map_err(|_| anyhow!("event channel closed"));
                        if result.is_ok() {
                            last_declared = Some(rate);
                        }
                        let _ = ack.send(result);
                    }
                }
            }
            changed = duty_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let client = *duty_rx.borrow_and_update();
                let new_duty = effective_duty(client, power_fraction);
                if new_duty == last_duty {
                    continue;
                }
                last_duty = new_duty;
                debug!(thread = %name, duty = %new_duty, "CPU thread duty changed");
                CpuHashThread::publish_share(&attrs, new_duty);
                let _ = miner_cmd_tx.send(MinerCommand::Wake);
                if let Some(peak_rate) = peak {
                    let rate = CpuHashThread::expected(peak_rate, new_duty);
                    if last_declared != Some(rate) {
                        if event_tx
                            .send(HashThreadEvent::ExpectedHashRate(rate))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        last_declared = Some(rate);
                    }
                }
            }
        }
    }
}

impl Drop for CpuHashThread {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

#[async_trait]
impl HashThread for CpuHashThread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        // Measure this CPU's peak rate, then delegate publication and
        // initial ExpectedHashRate delivery to the watcher task so any
        // target_duty writes that arrived during probing are preserved.
        let peak = tokio::task::spawn_blocking(hasher::probe_peak_hashrate).await?;
        let (ack_tx, ack_rx) = oneshot::channel();
        self.watcher_tx
            .send(WatcherCommand::Configure { peak, ack: ack_tx })
            .await
            .map_err(|_| anyhow!("watcher task stopped"))?;
        ack_rx.await.map_err(|_| anyhow!("watcher task dropped"))?
    }

    async fn set_power_fraction(&mut self, fraction: f32) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.watcher_tx
            .send(WatcherCommand::SetPowerFraction {
                fraction,
                ack: ack_tx,
            })
            .await
            .map_err(|_| anyhow!("watcher task stopped"))?;
        ack_rx.await.map_err(|_| anyhow!("watcher task dropped"))?;
        Ok(())
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(MinerCommand::UpdateTask {
                task: new_task,
                response_tx,
            })
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(MinerCommand::ReplaceTask {
                task: new_task,
                response_tx,
            })
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(MinerCommand::GoIdle { response_tx })
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    fn take_event_receiver(&mut self) -> Option<tokio_mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::config::{Configuration, Location};
    use crate::cpu_miner::DEFAULT_DUTY;
    use crate::systree::{MemberStatus, Tree};

    /// A CPU thread in a tree over the daemon's own layers, and a
    /// handle on what it reports.
    struct Fixture {
        configuration: Arc<Configuration>,
        tree: Arc<Tree>,
        thread: CpuHashThread,
        reports: ThreadAttributes,
    }

    impl Fixture {
        fn new() -> Self {
            let configuration =
                Configuration::load(Location::Defaults).expect("defaults need no file");
            let tree = Tree::new(configuration.clone());
            let attrs = CpuThreadAttributes::attach(&tree.root().child("threads").child("0"));
            let reports = attrs.thread.clone();
            Self {
                configuration,
                tree,
                thread: CpuHashThread::new("test".into(), attrs, 0),
                reports,
            }
        }

        /// Writes the duty as a client's PUT does.
        fn put_duty(&self, percent: Value) {
            let selector = "/threads/0/target_duty_percent"
                .parse()
                .expect("a valid selector");
            self.configuration
                .store(&self.tree, vec![(selector, percent)])
                .expect("a duty in range");
        }

        /// Waits for the thread to report a share of full power.
        async fn reported_share(&self, share: f32) {
            let mut reported = self.reports.power_fraction.subscribe();
            let waited = tokio::time::timeout(
                Duration::from_secs(5),
                reported.wait_for(|reported| (reported - share).abs() < 1e-6),
            )
            .await;
            assert!(
                waited.is_ok(),
                "reports {} where {share} was expected",
                self.reports.power_fraction.get()
            );
        }
    }

    #[tokio::test]
    async fn the_thread_reports_the_share_the_scheduler_gives_it() {
        let mut fixture = Fixture::new();

        // Default 50% duty reports 0.5 of full 100% duty.
        assert_eq!(fixture.reports.power_fraction.get(), 0.5);
        assert_eq!(fixture.reports.power_ceiling.get(), 1.0);

        // Scaling the 50% default duty by 0.5 gives 25% duty (0.25).
        fixture.thread.set_power_fraction(0.5).await.unwrap();
        assert_eq!(fixture.reports.power_fraction.get(), 0.25);
    }

    #[tokio::test]
    async fn a_client_duty_reports_its_share_of_full_duty() {
        let mut fixture = Fixture::new();
        fixture.thread.set_power_fraction(1.0).await.unwrap();
        fixture.thread.configure().await.unwrap();

        fixture.put_duty(json!(DEFAULT_DUTY.percent() / 2.0));
        fixture.reported_share(0.25).await;

        fixture.put_duty(json!(100));
        fixture.reported_share(1.0).await;

        fixture.put_duty(json!(0));
        fixture.reported_share(0.0).await;
    }

    #[tokio::test]
    async fn the_share_does_not_pass_the_ceiling_at_the_widest_duty() {
        let mut fixture = Fixture::new();
        fixture.thread.configure().await.unwrap();

        fixture.put_duty(json!(100));
        fixture.reported_share(1.0).await;

        let reports = &fixture.reports;
        assert_eq!(reports.power_ceiling.get(), 1.0);
        assert!(reports.power_fraction.get() <= reports.power_ceiling.get());
    }

    #[tokio::test]
    async fn deduplicates_expected_hashrate_when_effective_duty_is_unchanged() {
        let mut fixture = Fixture::new();
        let mut events = fixture.thread.take_event_receiver().unwrap();
        fixture.put_duty(json!(80));
        fixture.reported_share(0.8).await;

        fixture.thread.configure().await.unwrap();
        let Some(HashThreadEvent::ExpectedHashRate(first)) = events.recv().await else {
            panic!("expected initial ExpectedHashRate");
        };
        assert!(first > HashRate::default());

        // Client duty stands over the scheduler's power fraction, so
        // changing power_fraction does not change effective duty and
        // must not emit duplicate ExpectedHashRate events.
        fixture.thread.set_power_fraction(0.5).await.unwrap();
        fixture.thread.set_power_fraction(0.25).await.unwrap();
        assert!(
            events.try_recv().is_err(),
            "unchanged effective duty must not emit duplicate ExpectedHashRate"
        );

        // Writing the same client duty again also emits nothing.
        fixture.put_duty(json!(80));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());

        // Changing to a different client duty emits one updated event.
        fixture.put_duty(json!(40));
        let Some(HashThreadEvent::ExpectedHashRate(halved)) =
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .expect("should emit updated hashrate")
        else {
            panic!("expected ExpectedHashRate");
        };
        assert!(halved < first);
    }

    #[tokio::test]
    async fn duty_written_during_configure_is_not_missed() {
        let mut fixture = Fixture::new();
        let mut events = fixture.thread.take_event_receiver().unwrap();
        let config = Arc::clone(&fixture.configuration);
        let tree = Arc::clone(&fixture.tree);

        // Write target_duty concurrently while configure() is probing
        // the peak hashrate (~300 ms).
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let selector = "/threads/0/target_duty_percent"
                .parse()
                .expect("a valid selector");
            config
                .store(&tree, vec![(selector, json!(20))])
                .expect("a duty in range");
        });

        fixture.thread.configure().await.unwrap();
        writer.await.unwrap();

        // The thread must reflect the 20% duty (0.2) without missing
        // it.
        fixture.reported_share(0.2).await;
        let mut last = None;
        while let Ok(HashThreadEvent::ExpectedHashRate(rate)) = events.try_recv() {
            last = Some(rate);
        }
        assert!(last.is_some());
    }

    #[tokio::test]
    async fn drop_joins_thread_and_marks_status_absent() {
        let fixture = Fixture::new();
        let reports = fixture.reports.clone();
        assert_eq!(reports.status.get(), MemberStatus::Present);

        drop(fixture);

        assert_eq!(reports.status.get(), MemberStatus::Absent);
        assert_eq!(reports.hashrate.get(), HashRate::default());
    }
}
