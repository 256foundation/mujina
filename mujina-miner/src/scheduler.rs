//! The scheduler module manages the distribution of mining jobs to hash boards
//! and ASIC chips.
//!
//! # Share Filtering (Three-Layer Architecture)
//!
//! Share filtering happens at three independent levels:
//!
//! **Layer 1 - Chip TicketMask (hardware pre-filter):**
//! - Configured by thread during initialization
//! - Chip only reports nonces meeting this threshold
//! - Set for frequent health signals (~1/sec at current hashrate)
//!
//! **Layer 2 - HashTask.share_target (scheduler target, per-thread):**
//! - Computed per thread from that thread's hashrate
//! - Clamps source difficulty between a measurement floor (1
//!   share/sec) and a flood ceiling (10 shares/sec)
//! - Feeds per-thread hashrate estimators with frequent samples
//! - Decoupled from pool difficulty so measurement works even
//!   when pool difficulty is very high
//!
//! **Layer 3 - JobTemplate.share_target (scheduler-to-source filter):**
//! - Set by pool via Stratum mining.set_difficulty
//! - Scheduler validates before forwarding to source
//! - Only pool-worthy shares submitted
//!
//! The scheduler receives shares meeting HashTask.share_target, uses them for
//! statistics and monitoring, then filters again before pool submission. This
//! provides accurate per-thread metrics while controlling network traffic.
//!
//! This is a work-in-progress. It's currently the main and initial place where
//! functionality is added, after which the functionality is refactored out to
//! where it belongs.

use slotmap::SlotMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{StreamExt, StreamMap};
use tokio_util::sync::CancellationToken;

use crate::api::commands::SchedulerCommand;
use crate::api_client::types::{MinerTelemetry, SourceTelemetry};
use crate::asic::hash_thread::{HashTask, HashThread, HashThreadEvent, Share};
use crate::job_source::{
    JobTemplate, MerkleRootKind, Share as SourceShare, SourceCommand, SourceEvent,
};
use crate::systree::{Cursor, Setting, in_range};
use crate::tracing::prelude::*;
use crate::types::{
    AlarmStatus, DebouncedAlarm, Difficulty, HashRate, HashrateEstimator, ShareRate, Target,
    expected_time_to_share_from_target,
};

/// Unique identifier for a job source, assigned by the scheduler.
type SourceId = slotmap::DefaultKey;

/// Unique identifier for a hash thread, assigned by the scheduler.
type ThreadId = slotmap::DefaultKey;

/// Unique identifier for a task, assigned by the scheduler.
type TaskId = slotmap::DefaultKey;

// StreamMap type aliases for cleaner function signatures.
// These are kept as locals in run() rather than struct fields to avoid
// borrow conflicts with tokio::select!.
type SourceEventStream = StreamMap<SourceId, ReceiverStream<SourceEvent>>;
type ThreadEventStream = StreamMap<ThreadId, ReceiverStream<HashThreadEvent>>;
type ShareStream = StreamMap<TaskId, ReceiverStream<Share>>;

/// Window duration for per-thread hashrate estimation.
const HASHRATE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Relative change in a thread's declared expected hashrate that resets
/// its target-sizing estimator so `share_target` adapts immediately
/// rather than waiting out [`HASHRATE_WINDOW`].
const EXPECTED_SHIFT_THRESHOLD: f64 = 0.25;

/// Fallback timeout for the startup gate, armed when the enumeration-complete
/// signal arrives. Keeps a board that never reports its hashrate from blocking
/// the first source broadcast forever.
const STARTUP_GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-thread measurement floor: minimum share rate for hashrate
/// estimation (1 share/sec).
///
/// When pool difficulty is high relative to a thread's hashrate,
/// shares arrive too infrequently for the estimator to settle. The
/// scheduler overrides with an easier target so each thread produces
/// at least this many samples per second.
const MEASUREMENT_SHARE_RATE: ShareRate = ShareRate::from_interval(Duration::from_secs(1));

/// Per-thread flood ceiling: maximum share rate to bound scheduler
/// processing and network traffic to the source (10 shares/sec).
///
/// This is deliberately much higher than a typical pool's target
/// share rate (~0.3/sec for ckpool). Capping closer to the pool's
/// target would mask the natural share flood that vardiff algorithms
/// use to raise difficulty---the pool would see a well-behaved rate
/// and never adjust. At 10/sec the pool sees a ~33x overshoot,
/// giving vardiff a clear signal to converge quickly.
const FLOOD_CAP_RATE: ShareRate = ShareRate::from_interval(Duration::from_millis(100));

/// Scheduler-side bookkeeping for an active task.
///
/// Each HashTask sent to a thread has a corresponding TaskEntry in the
/// scheduler. When a share arrives on the task's channel, this provides
/// routing: which source to submit to and the job template for validation.
#[derive(Debug)]
struct TaskEntry {
    /// Source that provided this job
    source_id: SourceId,

    /// Job template (shared with the HashTask sent to thread)
    template: Arc<JobTemplate>,

    /// Thread this task was assigned to
    thread_id: ThreadId,
}

/// Registration message for adding a job source to the scheduler.
///
/// The daemon creates sources and sends this message to register them.
/// The scheduler inserts the source into its SlotMap and begins listening
/// for events.
pub struct SourceRegistration {
    /// Source name for logging
    pub name: String,

    /// Connection URL for this source (e.g. "stratum+tcp://pool:3333").
    pub url: Option<String>,

    /// Event receiver for this source (UpdateJob, ReplaceJob, ClearJobs)
    pub event_rx: mpsc::Receiver<SourceEvent>,

    /// Command sender for this source (SubmitShare, etc.)
    pub command_tx: mpsc::Sender<SourceCommand>,
}

/// Item the backplane sends to the scheduler on the thread-registration channel.
pub enum ThreadRegistration {
    /// A new hash thread to schedule.
    Thread(Box<dyn HashThread>),

    /// Initial enumeration across all transports is complete.
    ///
    /// Sent once, after every starting thread, so the scheduler knows its
    /// initial board set is fully registered.
    InitialEnumerationComplete,
}

/// Internal scheduler tracking for a registered source.
#[derive(Debug)]
struct SourceEntry {
    /// Source name for logging
    name: String,

    /// Connection URL for this source.
    url: Option<String>,

    /// Command channel for sending to this source
    command_tx: mpsc::Sender<SourceCommand>,

    /// Last job received from this source (for assigning to newly-arriving threads)
    last_job: Option<Arc<JobTemplate>>,

    /// Debounced alarm for high-difficulty warnings.
    difficulty_alarm: DebouncedAlarm,

    /// Eligible threads left idle because the last job's extranonce space
    /// was too small to cover all of them.
    idle_threads: usize,
}

/// Whether to update alongside existing work or replace it.
#[derive(Debug)]
enum AssignMode {
    /// Add new task alongside existing (UpdateJob behavior)
    Update,
    /// Invalidate old tasks, replace current work (ReplaceJob behavior)
    Replace,
}

/// Scheduler-side bookkeeping for a hash thread.
struct ThreadEntry {
    thread: Box<dyn HashThread>,
    hashrate: HashrateEstimator,

    /// Estimator used to size `HashTask.share_target`.
    ///
    /// Reset when `expected` shifts substantially so share difficulty
    /// adapts immediately without disturbing `hashrate` telemetry.
    target_hashrate: HashrateEstimator,

    /// Hashrate the thread declared via `ExpectedHashRate`, `None` until its
    /// first report.
    expected: Option<HashRate>,
}

impl ThreadEntry {
    fn new(thread: Box<dyn HashThread>) -> Self {
        Self {
            thread,
            hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            expected: None,
        }
    }

    fn record_work(&mut self, work: crate::types::Work) {
        self.hashrate.record(work);
        self.target_hashrate.record(work);
    }

    /// Updates the thread's declared expected hashrate and returns
    /// whether this was the thread's first report.
    fn update_expected(&mut self, rate: HashRate) -> bool {
        let first_report = self.expected.is_none();
        if let Some(previous) = self.expected
            && expected_shifted_substantially(previous, rate)
        {
            self.target_hashrate = HashrateEstimator::new(HASHRATE_WINDOW);
        }
        self.expected = Some(rate);
        first_report
    }

    /// Returns the hashrate used to compute `HashTask.share_target`
    /// for this thread.
    fn sizing_hashrate(&mut self) -> HashRate {
        self.target_hashrate
            .settled_hashrate()
            .or(self.expected)
            .unwrap_or_default()
    }
}

