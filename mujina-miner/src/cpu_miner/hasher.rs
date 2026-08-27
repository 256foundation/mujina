//! CPU mining loop.
//!
//! Runs in a dedicated `std::thread` to avoid blocking the Tokio runtime.
//! Implements duty cycling for CPU utilization control.
//!
//! # Performance
//!
//! This implementation prioritizes readability over performance. It achieves
//! ~5 MH/s per thread, which is sufficient for testing and development but
//! leaves significant performance on the table. Potential optimizations:
//!
//! - **Midstate caching**: Precompute SHA-256 state after the first 64 bytes
//!   of the header (which don't change between nonces), saving ~50% of hash
//!   work. This alone can double throughput.
//!
//! - **SIMD multi-buffer hashing**: Process 4-8 nonces in parallel using
//!   AVX2/AVX-512 intrinsics. This abandons SHA-NI (which is single-stream)
//!   in favor of wider SIMD registers, potentially achieving 2-4x throughput.
//!
//! Production CPU miners like cpuminer-opt use these techniques to achieve
//! 10-20+ MH/s per thread on modern hardware.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, TryRecvError},
};
use std::time::{Duration, Instant};

use anyhow::Result;
use bitcoin::block::Header as BlockHeader;
use bitcoin::hashes::Hash;
use tokio::sync::watch;

use super::attributes::DEFAULT_DUTY;
use crate::{
    asic::hash_thread::{HashTask, HashThreadStatus, Share, ThreadAttributes},
    job_source::MerkleRootKind,
    tracing::prelude::*,
    types::{HashRate, Ratio},
};