/// Returns whether `next` shifted from `previous` by more than
/// [`EXPECTED_SHIFT_THRESHOLD`] or transitioned to or from zero.
fn expected_shifted_substantially(previous: HashRate, next: HashRate) -> bool {
    let prev = previous.as_megahashes();
    let curr = next.as_megahashes();
    if prev == 0.0 || curr == 0.0 {
        return prev != curr;
    }
    (curr - prev).abs() / prev > EXPECTED_SHIFT_THRESHOLD
}

/// Core scheduler state.
///
/// StreamMaps are kept separate (in `run()`) to avoid borrow conflicts with
/// `tokio::select!`. This struct holds the business state that methods operate
/// on.
struct Scheduler {
    /// Source storage and command channels
    sources: SlotMap<SourceId, SourceEntry>,

    /// Thread storage
    threads: SlotMap<ThreadId, ThreadEntry>,

    /// Task bookkeeping (maps tasks to sources/threads)
    tasks: SlotMap<TaskId, TaskEntry>,

    /// Mining statistics
    stats: MiningStats,

    /// Track thread count for disconnect detection
    last_thread_count: usize,

    /// Holds the first source broadcast until startup enumeration completes
    startup_gate: StartupGate,

    /// The share of full power the miner runs at, allocated to
    /// all threads alike.
    power_fraction: f32,

    /// Mining paused
    paused: bool,
}

impl Scheduler {
    fn new() -> Self {
        Self {
            sources: SlotMap::new(),
            threads: SlotMap::new(),
            tasks: SlotMap::new(),
            stats: MiningStats::default(),
            last_thread_count: 0,
            power_fraction: 1.0,
            startup_gate: StartupGate::new(),
            paused: false,
        }
    }

    /// Aggregate measured hashrate from per-thread estimators.
    ///
    /// Returns the truth: zero if no shares have been recorded yet.
    fn measured_hashrate(&mut self) -> HashRate {
        self.threads
            .values_mut()
            .map(|entry| entry.hashrate.hashrate())
            .sum()
    }

    /// Aggregate of the hashrates threads declared they expect to deliver.
    ///
    /// Feed-forward, summed across threads that have reported; a thread that
    /// has not yet reported contributes nothing. Drives source difficulty and
    /// the difficulty-too-high warning, where a zero at startup is unhelpful.
    fn expected_hashrate(&self) -> HashRate {
        self.threads
            .values()
            .filter_map(|entry| entry.expected)
            .sum()
    }

    /// Expected hashrate allocated to one source.
    ///
    /// Degenerate today: the source gets the full aggregate. The signature
    /// takes a source so a proportional split across sources is a localized
    /// change here.
    fn allocated_hashrate(&self, _source_id: SourceId) -> HashRate {
        self.expected_hashrate()
    }

    /// Threads eligible for work alongside each thread's effective hashrate.
    fn eligible_threads(&mut self) -> Vec<(ThreadId, HashRate)> {
        self.threads
            .iter_mut()
            .filter_map(|(id, entry)| {
                let expected = entry.expected?;
                let hashrate = entry.hashrate.settled_hashrate().unwrap_or(expected);
                Some((id, hashrate))
            })
            .collect()
    }

    /// Build a [`MinerTelemetry`] snapshot from current scheduler state.
    ///
    /// The snapshot includes the scheduler's own totals and its
    /// sources. Boards publish their own entries in the systree.
    fn compute_miner_telemetry(&mut self) -> MinerTelemetry {
        MinerTelemetry {
            uptime_secs: self.stats.start_time.elapsed().as_secs(),
            hashrate: u64::from(self.measured_hashrate()),
            shares_submitted: self.stats.shares_submitted,
            paused: self.paused,
            sources: self
                .sources
                .values()
                .map(|s| SourceTelemetry {
                    name: s.name.clone(),
                    url: s.url.clone(),
                    difficulty: s.last_job.as_ref().map(|j| {
                        let d = Difficulty::from_target(j.share_target).as_f64();
                        if d >= 10.0 { d.round() } else { d }
                    }),
                })
                .collect(),
        }
    }

    /// Compute the per-thread scheduler target for HashTask.
    ///
    /// Clamps the source's pool difficulty between a measurement floor
    /// (1 share/sec) and a flood ceiling (10 shares/sec). When pool
    /// difficulty falls outside this range, the scheduler target
    /// overrides it; when inside, the source target passes through.
    fn compute_scheduler_target(hashrate: HashRate, source_target: Target) -> Target {
        if hashrate.is_zero() {
            return source_target;
        }

        let measurement_target = MEASUREMENT_SHARE_RATE.to_target(hashrate);
        let flood_cap_target = FLOOD_CAP_RATE.to_target(hashrate);

        source_target.clamp(measurement_target, flood_cap_target)
    }

    /// Pairs every source's command sender with its current hashrate allocation.
    ///
    /// Collected up front so the caller can send without holding `&self`
    /// across await points (Scheduler contains Box<dyn HashThread>, not Sync).
    fn collect_hashrate_updates(&self) -> Vec<(mpsc::Sender<SourceCommand>, HashRate)> {
        self.sources
            .iter()
            .map(|(id, s)| (s.command_tx.clone(), self.allocated_hashrate(id)))
            .collect()
    }

    /// React to a change in aggregate hashrate: reset the high-difficulty
    /// warning debounce and resend every source its current allocation.
    async fn broadcast_hashrate_change(&mut self) {
        for source in self.sources.values_mut() {
            source.difficulty_alarm.reset();
        }
        let updates = self.collect_hashrate_updates();
        send_hashrate_updates(updates).await;
    }

    /// Remove tasks matching a predicate, closing their share channels.
    fn remove_tasks_where(
        &mut self,
        share_channels: &mut ShareStream,
        predicate: impl Fn(&TaskEntry) -> bool,
    ) {
        let task_ids: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|(_, entry)| predicate(entry))
            .map(|(id, _)| id)
            .collect();

        for task_id in task_ids {
            self.tasks.remove(task_id);
            share_channels.remove(&task_id);
        }
    }

    /// Handle registration of a new job source.
    async fn handle_source_registration(
        &mut self,
        registration: SourceRegistration,
        source_events: &mut SourceEventStream,
    ) {
        let source_id = self.sources.insert(SourceEntry {
            name: registration.name.clone(),
            url: registration.url,
            command_tx: registration.command_tx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            idle_threads: 0,
        });
        source_events.insert(source_id, ReceiverStream::new(registration.event_rx));
        debug!(source_id = ?source_id, name = %registration.name, "Source registered");

        // Hashrate is not yet split across sources: each is told the full
        // aggregate, which over-suggests difficulty to every pool but the one
        // that should get the whole hashrate.
        if self.sources.len() > 1 {
            warn!(
                sources = self.sources.len(),
                "Multiple sources active, but hashrate is not split across them"
            );
        }

        // A new source changes how the total is divided, so re-send every
        // source its allocation. While the startup gate holds, skip it; the
        // broadcast when the gate opens covers every source.
        if !self.startup_gate.is_holding() {
            self.broadcast_hashrate_change().await;
        }
    }

    /// Assign or replace work on all threads from a job template.
    async fn assign_job_to_threads(
        &mut self,
        mode: AssignMode,
        source_id: SourceId,
        job_template: JobTemplate,
        share_channels: &mut ShareStream,
    ) {
        let source_name = self
            .sources
            .get(source_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "unknown".to_string());

        // Extract extranonce range (only supported for computed merkle roots)
        let full_extranonce_range = match &job_template.merkle_root {
            MerkleRootKind::Computed(template) => template.extranonce_range,
            MerkleRootKind::Fixed(_) => {
                error!(job_id = %job_template.id, "Header-only jobs not supported");
                return;
            }
        };

        let template = Arc::new(job_template);

        // Reset debounce when difficulty changes so the alarm doesn't
        // fire during the transient after a pool adjustment.
        if let Some(source) = self.sources.get_mut(source_id) {
            let prev_target = source.last_job.as_ref().map(|j| j.share_target);
            if prev_target != Some(template.share_target) {
                source.difficulty_alarm.reset();
            }
            source.last_job = Some(template.clone());
        }

        // Skip assignment if no threads registered yet
        if self.threads.is_empty() {
            debug!(source = %source_name, "No threads yet, job cached for later");
            return;
        }

        // Debounced difficulty warning
        let hashrate = self.expected_hashrate();
        if let Some(source) = self.sources.get_mut(source_id) {
            let too_high = is_difficulty_too_high(&template, hashrate);
            match source.difficulty_alarm.check(too_high) {
                AlarmStatus::Triggered => {
                    let difficulty = Difficulty::from_target(template.share_target);
                    warn!(
                        source = %source_name,
                        job_id = %template.id,
                        difficulty = %difficulty,
                        hashrate = %hashrate.to_human_readable(),
                        expected_share_interval =
                            %format_duration(expected_time_to_share_from_target(
                                template.share_target, hashrate).as_secs()),
                        "Share difficulty too high for hashrate \
                         (expected > 5 min between shares)"
                    );
                }
                AlarmStatus::Resolved => {
                    info!(
                        source = %source_name,
                        "Share difficulty now acceptable for hashrate"
                    );
                }
                _ => {}
            }
        }

        // If replacing, invalidate old tasks for this source first
        if matches!(mode, AssignMode::Replace) {
            self.remove_tasks_where(share_channels, |e| e.source_id == source_id);
        }

        // Split the extranonce range evenly across eligible threads, capping at
        // the range capacity so excess threads remain idle rather than panicking.
        //
        // TODO: A thread that becomes eligible later is handed the full extranonce
        // range on its first report, overlapping these slices until the next
        // job re-splits.
        let mut eligible = self.eligible_threads();
        if eligible.is_empty() {
            debug!(source = %source_name, "No eligible threads yet, job cached for later");
            return;
        }

        let extranonce_values = full_extranonce_range.iter().remaining();
        let eligible_count = eligible.len();
        let usable_count = usize::try_from(extranonce_values)
            .map(|v| v.min(eligible_count))
            .unwrap_or(eligible_count);

        let idle_count = eligible_count - usable_count;
        if idle_count > 0 {
            // Assign slices to the fastest threads first so slow threads go idle.
            eligible.sort_by_key(|&(_, rate)| std::cmp::Reverse(rate));
        }

        if let Some(source) = self.sources.get_mut(source_id) {
            let prev = std::mem::replace(&mut source.idle_threads, idle_count);
            if idle_count > 0 && idle_count != prev {
                warn!(
                    source = %source_name,
                    eligible_threads = eligible_count,
                    extranonce_values,
                    assigned_threads = usable_count,
                    idle_threads = idle_count,
                    "Extranonce space smaller than eligible thread count; \
                     leaving excess threads idle"
                );
            } else if idle_count == 0 && prev > 0 {
                info!(
                    source = %source_name,
                    "Extranonce space now covers all eligible threads"
                );
            }
        }

        let Some(extranonce_slices) = full_extranonce_range.split(usable_count) else {
            error!(
                source = %source_name,
                usable_threads = usable_count,
                extranonce_values,
                "Failed to split extranonce range"
            );
            return;
        };

        let (assigned_threads, excess_threads) = eligible.split_at(usable_count);

        for (&(thread_id, _), extranonce_range) in assigned_threads.iter().zip(extranonce_slices) {
            let starting_extranonce = Some(extranonce_range.start());
            let Some(entry) = self.threads.get_mut(thread_id) else {
                error!(
                    source = %source_name,
                    thread_id = ?thread_id,
                    "Eligible thread missing when assigning task"
                );
                continue;
            };

            let hashrate = entry.sizing_hashrate();
            let share_target = Self::compute_scheduler_target(hashrate, template.share_target);

            // Create share channel for this task
            let (share_tx, share_rx) = mpsc::channel(32);

            let hash_task = HashTask {
                template: template.clone(),
                extranonce_range: Some(extranonce_range),
                extranonce: starting_extranonce,
                share_target,
                ntime: template.time,
                share_tx,
            };

            let result = match mode {
                AssignMode::Update => entry.thread.update_task(hash_task).await,
                AssignMode::Replace => entry.thread.replace_task(hash_task).await,
            };

            if let Err(e) = result {
                error!(thread = %entry.thread.name(), error = %e, "Failed to assign task");
            } else {
                let task_id = self.tasks.insert(TaskEntry {
                    source_id,
                    template: template.clone(),
                    thread_id,
                });
                share_channels.insert(task_id, ReceiverStream::new(share_rx));
            }
        }

        if matches!(mode, AssignMode::Replace) {
            for &(thread_id, _) in excess_threads {
                let Some(entry) = self.threads.get_mut(thread_id) else {
                    error!(
                        source = %source_name,
                        thread_id = ?thread_id,
                        "Eligible thread missing when idling excess thread"
                    );
                    continue;
                };
                if let Err(e) = entry.thread.go_idle().await {
                    error!(
                        source = %source_name,
                        thread = %entry.thread.name(),
                        error = %e,
                        "Failed to idle excess thread"
                    );
                }
            }
        }
    }

    /// Handle ClearJobs event from a source.
    fn handle_clear_jobs(&mut self, source_id: SourceId, share_channels: &mut ShareStream) {
        let source_name = self
            .sources
            .get(source_id)
            .map(|s| s.name.as_str())
            .unwrap_or("unknown");
        debug!(source = %source_name, "ClearJobs received");

        // Clear cached job so newly-arriving threads don't get stale work
        if let Some(source) = self.sources.get_mut(source_id) {
            source.last_job = None;
            source.idle_threads = 0;
        }

        // Remove tasks for this source (channels close, stale shares fail)
        self.remove_tasks_where(share_channels, |e| e.source_id == source_id);
    }

    /// Handle a share arriving from a task's channel.
    async fn handle_share(&mut self, task_id: TaskId, share: Share) {
        // Look up task context for routing
        let Some(task_entry) = self.tasks.get(task_id) else {
            // Task was removed (ReplaceJob/ClearJobs) but share arrived
            // before channel closed. This is normal; just drop the share.
            trace!(task_id = ?task_id, "Share for removed task (dropped)");
            return;
        };

        // Extract fields for logging (share may be consumed on submission)
        let nonce = share.nonce;
        let hash = share.hash;
        let share_difficulty = Difficulty::from_hash(&hash);
        let threshold = Difficulty::from_target(task_entry.template.share_target);

        debug!(
            source = %self.sources.get(task_entry.source_id).map(|s| s.name.as_str()).unwrap_or("unknown"),
            job_id = %task_entry.template.id,
            nonce = format!("{:#x}", nonce),
            hash = %hash,
            share_difficulty = %share_difficulty,
            threshold = %threshold,
            "Share found"
        );

        // Feed share work to per-thread hashrate estimators
        if let Some(entry) = self.threads.get_mut(task_entry.thread_id) {
            entry.record_work(share.expected_work);
        }

        // Check if share meets source threshold
        if task_entry.template.share_target.is_met_by(hash) {
            self.stats.shares_submitted += 1;

            // Submit share to originating source
            if let Some(source) = self.sources.get(task_entry.source_id) {
                let source_share = SourceShare::from((share, task_entry.template.id.clone()));

                if let Err(e) = source
                    .command_tx
                    .send(SourceCommand::SubmitShare(source_share))
                    .await
                {
                    error!(
                        source_id = ?task_entry.source_id,
                        error = %e,
                        "Failed to submit share to source"
                    );
                } else {
                    debug!(source = %source.name, "Share submitted to source");
                }
            } else {
                error!(source_id = ?task_entry.source_id, "Share for unknown source");
            }
        } else {
            trace!(
                source = %self.sources.get(task_entry.source_id).map(|s| s.name.as_str()).unwrap_or("unknown"),
                job_id = %task_entry.template.id,
                nonce = format!("{:#x}", nonce),
                share_difficulty = %share_difficulty,
                threshold = %threshold,
                "Share below source threshold (not submitted)"
            );
        }
    }

    /// Handle an event from a hash thread.
    async fn handle_thread_event(
        &mut self,
        thread_id: ThreadId,
        event: HashThreadEvent,
        share_channels: &mut ShareStream,
    ) {
        let thread_name = self
            .threads
            .get(thread_id)
            .map(|entry| entry.thread.name())
            .unwrap_or("unknown");

        match event {
            HashThreadEvent::WorkExhausted {
                extranonce_searched,
            } => {
                info!(thread = %thread_name, extranonce_searched, "Work exhausted");
                // TODO: Assign new work to this thread
            }

            HashThreadEvent::WorkDepletionWarning {
                estimated_remaining_ms,
            } => {
                debug!(thread = %thread_name, remaining_ms = estimated_remaining_ms, "Work depletion warning");
                // TODO: Prepare next work assignment
            }

            HashThreadEvent::StatusUpdate(status) => {
                trace!(
                    thread = %thread_name,
                    hashrate = %status.hashrate.to_human_readable(),
                    active = status.is_active,
                    "Thread status"
                );
            }

            HashThreadEvent::ExpectedHashRate(rate) => {
                let Some(entry) = self.threads.get_mut(thread_id) else {
                    return;
                };
                let first_report = entry.update_expected(rate);
                let name = entry.thread.name().to_string();
                trace!(
                    thread = %name,
                    expected = %rate.to_human_readable(),
                    "Thread declared expected hashrate"
                );

                // First report is the thread's connect: hand it any cached jobs.
                if first_report {
                    self.assign_cached_jobs_to_thread(thread_id, &name, share_channels)
                        .await;
                }

                // Count the first report toward the startup gate, then
                // broadcast only once the gate is open. While it holds, the
                // report is recorded but the broadcast is suppressed; the
                // report that opens the gate sends the first one.
                if first_report && self.startup_gate.is_holding() {
                    self.startup_gate.record_reported();
                }
                if !self.startup_gate.is_holding() {
                    self.broadcast_hashrate_change().await;
                }
            }
        }
    }

    /// Handle a new thread arriving from the backplane.
    ///
    /// Registers and configures the thread only. Work assignment and the source
    /// broadcast happen when the thread makes its first ExpectedHashRate report,
    /// not on arrival.
    async fn handle_new_thread(
        &mut self,
        mut thread: Box<dyn HashThread>,
        thread_events: &mut ThreadEventStream,
    ) {
        let event_rx = thread
            .take_event_receiver()
            .expect("Thread missing event receiver");

        let thread_name = thread.name().to_string();
        let thread_id = self.threads.insert(ThreadEntry::new(thread));
        self.startup_gate.record_registered();
        thread_events.insert(thread_id, ReceiverStream::new(event_rx));
        debug!(thread = %thread_name, "Thread registered");

        // Allocate the thread its share of power, then configure it.
        // It replies with ExpectedHashRate on its event channel,
        // handled in handle_thread_event.
        let entry = self
            .threads
            .get_mut(thread_id)
            .expect("Just inserted thread");
        if let Err(e) = entry.thread.set_power_fraction(self.power_fraction).await {
            warn!(thread = %thread_name, error = %e, "Failed to set the thread's power fraction");
        }
        if let Err(e) = entry.thread.configure().await {
            error!(thread = %thread_name, error = %e, "Failed to configure thread");
        }

        self.last_thread_count = thread_events.len();
    }

    /// Assign each source's cached job to a newly-eligible thread.
    ///
    /// Called from the thread's first ExpectedHashRate report. The thread takes
    /// the full extranonce range for each source, overlapping the other threads until
    /// the next job resplits the range.
    async fn assign_cached_jobs_to_thread(
        &mut self,
        thread_id: ThreadId,
        thread_name: &str,
        share_channels: &mut ShareStream,
    ) {
        let thread_hashrate = {
            let entry = self
                .threads
                .get_mut(thread_id)
                .expect("thread present for cached-job assignment");
            entry.sizing_hashrate()
        };

        for (source_id, source) in self.sources.iter() {
            let Some(template) = &source.last_job else {
                continue;
            };

            // Extract full extranonce range (new thread overlaps with others)
            let full_extranonce_range = match &template.merkle_root {
                MerkleRootKind::Computed(t) => t.extranonce_range,
                MerkleRootKind::Fixed(_) => continue,
            };

            let share_target =
                Self::compute_scheduler_target(thread_hashrate, template.share_target);

            let (share_tx, share_rx) = mpsc::channel(32);
            let hash_task = HashTask {
                template: template.clone(),
                extranonce_range: Some(full_extranonce_range),
                extranonce: Some(full_extranonce_range.start()),
                share_target,
                ntime: template.time,
                share_tx,
            };

            let entry = self
                .threads
                .get_mut(thread_id)
                .expect("Just inserted thread");
            if let Err(e) = entry.thread.update_task(hash_task).await {
                error!(thread = %thread_name, error = %e, "Failed to assign cached job");
            } else {
                let task_id = self.tasks.insert(TaskEntry {
                    source_id,
                    template: template.clone(),
                    thread_id,
                });
                share_channels.insert(task_id, ReceiverStream::new(share_rx));
                debug!(
                    thread = %thread_name,
                    source = %source.name,
                    job_id = %template.id,
                    "Assigned cached job to new thread"
                );
            }
        }
    }

    /// Detect and handle thread disconnections.
    async fn handle_thread_disconnections(
        &mut self,
        thread_events: &ThreadEventStream,
        share_channels: &mut ShareStream,
    ) {
        let current_count = thread_events.len();
        if current_count == self.last_thread_count {
            return;
        }

        debug!(
            previous = self.last_thread_count,
            current = current_count,
            "Thread count changed"
        );

        // Remove threads that no longer have active event streams
        let active_thread_ids: HashSet<_> = thread_events.keys().collect();
        self.threads.retain(|id, _| active_thread_ids.contains(&id));

        // Remove tasks for disconnected threads
        self.remove_tasks_where(share_channels, |e| {
            !active_thread_ids.contains(&e.thread_id)
        });

        self.last_thread_count = current_count;

        self.broadcast_hashrate_change().await;
    }

    /// Handle an API command, sending the result back on the reply channel.
    ///
    /// Publishes an updated state snapshot before replying so the API
    /// handler's subsequent `borrow()` sees the new value.
    fn handle_api_command(
        &mut self,
        cmd: SchedulerCommand,
        miner_telemetry_tx: &watch::Sender<MinerTelemetry>,
    ) {
        match cmd {
            SchedulerCommand::PauseMining { reply } => {
                self.paused = true;
                warn!("Mining paused via API (not yet implemented)");
                let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                let _ = reply.send(Ok(()));
            }
            SchedulerCommand::ResumeMining { reply } => {
                self.paused = false;
                warn!("Mining resumed via API (not yet implemented)");
                let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                let _ = reply.send(Ok(()));
            }
        }
    }

    /// Runs the miner at a share of its full power by giving each
    /// thread that share.
    ///
    /// The same fraction on all threads is the efficient split for
    /// chips whose energy per hash improves as their clock and
    /// voltage fall. A policy that switches boards off below some
    /// floor can replace it here without touching the threads.
    async fn apply_power_fraction(&mut self, fraction: f32) {
        self.power_fraction = fraction;
        info!(fraction, "Miner power fraction set");
        for entry in self.threads.values_mut() {
            if let Err(e) = entry.thread.set_power_fraction(fraction).await {
                warn!(
                    thread = %entry.thread.name(),
                    error = %e,
                    "Failed to set the thread's power fraction"
                );
            }
        }
    }

    /// Main scheduler loop.
    async fn run(
        &mut self,
        running: CancellationToken,
        mut thread_rx: mpsc::Receiver<ThreadRegistration>,
        mut source_reg_rx: mpsc::Receiver<SourceRegistration>,
        miner_telemetry_tx: watch::Sender<MinerTelemetry>,
        mut cmd_rx: mpsc::Receiver<SchedulerCommand>,
        target_power: Setting<f32>,
    ) {
        // StreamMaps as locals (not in self) to avoid borrow conflicts in select!
        let mut source_events: SourceEventStream = StreamMap::new();
        let mut thread_events: ThreadEventStream = StreamMap::new();
        let mut share_channels: ShareStream = StreamMap::new();

        // Subscribe before reading, so a write between the two wakes
        // the loop rather than passing unseen.
        let mut power_rx = target_power.subscribe();
        self.power_fraction = *power_rx.borrow_and_update();

        // Create interval for periodic status logging
        let mut status_interval = tokio::time::interval(Duration::from_secs(30));
        status_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut first_status_tick = true;

        // Create interval for periodic API telemetry publishing
        let mut telemetry_interval = tokio::time::interval(Duration::from_secs(10));
        telemetry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Deadline for the startup-gate fallback, set when the enumeration-
        // complete signal arrives without immediately opening the gate.
        let mut gate_deadline: Option<tokio::time::Instant> = None;

        while !running.is_cancelled() {
            tokio::select! {
                // Source registration
                Some(registration) = source_reg_rx.recv() => {
                    self.handle_source_registration(registration, &mut source_events).await;
                }

                // Source events
                Some((source_id, event)) = source_events.next() => {
                    let source_name = self.sources.get(source_id)
                        .map(|s| s.name.as_str())
                        .unwrap_or("unknown");

                    match event {
                        SourceEvent::UpdateJob(job_template) => {
                            debug!(
                                source = %source_name,
                                job_id = %job_template.id,
                                "UpdateJob received"
                            );
                            self.assign_job_to_threads(
                                AssignMode::Update,
                                source_id,
                                job_template,
                                &mut share_channels,
                            ).await;
                        }

                        SourceEvent::ReplaceJob(job_template) => {
                            debug!(
                                source = %source_name,
                                job_id = %job_template.id,
                                "ReplaceJob received"
                            );
                            self.assign_job_to_threads(
                                AssignMode::Replace,
                                source_id,
                                job_template,
                                &mut share_channels,
                            ).await;
                        }

                        SourceEvent::ClearJobs => {
                            self.handle_clear_jobs(source_id, &mut share_channels);
                        }
                    }
                }

                // Share channels (from tasks)
                Some((task_id, share)) = share_channels.next() => {
                    self.handle_share(task_id, share).await;
                }

                // Thread events
                Some((thread_id, event)) = thread_events.next() => {
                    self.handle_thread_event(thread_id, event, &mut share_channels).await;
                }

                // Thread registration from backplane
                Some(registration) = thread_rx.recv() => {
                    match registration {
                        ThreadRegistration::Thread(thread) => {
                            self.handle_new_thread(thread, &mut thread_events).await;
                        }
                        ThreadRegistration::InitialEnumerationComplete => {
                            self.startup_gate.record_enumeration_complete();
                            if self.startup_gate.is_holding() {
                                gate_deadline =
                                    Some(tokio::time::Instant::now() + STARTUP_GATE_TIMEOUT);
                            } else {
                                self.broadcast_hashrate_change().await;
                            }
                        }
                    }
                }

                // Startup-gate fallback: open after the timeout even if some
                // thread never reported.
                _ = async {
                    match gate_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                }, if self.startup_gate.is_holding() => {
                    self.startup_gate.record_timeout();
                    debug!("Startup gate opened by fallback timeout; not every thread reported");
                    self.broadcast_hashrate_change().await;
                    gate_deadline = None;
                }

                // Periodic status logging
                _ = status_interval.tick() => {
                    if first_status_tick {
                        first_status_tick = false;
                    } else {
                        let hashrate = self.measured_hashrate();
                        self.stats.log_summary(hashrate);
                    }
                }

                // API commands
                Some(cmd) = cmd_rx.recv() => {
                    self.handle_api_command(cmd, &miner_telemetry_tx);
                }

                // The miner's power fraction, written by a client
                Ok(()) = power_rx.changed() => {
                    let fraction = *power_rx.borrow_and_update();
                    self.apply_power_fraction(fraction).await;
                }

                // Periodic state publishing
                _ = telemetry_interval.tick() => {
                    let _ = miner_telemetry_tx.send(self.compute_miner_telemetry());
                }

                // Shutdown
                _ = running.cancelled() => {
                    debug!("Scheduler shutdown requested");
                    break;
                }
            }

            // Detect thread disconnections (StreamMap silently removes ended streams)
            self.handle_thread_disconnections(&thread_events, &mut share_channels)
                .await;
        }

        // Log final statistics
        let hashrate = self.measured_hashrate();
        self.stats.log_summary(hashrate);

        debug!("Scheduler shutdown complete");
    }
}