/// Commands sent to the mining thread.
#[derive(Debug)]
pub enum MinerCommand {
    /// Update task (old shares still valid).
    UpdateTask {
        task: HashTask,
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Replace task (old shares invalid).
    ReplaceTask {
        task: HashTask,
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Go idle (stop hashing).
    GoIdle {
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Shutdown the thread.
    Shutdown,
}

struct LoopConfig {
    start_nonce: u32,
    cycle: Duration,
    ntime_tick: Duration,
}

struct LoopState {
    current_task: Option<HashTask>,
    cached_merkle_root: Option<bitcoin::TxMerkleNode>,
    start_nonce: u32,
    nonce: u32,
    last_ntime_tick: Instant,
    shares_found: u64,
}

impl LoopState {
    fn new(start_nonce: u32) -> Self {
        Self {
            current_task: None,
            cached_merkle_root: None,
            start_nonce,
            nonce: start_nonce,
            last_ntime_tick: Instant::now(),
            shares_found: 0,
        }
    }

    /// Apply a command, returning `false` on shutdown.
    fn apply_command(&mut self, cmd: MinerCommand, status: &Arc<RwLock<HashThreadStatus>>) -> bool {
        match cmd {
            MinerCommand::UpdateTask { task, response_tx }
            | MinerCommand::ReplaceTask { task, response_tx } => {
                self.cached_merkle_root = compute_merkle_root(&task);
                let old = self.current_task.replace(task);
                self.nonce = self.start_nonce;
                self.last_ntime_tick = Instant::now();
                update_status(status, true, self.shares_found);
                let _ = response_tx.send(Ok(old));
                true
            }
            MinerCommand::GoIdle { response_tx } => {
                self.cached_merkle_root = None;
                let old = self.current_task.take();
                update_status(status, false, self.shares_found);
                let _ = response_tx.send(Ok(old));
                true
            }
            MinerCommand::Shutdown => false,
        }
    }
}

/// Run the CPU mining loop.
///
/// This function runs in a dedicated `std::thread`. It receives commands
/// via an `mpsc` channel and hashes using the current task.
///
/// # Arguments
///
/// * `thread_name` - Name for logging
/// * `cmd_rx` - Channel for receiving commands
/// * `status` - Shared status for queries
/// * `duty` - The share of each second to spend hashing, read afresh
///   each cycle so a client's change takes effect at once
/// * `attrs` - The thread's attributes, where it publishes its rate
/// * `start_nonce` - Initial nonce value for each new task
/// * `shutdown` - Atomic flag for graceful shutdown
pub fn run_mining_loop(
    thread_name: String,
    cmd_rx: mpsc::Receiver<MinerCommand>,
    status: Arc<RwLock<HashThreadStatus>>,
    duty: watch::Receiver<Option<Ratio>>,
    attrs: ThreadAttributes,
    start_nonce: u32,
    shutdown: Arc<AtomicBool>,
) {
    let config = LoopConfig {
        start_nonce,
        cycle: Duration::from_secs(1),
        ntime_tick: Duration::from_secs(1),
    };
    run_mining_loop_with_config(thread_name, cmd_rx, status, duty, attrs, config, shutdown);
}

fn run_mining_loop_with_config(
    thread_name: String,
    cmd_rx: mpsc::Receiver<MinerCommand>,
    status: Arc<RwLock<HashThreadStatus>>,
    mut duty: watch::Receiver<Option<Ratio>>,
    attrs: ThreadAttributes,
    config: LoopConfig,
    shutdown: Arc<AtomicBool>,
) {
    let mut state = LoopState::new(config.start_nonce);
    let mut hashes_computed: u64 = 0;
    let mut last_hashrate_update = Instant::now();

    'outer: loop {
        // Check shutdown flag
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Process any pending commands
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if !state.apply_command(cmd, &status) {
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        // Mine if we have a task
        if state.current_task.is_some() {
            let cycle_start = Instant::now();
            let work = working_span(*duty.borrow_and_update(), config.cycle);

            // Hash for the working span, checking the time once per
            // 10000 hashes
            loop {
                // Check elapsed time and other conditions every 10000 hashes
                if hashes_computed.is_multiple_of(10000) {
                    if cycle_start.elapsed() >= work {
                        break;
                    }
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                }

                // Check for high-priority commands periodically (every 1000 hashes)
                if hashes_computed.is_multiple_of(1000)
                    && let Ok(cmd) = cmd_rx.try_recv()
                {
                    if !state.apply_command(cmd, &status) {
                        return;
                    }
                    continue 'outer;
                }

                // Try this nonce
                if let (Some(task), Some(merkle_root)) =
                    (&state.current_task, state.cached_merkle_root)
                    && let Some(share) = try_nonce(task, merkle_root, state.nonce)
                {
                    state.shares_found += 1;
                    debug!(
                        thread = %thread_name,
                        nonce = %format!("{:#010x}", share.nonce),
                        "Share found"
                    );
                    // Send share via blocking send (we're in std::thread)
                    let _ = task.share_tx.blocking_send(share);
                }

                state.nonce = state.nonce.wrapping_add(1);
                hashes_computed += 1;
            }

            // Sleep for remainder of cycle (utilization control)
            let rest = config.cycle.saturating_sub(cycle_start.elapsed());
            if !rest.is_zero() {
                std::thread::sleep(rest);
            }

            // Roll ntime every second
            if state.last_ntime_tick.elapsed() >= config.ntime_tick {
                if let Some(ref mut task) = state.current_task {
                    task.ntime += 1;
                }
                state.last_ntime_tick = Instant::now();
            }

            // Update hashrate periodically
            if last_hashrate_update.elapsed() >= Duration::from_secs(5) {
                let elapsed_secs = last_hashrate_update.elapsed().as_secs_f64();
                let hashes_per_sec = (hashes_computed as f64 / elapsed_secs) as u64;
                let hashrate = HashRate(hashes_per_sec);

                trace!(
                    thread = %thread_name,
                    hashrate = %hashrate,
                    shares = state.shares_found,
                    "CPU miner stats"
                );

                {
                    let mut s = status.write().unwrap();
                    s.hashrate = hashrate;
                    s.chip_shares_found = state.shares_found;
                }
                attrs.write().set(&attrs.hashrate, hashrate);

                hashes_computed = 0;
                last_hashrate_update = Instant::now();
            }
        } else {
            // Idle - sleep briefly to avoid busy-waiting
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Returns how long of a cycle to spend hashing.
///
/// An unset duty means the daemon decides, which is
/// [`DEFAULT_DUTY`].
fn working_span(duty: Option<Ratio>, cycle: Duration) -> Duration {
    cycle.mul_f32(duty.unwrap_or(DEFAULT_DUTY).factor())
}

/// Measure this CPU's peak single-thread hashrate.
///
/// Hashes a synthetic header flat-out for a fixed window and returns the
/// observed rate. Used at startup to scale the thread's expected hashrate
/// to the actual hardware, since CPUs vary too much for a fixed constant.
/// Runs the same double-SHA path as mining, so the number is honest.
pub fn probe_peak_hashrate() -> HashRate {
    probe_peak_hashrate_for(Duration::from_millis(300))
}

fn probe_peak_hashrate_for(window: Duration) -> HashRate {
    let mut header = BlockHeader {
        version: bitcoin::block::Version::from_consensus(0x20000000),
        prev_blockhash: bitcoin::BlockHash::all_zeros(),
        merkle_root: bitcoin::TxMerkleNode::all_zeros(),
        time: 0,
        bits: bitcoin::pow::CompactTarget::from_consensus(0x1d00ffff),
        nonce: 0,
    };

    let start = Instant::now();
    let mut hashes: u64 = 0;
    loop {
        // Amortize the clock read across many hashes.
        if hashes.is_multiple_of(10_000) && start.elapsed() >= window {
            break;
        }
        header.nonce = header.nonce.wrapping_add(1);
        std::hint::black_box(header.block_hash());
        hashes += 1;
    }

    let elapsed = start.elapsed().as_secs_f64();
    HashRate((hashes as f64 / elapsed) as u64)
}

/// Compute merkle root for a task (called once when task is assigned).
fn compute_merkle_root(task: &HashTask) -> Option<bitcoin::TxMerkleNode> {
    let template = task.template.as_ref();
    match &template.merkle_root {
        MerkleRootKind::Fixed(mr) => Some(*mr),
        MerkleRootKind::Computed(_) => {
            let extranonce = task.extranonce.as_ref()?;
            template.compute_merkle_root(extranonce).ok()
        }
    }
}

/// Try a single nonce and return a share if it meets the task's share target.
fn try_nonce(task: &HashTask, merkle_root: bitcoin::TxMerkleNode, nonce: u32) -> Option<Share> {
    let template = task.template.as_ref();

    // Build block header and compute double-SHA256
    let header = BlockHeader {
        version: template.version.base(),
        prev_blockhash: template.prev_blockhash,
        merkle_root,
        time: task.ntime,
        bits: template.bits,
        nonce,
    };
    let hash = header.block_hash();

    if task.share_target.is_met_by(hash) {
        Some(Share {
            nonce,
            hash,
            version: template.version.base(),
            ntime: task.ntime,
            extranonce: task.extranonce,
            expected_work: task.share_target.to_work(),
        })
    } else {
        None
    }
}

/// Update shared status.
fn update_status(status: &Arc<RwLock<HashThreadStatus>>, is_active: bool, shares_found: u64) {
    let mut s = status.write().unwrap();
    s.is_active = is_active;
    s.chip_shares_found = shares_found;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Configuration, Location};
    use crate::cpu_miner::{CpuThreadAttributes, DEFAULT_DUTY};
    use crate::job_source::{GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate};
    use crate::systree::{Tree, WriteError};
    use bitcoin::hashes::Hash;
    use bitcoin::pow::Target;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tokio::sync::mpsc as tokio_mpsc;

    /// The cycle the tests measure a working span in.
    const CYCLE: Duration = Duration::from_secs(1);

    /// A CPU thread's attributes in a tree over the daemon's own
    /// layers.
    struct Thread {
        configuration: Arc<Configuration>,
        tree: Arc<Tree>,
        attrs: CpuThreadAttributes,
    }

    impl Thread {
        fn attach() -> Self {
            let configuration =
                Configuration::load(Location::Defaults).expect("defaults need no file");
            let tree = Tree::new(configuration.clone());
            let attrs = CpuThreadAttributes::attach(&tree.root().child("threads").child("0"));
            Self {
                configuration,
                tree,
                attrs,
            }
        }

        /// Writes the duty as a client's PUT does.
        fn put_duty(&self, percent: Value) -> Result<(), Vec<WriteError>> {
            let selector = "/threads/0/target_duty_percent"
                .parse()
                .expect("a valid selector");
            self.configuration
                .store(&self.tree, vec![(selector, percent)])
        }

        /// How much of each cycle the mining loop spends hashing.
        fn working_span(&self) -> Duration {
            working_span(self.attrs.target_duty.get(), CYCLE)
        }
    }

    /// Create a test task with a very easy target (high difficulty threshold).
    fn make_test_task() -> HashTask {
        // Use a very easy target so we find shares quickly
        // Target with leading zeros removed = easy to meet
        let easy_target = Target::from_be_bytes([
            0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ]);

        let template = Arc::new(JobTemplate {
            id: "test-job".into(),
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            version: VersionTemplate::new(
                bitcoin::block::Version::from_consensus(0x20000000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: bitcoin::pow::CompactTarget::from_consensus(0x1d00ffff),
            share_target: easy_target,
            time: 1234567890,
            merkle_root: MerkleRootKind::Fixed(bitcoin::TxMerkleNode::all_zeros()),
        });

        let (share_tx, _share_rx) = tokio_mpsc::channel(100);

        HashTask {
            template,
            extranonce_range: None,
            extranonce: None,
            share_target: easy_target,
            ntime: 1234567890,
            share_tx,
        }
    }

    #[test]
    fn probe_measures_a_positive_rate() {
        let rate = probe_peak_hashrate_for(Duration::from_millis(20));
        assert!(!rate.is_zero(), "probe should observe some hashing");
    }

    #[test]
    fn test_try_nonce_finds_easy_shares() {
        let task = make_test_task();
        let merkle_root = compute_merkle_root(&task).unwrap();

        // With such an easy target, we should find a share within a few attempts
        let mut found = false;
        for nonce in 0..1000 {
            if try_nonce(&task, merkle_root, nonce).is_some() {
                found = true;
                break;
            }
        }

        assert!(found, "Should find a share with easy target");
    }

    #[test]
    fn test_try_nonce_returns_correct_share_fields() {
        let task = make_test_task();
        let merkle_root = compute_merkle_root(&task).unwrap();

        // Find a valid share
        let share = (0..10000)
            .find_map(|nonce| try_nonce(&task, merkle_root, nonce))
            .expect("Should find a share");

        // Verify share fields match task
        assert_eq!(share.ntime, task.ntime);
        assert_eq!(share.version, task.template.version.base());
        assert!(task.share_target.is_met_by(share.hash));
    }

    fn make_block_881423_task(
        version: VersionTemplate,
        share_target: Target,
        share_tx: tokio_mpsc::Sender<Share>,
    ) -> HashTask {
        use crate::job_source::{ExtranonceRange, MerkleRootTemplate, test_blocks::block_881423};

        // Use block 881423 test data (same as dummy source). The hasher reads
        // only the task's extranonce, so the template's range is the full slot.
        let extranonce = block_881423::EXTRANONCE;
        let extranonce_range = ExtranonceRange::full(extranonce.width()).unwrap();

        let template = Arc::new(JobTemplate {
            id: "block-881423".into(),
            prev_blockhash: *block_881423::PREV_BLOCKHASH,
            version,
            bits: *block_881423::BITS,
            share_target,
            time: block_881423::TIME,
            merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
                coinbase_prefix: block_881423::coinbase_prefix_bytes().to_vec(),
                extranonce_prefix: block_881423::extranonce_prefix_bytes().to_vec(),
                extranonce_range,
                coinbase_suffix: block_881423::coinbase_suffix_bytes().to_vec(),
                merkle_branches: block_881423::MERKLE_BRANCHES.clone(),
            }),
        });

        HashTask {
            template,
            extranonce_range: None,
            extranonce: Some(extranonce),
            share_target,
            ntime: block_881423::TIME,
            share_tx,
        }
    }

    #[test]
    fn test_try_nonce_with_computed_merkle_root() {
        use crate::job_source::test_blocks::block_881423;

        // Use an easy target for quick testing
        let easy_target = Target::from_be_bytes([
            0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ]);

        let v = block_881423::VERSION.to_consensus() as u32;
        let base_cleaned = (v & !0x1fff_e000) as i32;
        let version = VersionTemplate::new(
            bitcoin::block::Version::from_consensus(base_cleaned),
            GeneralPurposeBits::full(),
        )
        .unwrap();

        let (share_tx, _share_rx) = tokio_mpsc::channel(100);
        let task = make_block_881423_task(version, easy_target, share_tx);

        // With computed merkle root and easy target, we should find shares
        let merkle_root = compute_merkle_root(&task).unwrap();
        let mut found = false;
        for nonce in 0..10000 {
            if try_nonce(&task, merkle_root, nonce).is_some() {
                found = true;
                break;
            }
        }

        assert!(found, "Should find a share with computed merkle root");
    }

    struct TestLoop {
        cmd_tx: mpsc::Sender<MinerCommand>,
        _duty_tx: watch::Sender<Option<Ratio>>,
        shutdown: Arc<AtomicBool>,
        handle: std::thread::JoinHandle<()>,
    }

    impl TestLoop {
        fn spawn(name: &str, duty: Ratio, config: LoopConfig) -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (duty_tx, duty_rx) = watch::channel(Some(duty));
            let tree = crate::systree::Tree::new(Arc::new(crate::systree::Unconfigured));
            let attrs = ThreadAttributes::attach(&tree.root());
            let status = Arc::new(RwLock::new(HashThreadStatus::default()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_clone = Arc::clone(&shutdown);
            let thread_name = name.to_string();

            let handle = std::thread::spawn(move || {
                run_mining_loop_with_config(
                    thread_name,
                    cmd_rx,
                    status,
                    duty_rx,
                    attrs,
                    config,
                    shutdown_clone,
                );
            });

            Self {
                cmd_tx,
                _duty_tx: duty_tx,
                shutdown,
                handle,
            }
        }

        fn replace_task(&self, task: HashTask) {
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(MinerCommand::ReplaceTask { task, response_tx })
                .unwrap();
            let _ = response_rx.blocking_recv().unwrap().unwrap();
        }

        fn update_task(&self, task: HashTask) {
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            self.cmd_tx
                .send(MinerCommand::UpdateTask { task, response_tx })
                .unwrap();
            let _ = response_rx.blocking_recv().unwrap().unwrap();
        }

        fn shutdown(self) {
            self.shutdown.store(true, Ordering::Relaxed);
            let _ = self.cmd_tx.send(MinerCommand::Shutdown);
            self.handle.join().unwrap();
        }
    }

    #[test]
    fn mid_cycle_replace_task_keeps_initial_ntime() {
        let miner = TestLoop::spawn(
            "test-mid-cycle",
            Ratio::from_percent(100.0),
            LoopConfig {
                start_nonce: 0,
                cycle: Duration::from_millis(500),
                ntime_tick: Duration::from_millis(50),
            },
        );

        let mut task1 = make_test_task();
        task1.share_target = Target::from_be_bytes([0u8; 32]);
        miner.replace_task(task1);

        // Let more than ntime_tick elapse while hashing inside the 500 ms cycle.
        std::thread::sleep(Duration::from_millis(80));

        let (share_tx, mut share_rx) = tokio_mpsc::channel(16);
        let mut task2 = make_test_task();
        task2.ntime = 2_000_000_000;
        task2.share_tx = share_tx;
        miner.replace_task(task2);

        let share = share_rx.blocking_recv().expect("should emit a share");
        drop(share_rx);
        miner.shutdown();

        assert_eq!(share.ntime, 2_000_000_000);
    }

    #[test]
    fn task_after_idle_does_not_roll_ntime_on_first_cycle() {
        let miner = TestLoop::spawn(
            "test-after-idle",
            Ratio::from_percent(100.0),
            LoopConfig {
                start_nonce: 0,
                cycle: Duration::from_millis(20),
                ntime_tick: Duration::from_millis(300),
            },
        );

        // Stay idle past ntime_tick before assigning the first task.
        std::thread::sleep(Duration::from_millis(350));

        let (share_tx, mut share_rx) = tokio_mpsc::channel(64);
        let mut task = make_test_task();
        task.ntime = 1_900_000_000;
        task.share_tx = share_tx;
        miner.update_task(task);

        // Drain shares across multiple 20 ms cycles while remaining well under
        // the 300 ms tick.
        let started = Instant::now();
        let mut seen = 0usize;
        while started.elapsed() < Duration::from_millis(60) {
            let share = share_rx.blocking_recv().expect("should emit a share");
            assert_eq!(
                share.ntime, 1_900_000_000,
                "ntime rolled before ntime_tick elapsed"
            );
            seen += 1;
        }
        drop(share_rx);
        miner.shutdown();

        assert!(seen > 0, "should emit shares");
    }

    #[test]
    fn start_nonce_rediscovers_block_881423() {
        use crate::job_source::test_blocks::block_881423;

        let miner = TestLoop::spawn(
            "test-start-nonce",
            Ratio::from_percent(100.0),
            LoopConfig {
                start_nonce: block_881423::NONCE - 16,
                cycle: Duration::from_secs(1),
                ntime_tick: Duration::from_secs(1),
            },
        );

        let (share_tx, mut share_rx) = tokio_mpsc::channel(4);
        let version =
            VersionTemplate::new(*block_881423::VERSION, GeneralPurposeBits::none()).unwrap();
        let task =
            make_block_881423_task(version, Target::from_compact(*block_881423::BITS), share_tx);
        miner.replace_task(task);

        let share = share_rx.blocking_recv().expect("should find block 881423");
        drop(share_rx);
        miner.shutdown();

        assert_eq!(share.nonce, block_881423::NONCE);
        assert_eq!(share.ntime, block_881423::TIME);
        assert_eq!(share.version, *block_881423::VERSION);
        assert_eq!(share.hash, *block_881423::BLOCK_HASH);
    }

    #[test]
    fn a_client_duty_sets_the_working_span() {
        let thread = Thread::attach();

        thread.put_duty(json!(25)).expect("a duty in range");
        assert_eq!(thread.working_span(), CYCLE / 4);

        thread.put_duty(json!(100)).expect("a duty in range");
        assert_eq!(thread.working_span(), CYCLE);
    }

    #[test]
    fn an_unset_duty_works_as_the_default_duty() {
        let unset = Thread::attach();
        let default = Thread::attach();
        default
            .put_duty(json!(DEFAULT_DUTY.percent()))
            .expect("a duty in range");

        assert_eq!(unset.working_span(), default.working_span());
        assert!(
            unset.working_span() < CYCLE,
            "an unset duty hashes flat out"
        );
    }

    #[test]
    fn a_duty_outside_one_to_a_hundred_percent_is_refused() {
        let thread = Thread::attach();

        for percent in [json!(0), json!(0.5), json!(100.5), json!(-25)] {
            assert!(
                thread.put_duty(percent.clone()).is_err(),
                "{percent} was taken"
            );
        }
        assert_eq!(thread.attrs.target_duty.get(), None);

        thread.put_duty(json!(1)).expect("the narrowest duty");
        thread.put_duty(json!(100)).expect("the widest duty");
    }
}