/// Sends each source its hashrate allocation.
///
/// Takes pre-collected (sender, hashrate) pairs to avoid capturing Scheduler
/// across await points (it contains Box<dyn HashThread> which isn't Sync).
async fn send_hashrate_updates(updates: Vec<(mpsc::Sender<SourceCommand>, HashRate)>) {
    for (sender, hashrate) in updates {
        let _ = sender.send(SourceCommand::UpdateHashRate(hashrate)).await;
    }
}

/// Threshold for warning about high share difficulty.
///
/// If expected time to find a share exceeds this, warn the operator that the
/// pool difficulty may be misconfigured for this hashrate.
const HIGH_DIFFICULTY_THRESHOLD: Duration = Duration::from_secs(300); // 5 minutes

/// How long difficulty must remain too high before warning.
///
/// Absorbs transients like pool connections starting with a default
/// difficulty before `suggest_difficulty` takes effect, and brief
/// hashrate changes from board hotplug.
const HIGH_DIFFICULTY_DEBOUNCE: Duration = Duration::from_secs(30);

/// Check whether job difficulty is unreasonably high for our hashrate.
fn is_difficulty_too_high(job: &JobTemplate, hashrate: HashRate) -> bool {
    if hashrate.is_zero() {
        return false;
    }

    let time_to_share = expected_time_to_share_from_target(job.share_target, hashrate);
    time_to_share > HIGH_DIFFICULTY_THRESHOLD
}

/// Run the scheduler task, receiving hash threads and job sources.
///
/// `sys` is the root of the tree, where the scheduler attaches the
/// miner's power fraction setting.
pub async fn task(
    running: CancellationToken,
    thread_rx: mpsc::Receiver<ThreadRegistration>,
    source_reg_rx: mpsc::Receiver<SourceRegistration>,
    miner_telemetry_tx: watch::Sender<MinerTelemetry>,
    cmd_rx: mpsc::Receiver<SchedulerCommand>,
    sys: Cursor,
) {
    // Share of full power requested for the whole miner (0.0--1.0),
    // where 0.0 is off. Defaults to full power when unset.
    let target_power = sys.setting_checked("target_power_fraction", 1.0_f32, in_range(0.0..=1.0));

    let mut scheduler = Scheduler::new();
    scheduler
        .run(
            running,
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            cmd_rx,
            target_power,
        )
        .await;
}

/// Format seconds as human-readable duration.
///
/// Scales format based on duration to keep output compact:
/// - Under 1 minute: "45s"
/// - Under 1 hour: "12m 30s"
/// - Under 1 day: "12h 38m"
/// - 1 day or more: "1d 12h"
fn format_duration(secs: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;

    if secs >= DAY {
        let days = secs / DAY;
        let hours = (secs % DAY) / HOUR;
        format!("{}d {}h", days, hours)
    } else if secs >= HOUR {
        let hours = secs / HOUR;
        let mins = (secs % HOUR) / MINUTE;
        format!("{}h {}m", hours, mins)
    } else if secs >= MINUTE {
        let mins = secs / MINUTE;
        let s = secs % MINUTE;
        format!("{}m {}s", mins, s)
    } else {
        format!("{}s", secs)
    }
}

/// One-shot gate that holds the first source broadcast until startup
/// enumeration is provably complete.
///
/// Held until the enumeration-complete signal has been seen (so every starting
/// thread is registered) and every registered thread has reported its expected
/// hashrate, or until a fallback timeout forces it. Once open it stays open.
#[derive(Debug)]
struct StartupGate {
    registered: usize,
    reported: usize,
    enumeration_complete: bool,
    open: bool,
}

impl StartupGate {
    fn new() -> Self {
        Self {
            registered: 0,
            reported: 0,
            enumeration_complete: false,
            open: false,
        }
    }

    fn is_holding(&self) -> bool {
        !self.open
    }

    /// Count a newly-registered thread.
    fn record_registered(&mut self) {
        if !self.open {
            self.registered += 1;
        }
    }

    /// Count a thread's first report.
    fn record_reported(&mut self) {
        if !self.open {
            self.reported += 1;
            self.try_open();
        }
    }

    /// Record the enumeration-complete signal.
    fn record_enumeration_complete(&mut self) {
        if !self.open {
            self.enumeration_complete = true;
            self.try_open();
        }
    }

    /// Force the gate open via fallback timeout.
    fn record_timeout(&mut self) {
        self.open = true;
    }

    fn try_open(&mut self) {
        if self.enumeration_complete && self.reported >= self.registered {
            self.open = true;
        }
    }
}

/// Mining statistics tracker.
#[derive(Debug)]
struct MiningStats {
    start_time: std::time::Instant,
    shares_submitted: u64,
}

impl Default for MiningStats {
    fn default() -> Self {
        Self {
            start_time: std::time::Instant::now(),
            shares_submitted: 0,
        }
    }
}

impl MiningStats {
    fn log_summary(&self, hashrate: HashRate) {
        let elapsed = self.start_time.elapsed();

        let hashrate_str = if hashrate.is_zero() {
            "--".to_string()
        } else {
            hashrate.to_human_readable()
        };

        info!(
            uptime = %format_duration(elapsed.as_secs()),
            hashrate = %hashrate_str,
            shares = self.shares_submitted,
            "Mining status."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asic::hash_thread::{HashThreadCapabilities, HashThreadStatus};
    use crate::types::Difficulty;

    #[test]
    fn scheduler_target_zero_hashrate_passthrough() {
        let source_target = Difficulty::from(1024).to_target();
        let result = Scheduler::compute_scheduler_target(HashRate::from(0), source_target);
        assert_eq!(result, source_target);
    }

    #[test]
    fn scheduler_target_passthrough_when_in_range() {
        // Pick a source target that falls between the two bounds.
        // At 1 TH/s the bounds span roughly difficulty 23 (easiest)
        // to difficulty 233 (hardest). Difficulty 100 sits in between.
        let hashrate = HashRate::from_terahashes(1.0);
        let source_target = Difficulty::from(100).to_target();
        let result = Scheduler::compute_scheduler_target(hashrate, source_target);
        assert_eq!(result, source_target);
    }

    #[test]
    fn scheduler_target_clamps_hard_source_to_easier() {
        // Pool difficulty much higher than what our hashrate warrants.
        // The scheduler should ease it to the measurement floor so the
        // estimator gets samples.
        let hashrate = HashRate::from_terahashes(1.0);
        let very_hard = Difficulty::from(1_000_000).to_target();
        let result = Scheduler::compute_scheduler_target(hashrate, very_hard);

        let measurement_target = MEASUREMENT_SHARE_RATE.to_target(hashrate);
        assert_eq!(
            result, measurement_target,
            "should clamp to measurement floor"
        );
        assert!(result > very_hard, "clamped target should be easier");
    }

    #[test]
    fn scheduler_target_clamps_easy_source_to_harder() {
        // Pool difficulty absurdly low -- would flood the scheduler.
        // The scheduler should harden it to the flood ceiling.
        let hashrate = HashRate::from_terahashes(1.0);
        let very_easy = Target::MAX;
        let result = Scheduler::compute_scheduler_target(hashrate, very_easy);

        let flood_cap_target = FLOOD_CAP_RATE.to_target(hashrate);
        assert_eq!(result, flood_cap_target, "should clamp to flood ceiling");
        assert!(result < very_easy, "clamped target should be harder");
    }

    /// Regression test: compute_scheduler_target produces a result
    /// without panicking across a wide range of hashrates.
    #[test]
    fn scheduler_target_across_hashrates() {
        let source_target = Difficulty::from(1).to_target();
        for hashrate in [
            HashRate::from(5),
            HashRate::from(5_000),
            HashRate::from_megahashes(5.0),
            HashRate::from_gigahashes(500.0),
            HashRate::from_terahashes(1.0),
            HashRate::from_terahashes(100.0),
        ] {
            let _result = Scheduler::compute_scheduler_target(hashrate, source_target);
        }
    }

    #[test]
    fn startup_gate_opens_on_completion_when_all_reported() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_registered();
        gate.record_reported();
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_opens_on_last_report_after_completion() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_registered();
        gate.record_enumeration_complete();
        assert!(gate.is_holding());
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_reported();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_holds_for_completion_even_after_all_reported() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_reported();
        assert!(gate.is_holding());
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_opens_on_completion_with_no_threads() {
        let mut gate = StartupGate::new();
        gate.record_enumeration_complete();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_timeout_forces_open() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_enumeration_complete();
        assert!(gate.is_holding());
        gate.record_timeout();
        assert!(!gate.is_holding());
    }

    #[test]
    fn startup_gate_stays_open_after_opening() {
        let mut gate = StartupGate::new();
        gate.record_registered();
        gate.record_enumeration_complete();
        gate.record_reported();
        assert!(!gate.is_holding());
        // Later events leave it open.
        gate.record_reported();
        gate.record_enumeration_complete();
        gate.record_timeout();
        assert!(!gate.is_holding());
    }

    /// A HashThread that accepts any task and records assigned tasks.
    struct StubThread {
        name: String,
        capabilities: HashThreadCapabilities,
        event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
        assigned_tasks: Arc<std::sync::Mutex<Vec<HashTask>>>,
    }

    impl StubThread {
        fn new(name: String, assigned_tasks: Arc<std::sync::Mutex<Vec<HashTask>>>) -> Self {
            let (_tx, rx) = mpsc::channel(1);
            Self {
                name,
                capabilities: HashThreadCapabilities::default(),
                event_rx: Some(rx),
                assigned_tasks,
            }
        }
    }

    #[async_trait::async_trait]
    impl HashThread for StubThread {
        fn name(&self) -> &str {
            &self.name
        }

        fn capabilities(&self) -> &HashThreadCapabilities {
            &self.capabilities
        }

        async fn configure(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        async fn update_task(&mut self, task: HashTask) -> anyhow::Result<Option<HashTask>> {
            self.assigned_tasks.lock().unwrap().push(task);
            Ok(None)
        }

        async fn replace_task(&mut self, task: HashTask) -> anyhow::Result<Option<HashTask>> {
            self.assigned_tasks.lock().unwrap().push(task);
            Ok(None)
        }

        async fn go_idle(&mut self) -> anyhow::Result<Option<HashTask>> {
            Ok(None)
        }

        fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
            self.event_rx.take()
        }

        fn status(&self) -> HashThreadStatus {
            HashThreadStatus::default()
        }
    }

    fn make_test_job(extranonce_width: usize) -> JobTemplate {
        use crate::job_source::{
            ExtranonceRange, GeneralPurposeBits, MerkleRootTemplate, VersionTemplate,
        };
        use bitcoin::block::Version;
        use bitcoin::hashes::Hash;
        use bitcoin::{BlockHash, CompactTarget};

        JobTemplate {
            id: "job-1".into(),
            prev_blockhash: BlockHash::all_zeros(),
            version: VersionTemplate::new(
                Version::from_consensus(0x20000000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: CompactTarget::from_consensus(0x1d00ffff),
            share_target: Target::MAX,
            time: 0,
            merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
                coinbase_prefix: vec![],
                extranonce_prefix: vec![],
                extranonce_range: ExtranonceRange::full(extranonce_width).unwrap(),
                coinbase_suffix: vec![],
                merkle_branches: vec![],
            }),
        }
    }

    type TestThreadTasks = Arc<std::sync::Mutex<Vec<HashTask>>>;
    type TestSchedulerSetup = (Scheduler, SourceId, ShareStream, Vec<TestThreadTasks>);

    fn setup_scheduler_with_threads(thread_count: usize) -> TestSchedulerSetup {
        let mut scheduler = Scheduler::new();
        let share_channels = ShareStream::new();

        let thread_tasks: Vec<TestThreadTasks> = (0..thread_count)
            .map(|_| Arc::new(std::sync::Mutex::new(Vec::new())))
            .collect();

        for (i, tasks) in thread_tasks.iter().enumerate() {
            scheduler.threads.insert(ThreadEntry {
                thread: Box::new(StubThread::new(format!("stub-{i}"), tasks.clone())),
                hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
                target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
                expected: Some(HashRate::from_megahashes(1.0)),
            });
        }

        let (command_tx, _command_rx) = mpsc::channel(1);
        let source_id = scheduler.sources.insert(SourceEntry {
            name: "test".into(),
            url: None,
            command_tx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            idle_threads: 0,
        });

        (scheduler, source_id, share_channels, thread_tasks)
    }

    #[tokio::test]
    async fn assign_job_when_extranonce_space_smaller_than_thread_count() {
        use crate::job_source::ExtranonceRange;

        let (mut scheduler, source_id, mut share_channels, thread_tasks) =
            setup_scheduler_with_threads(257);

        let template = make_test_job(1);

        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                template,
                &mut share_channels,
            )
            .await;

        // Exactly 256 tasks created (capped by extranonce space size)
        assert_eq!(scheduler.tasks.len(), 256);

        // First 256 threads received work
        for (i, task_store) in thread_tasks.iter().enumerate().take(256) {
            let tasks = task_store.lock().unwrap();
            assert_eq!(tasks.len(), 1, "thread {i} should receive exactly one task");
        }

        // The 257th thread remains idle
        assert_eq!(
            thread_tasks[256].lock().unwrap().len(),
            0,
            "thread 256 (the 257th thread) should remain idle"
        );

        // Assigned ranges are non-overlapping and cover the full 1-byte space
        let assigned: Vec<_> = thread_tasks
            .iter()
            .take(256)
            .flat_map(|task_store| {
                let tasks = task_store.lock().unwrap();
                let range = tasks[0]
                    .extranonce_range
                    .expect("extranonce range assigned");
                assert_eq!(range.width(), 1);
                range.iter().collect::<Vec<_>>()
            })
            .collect();
        let expected: Vec<_> = ExtranonceRange::full(1).unwrap().iter().collect();
        assert_eq!(assigned, expected);
    }

    #[tokio::test]
    async fn assign_job_boundary_threads_fewer_than_extranonce_space() {
        use crate::job_source::ExtranonceRange;

        let (mut scheduler, source_id, mut share_channels, thread_tasks) =
            setup_scheduler_with_threads(255);

        let template = make_test_job(1);

        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                template,
                &mut share_channels,
            )
            .await;

        assert_eq!(scheduler.tasks.len(), 255);
        for task_store in &thread_tasks {
            assert_eq!(task_store.lock().unwrap().len(), 1);
        }

        let assigned: Vec<_> = thread_tasks
            .iter()
            .flat_map(|task_store| {
                let tasks = task_store.lock().unwrap();
                tasks[0]
                    .extranonce_range
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>()
            })
            .collect();
        let expected: Vec<_> = ExtranonceRange::full(1).unwrap().iter().collect();
        assert_eq!(assigned, expected);
    }

    #[tokio::test]
    async fn assign_job_boundary_threads_equal_to_extranonce_space() {
        use crate::job_source::ExtranonceRange;

        let (mut scheduler, source_id, mut share_channels, thread_tasks) =
            setup_scheduler_with_threads(256);

        let template = make_test_job(1);

        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                template,
                &mut share_channels,
            )
            .await;

        assert_eq!(scheduler.tasks.len(), 256);
        let assigned: Vec<_> = thread_tasks
            .iter()
            .flat_map(|task_store| {
                let tasks = task_store.lock().unwrap();
                assert_eq!(tasks.len(), 1);
                let range = tasks[0].extranonce_range.unwrap();
                assert_eq!(range.iter().remaining(), 1);
                range.iter().collect::<Vec<_>>()
            })
            .collect();
        let expected: Vec<_> = ExtranonceRange::full(1).unwrap().iter().collect();
        assert_eq!(assigned, expected);
    }

    fn make_test_job_with_range(
        id: &str,
        extranonce_range: crate::job_source::ExtranonceRange,
    ) -> JobTemplate {
        let mut job = make_test_job(extranonce_range.width());
        job.id = id.into();
        match &mut job.merkle_root {
            MerkleRootKind::Computed(template) => {
                template.extranonce_range = extranonce_range;
            }
            MerkleRootKind::Fixed(_) => unreachable!(),
        }
        job
    }

    /// Two-value 1-byte extranonce range (`0xfe..=0xff`).
    fn two_value_extranonce_range() -> crate::job_source::ExtranonceRange {
        use crate::job_source::{Extranonce, ExtranonceRange};
        let range = ExtranonceRange::starting_at(Extranonce::from_array([0xfe]));
        assert_eq!(range.iter().remaining(), 2);
        range
    }

    fn make_test_cpu_thread(name: impl Into<String>) -> crate::cpu_miner::CpuHashThread {
        use crate::cpu_miner::{CpuHashThread, CpuThreadAttributes};
        use crate::systree::{Tree, Unconfigured};

        let name = name.into();
        let tree = Tree::new(Arc::new(Unconfigured));
        let attrs = CpuThreadAttributes::attach(&tree.root().child(&name));
        CpuHashThread::new(name, attrs, 0)
    }

    fn setup_scheduler_with_cpu_threads(
        thread_count: usize,
    ) -> (Scheduler, SourceId, ShareStream, Vec<ThreadId>) {
        let mut scheduler = Scheduler::new();
        let share_channels = ShareStream::new();

        let thread_ids: Vec<ThreadId> = (0..thread_count)
            .map(|i| {
                scheduler.threads.insert(ThreadEntry {
                    thread: Box::new(make_test_cpu_thread(format!("cpu-{i}"))),
                    hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
                    target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
                    expected: Some(HashRate::from_megahashes(1.0)),
                })
            })
            .collect();

        let (command_tx, _command_rx) = mpsc::channel(1);
        let source_id = scheduler.sources.insert(SourceEntry {
            name: "test".into(),
            url: None,
            command_tx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            idle_threads: 0,
        });

        (scheduler, source_id, share_channels, thread_ids)
    }

    #[tokio::test]
    async fn replace_job_excess_threads_transition_to_idle() {
        let (mut scheduler, source_id, mut share_channels, thread_ids) =
            setup_scheduler_with_cpu_threads(3);

        // 1. Initial job where all 3 threads receive work
        let job_a = make_test_job(1);
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_a, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 3);
        for &id in &thread_ids {
            assert!(
                scheduler.threads[id].thread.status().is_active,
                "all threads should be active on initial job"
            );
        }

        // 2. Replacement job with capacity for only 2 threads
        let job_b = make_test_job_with_range("job-2", two_value_extranonce_range());
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_b, &mut share_channels)
            .await;

        // Verify all 3 properties for excess thread:
        // 1. scheduler TaskEntry removed
        assert_eq!(scheduler.tasks.len(), 2);
        assert!(
            !scheduler
                .tasks
                .values()
                .any(|t| t.thread_id == thread_ids[2]),
            "excess thread must not have an active task in scheduler bookkeeping"
        );
        assert!(scheduler.threads[thread_ids[0]].thread.status().is_active);
        assert!(scheduler.threads[thread_ids[1]].thread.status().is_active);

        // 2. HashThread is_active == false
        let excess_entry = scheduler.threads.get_mut(thread_ids[2]).unwrap();
        assert!(
            !excess_entry.thread.status().is_active,
            "excess thread must be marked inactive"
        );

        // 3. old HashTask is no longer running
        let stale_task = excess_entry.thread.go_idle().await.unwrap();
        assert!(
            stale_task.is_none(),
            "excess thread must not retain old task"
        );
    }

    #[tokio::test]
    async fn replace_job_several_excess_threads_transition_to_idle() {
        let (mut scheduler, source_id, mut share_channels, thread_ids) =
            setup_scheduler_with_cpu_threads(5);

        // Initial job assigns to all 5 threads
        let job_a = make_test_job(1);
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_a, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 5);

        // Replacement job only supports 2 threads (leaving 3 excess threads)
        let job_b = make_test_job_with_range("job-2", two_value_extranonce_range());
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_b, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 2);
        assert!(scheduler.threads[thread_ids[0]].thread.status().is_active);
        assert!(scheduler.threads[thread_ids[1]].thread.status().is_active);

        for &id in &thread_ids[2..] {
            // 1. scheduler TaskEntry removed
            assert!(
                !scheduler.tasks.values().any(|t| t.thread_id == id),
                "excess thread must not have an active task in scheduler bookkeeping"
            );

            // 2. HashThread is_active == false
            let entry = scheduler.threads.get_mut(id).unwrap();
            assert!(
                !entry.thread.status().is_active,
                "excess thread must be marked inactive"
            );

            // 3. old HashTask is no longer running
            let stale_task = entry.thread.go_idle().await.unwrap();
            assert!(
                stale_task.is_none(),
                "excess thread must not retain old task"
            );
        }
    }

    #[tokio::test]
    async fn replace_job_transition_smaller_to_larger_capacity() {
        let (mut scheduler, source_id, mut share_channels, thread_ids) =
            setup_scheduler_with_cpu_threads(3);

        // Job 1 only supports 2 threads (thread 2 remains idle)
        let job_1 = make_test_job_with_range("job-1", two_value_extranonce_range());
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_1, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 2);
        assert!(scheduler.threads[thread_ids[0]].thread.status().is_active);
        assert!(scheduler.threads[thread_ids[1]].thread.status().is_active);
        assert!(!scheduler.threads[thread_ids[2]].thread.status().is_active);

        // Job 2 has full 1-byte capacity (256 values), so all 3 threads get work
        let job_2 = make_test_job(1);
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_2, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 3);
        for &id in &thread_ids {
            assert!(
                scheduler.threads[id].thread.status().is_active,
                "all threads should be active after expanding capacity"
            );
        }
    }

    #[tokio::test]
    async fn update_job_excess_threads_retain_existing_work() {
        let (mut scheduler, source_id, mut share_channels, thread_ids) =
            setup_scheduler_with_cpu_threads(3);

        // Initial job where all 3 threads receive work
        let job_a = make_test_job(1);
        scheduler
            .assign_job_to_threads(AssignMode::Replace, source_id, job_a, &mut share_channels)
            .await;

        assert_eq!(scheduler.tasks.len(), 3);

        // UpdateJob with capacity of only 2 threads
        let job_b = make_test_job_with_range("job-update", two_value_extranonce_range());
        scheduler
            .assign_job_to_threads(AssignMode::Update, source_id, job_b, &mut share_channels)
            .await;

        // In Update mode, old tasks are not invalidated, so all 3 tasks remain
        assert_eq!(scheduler.tasks.len(), 5); // 3 from initial job + 2 updated

        // Threads 0 and 1 are active with the new task
        assert!(scheduler.threads[thread_ids[0]].thread.status().is_active);
        assert!(scheduler.threads[thread_ids[1]].thread.status().is_active);

        // Thread 2 was excess for the update, but in Update mode it must retain its
        // existing work and NOT be idled!
        let thread_2 = &mut scheduler.threads.get_mut(thread_ids[2]).unwrap().thread;
        assert!(
            thread_2.status().is_active,
            "excess thread in Update mode must remain active on its existing work"
        );
        let retained_task = thread_2.go_idle().await.unwrap();
        assert!(
            retained_task.is_some(),
            "excess thread in Update mode should have retained its existing task"
        );
        assert_eq!(
            retained_task.unwrap().template.id,
            "job-1",
            "retained task must be the original job"
        );
    }

    #[tokio::test]
    async fn assign_job_idles_slowest_threads_first() {
        let mut scheduler = Scheduler::new();
        let mut share_channels = ShareStream::new();

        // Register the slowest thread first so slotmap order does not
        // accidentally favor the faster threads.
        let slow_id = scheduler.threads.insert(ThreadEntry {
            thread: Box::new(make_test_cpu_thread("slow")),
            hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            expected: Some(HashRate::from_megahashes(1.0)),
        });
        let fast_a = scheduler.threads.insert(ThreadEntry {
            thread: Box::new(make_test_cpu_thread("fast-a")),
            hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            expected: Some(HashRate::from_terahashes(1.0)),
        });
        let fast_b = scheduler.threads.insert(ThreadEntry {
            thread: Box::new(make_test_cpu_thread("fast-b")),
            hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            target_hashrate: HashrateEstimator::new(HASHRATE_WINDOW),
            expected: Some(HashRate::from_gigahashes(500.0)),
        });

        let (command_tx, _command_rx) = mpsc::channel(1);
        let source_id = scheduler.sources.insert(SourceEntry {
            name: "test".into(),
            url: None,
            command_tx,
            last_job: None,
            difficulty_alarm: DebouncedAlarm::new(HIGH_DIFFICULTY_DEBOUNCE),
            idle_threads: 0,
        });

        // All three threads start active on a 1-byte full job.
        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                make_test_job(1),
                &mut share_channels,
            )
            .await;

        // Replacement job fits only two threads; the slowest thread must idle.
        let small_job = make_test_job_with_range("job-2", two_value_extranonce_range());
        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                small_job,
                &mut share_channels,
            )
            .await;

        assert!(scheduler.threads[fast_a].thread.status().is_active);
        assert!(scheduler.threads[fast_b].thread.status().is_active);
        assert!(!scheduler.threads[slow_id].thread.status().is_active);
        assert!(
            scheduler
                .threads
                .get_mut(slow_id)
                .unwrap()
                .thread
                .go_idle()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn extranonce_shortage_tracks_idle_threads() {
        let (mut scheduler, source_id, mut share_channels, _thread_tasks) =
            setup_scheduler_with_threads(3);

        assert_eq!(scheduler.sources[source_id].idle_threads, 0);

        // First undersized job records one idle thread.
        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                make_test_job_with_range("job-1", two_value_extranonce_range()),
                &mut share_channels,
            )
            .await;
        assert_eq!(scheduler.sources[source_id].idle_threads, 1);

        // Full 1-byte job covers all threads and clears the count.
        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                make_test_job(1),
                &mut share_channels,
            )
            .await;
        assert_eq!(scheduler.sources[source_id].idle_threads, 0);

        // Shortage followed by ClearJobs also resets the count.
        scheduler
            .assign_job_to_threads(
                AssignMode::Replace,
                source_id,
                make_test_job_with_range("job-2", two_value_extranonce_range()),
                &mut share_channels,
            )
            .await;
        assert_eq!(scheduler.sources[source_id].idle_threads, 1);
        scheduler.handle_clear_jobs(source_id, &mut share_channels);
        assert_eq!(scheduler.sources[source_id].idle_threads, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn share_target_adapts_immediately_after_large_expected_hashrate_shift() {
        use crate::asic::hash_thread::{HashThreadCapabilities, HashThreadStatus};

        struct DummyThread;

        #[async_trait::async_trait]
        impl HashThread for DummyThread {
            fn name(&self) -> &str {
                "dummy"
            }
            fn capabilities(&self) -> &HashThreadCapabilities {
                unimplemented!()
            }
            async fn configure(&mut self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn update_task(
                &mut self,
                _new_task: HashTask,
            ) -> anyhow::Result<Option<HashTask>> {
                Ok(None)
            }
            async fn replace_task(
                &mut self,
                _new_task: HashTask,
            ) -> anyhow::Result<Option<HashTask>> {
                Ok(None)
            }
            async fn go_idle(&mut self) -> anyhow::Result<Option<HashTask>> {
                Ok(None)
            }
            fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
                None
            }
            fn status(&self) -> HashThreadStatus {
                HashThreadStatus::default()
            }
        }

        let mut entry = ThreadEntry::new(Box::new(DummyThread));
        let high = HashRate::from_terahashes(1.0);
        let low = HashRate::from_gigahashes(100.0);
        let very_hard = Difficulty::from(1_000_000).to_target();

        assert!(entry.update_expected(high));
        // Settle the estimator with samples at ~1 TH/s (1 share/sec).
        let share_work = MEASUREMENT_SHARE_RATE.to_target(high).to_work();
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(1)).await;
            entry.record_work(share_work);
        }
        assert!(entry.target_hashrate.is_settled());
        let before_target = Scheduler::compute_scheduler_target(entry.sizing_hashrate(), very_hard);
        assert_eq!(
            before_target,
            Scheduler::compute_scheduler_target(entry.target_hashrate.hashrate(), very_hard)
        );

        // Small expected change (<=25%) preserves the settled
        // estimator.
        assert!(!entry.update_expected(HashRate::from_gigahashes(900.0)));
        assert!(entry.target_hashrate.is_settled());

        // Large downward shift (10x) resets the sizing window so
        // share_target immediately eases for 100 GH/s while measured
        // telemetry retains its samples.
        assert!(!entry.update_expected(low));
        assert!(!entry.target_hashrate.is_settled());
        assert!(entry.hashrate.is_settled());
        assert_eq!(entry.sizing_hashrate(), low);
        let after_drop_target =
            Scheduler::compute_scheduler_target(entry.sizing_hashrate(), very_hard);
        assert_eq!(
            after_drop_target,
            Scheduler::compute_scheduler_target(low, very_hard)
        );
        assert!(after_drop_target > before_target);

        // Settle at low rate, then jump 10x back up. share_target
        // hardens immediately instead of flooding at 10x
        // FLOOD_CAP_RATE.
        let low_work = MEASUREMENT_SHARE_RATE.to_target(low).to_work();
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(1)).await;
            entry.record_work(low_work);
        }
        assert!(entry.target_hashrate.is_settled());
        assert!(!entry.update_expected(high));
        assert!(!entry.target_hashrate.is_settled());
        assert_eq!(entry.sizing_hashrate(), high);
        let after_jump_target =
            Scheduler::compute_scheduler_target(entry.sizing_hashrate(), Target::MAX);
        assert_eq!(
            after_jump_target,
            Scheduler::compute_scheduler_target(high, Target::MAX)
        );

        // Shifting to/from zero also resets the sizing estimator.
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(1)).await;
            entry.record_work(share_work);
        }
        assert!(entry.target_hashrate.is_settled());
        assert!(!entry.update_expected(HashRate::default()));
        assert!(!entry.target_hashrate.is_settled());
        assert_eq!(entry.sizing_hashrate(), HashRate::default());
    }
}
