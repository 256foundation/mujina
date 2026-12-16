//! HashThread abstraction for schedulable mining workers.
//!
//! A HashThread represents a schedulable group of hashing engines that work
//! together to execute mining tasks. The scheduler assigns work to HashThreads
//! without needing to know about the underlying hardware topology (single chip,
//! chip chain, engine groups, etc.).
//!
//! # Share Processing (Three-Layer Filtering)
//!
//! Share filtering happens at three independent levels:
//!
//! 1. **Chip TicketMask (hardware pre-filter):**
//!    Thread configures chip with low difficulty for frequent health signals.
//!    Chip only reports nonces meeting this hardware threshold.
//!
//! 2. **HashTask.share_target (thread-to-scheduler filter):**
//!    Scheduler sets when assigning work. Thread computes hash for every chip
//!    nonce and sends shares meeting task.share_target via the task's channel.
//!    Controls message volume to scheduler.
//!
//! 3. **JobTemplate.share_target (scheduler-to-source filter):**
//!    Scheduler performs final filtering before submission. Only shares
//!    meeting this threshold are forwarded to the source.
//!
//! This provides scheduler with frequent monitoring data (task.share_target)
//! while limiting pool submissions (template.share_target). Message volume
//! is manageable: ~1-2 shares/sec to scheduler, fewer to pool.

use std::fmt;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use bitcoin::BlockHash;
use bitcoin::block::Version;
use bitcoin::pow::Target;
use tokio::sync::mpsc;

use crate::job_source::{Extranonce, ExtranonceRange, JobTemplate};
use crate::systree::{Cursor, MemberStatus, Report, WriteGuard};
use crate::types::HashRate;
use bitcoin::pow::Work;

/// Common systree attributes reported by each hash thread.
///
/// Backend-specific attribute structs embed this struct and attach
/// extra fields under the same cursor so all drivers publish the
/// required baseline.
#[derive(Clone)]
pub struct ThreadAttributes {
    sys: Cursor,

    /// Whether the thread is present and operating.
    pub status: Report<MemberStatus>,

    /// Thread's known hashrate, not estimated from found shares.
    ///
    /// A chip-chain thread computes the rate from its clock and
    /// topology. A CPU thread counts each hash directly, so its rate
    /// is exact once it has run.
    pub hashrate: Report<HashRate>,

    /// Active share of full power (`0.0..=1.0`).
    ///
    /// Reflects the requested power fraction, capped by the board's
    /// ceiling. A chip-chain thread also reports less while the
    /// regulator refuses the voltage needed for a higher clock.
    pub power_fraction: Report<f32>,

    /// Maximum power fraction the board allows (`0.0..=1.0`).
    ///
    /// Values below `1.0` indicate thermal throttling near the chips'
    /// temperature limit.
    pub power_ceiling: Report<f32>,
}

impl ThreadAttributes {
    /// Attaches the common thread attributes under a cursor.
    pub fn attach(sys: &Cursor) -> Self {
        Self {
            status: sys.report("status", MemberStatus::Present),
            hashrate: sys.report("hashes", HashRate::default()),
            power_fraction: sys.report("power_fraction", 1.0),
            power_ceiling: sys.report("power_ceiling_fraction", 1.0),
            sys: sys.clone(),
        }
    }

    /// Returns the thread's cursor in the systree.
    pub fn cursor(&self) -> &Cursor {
        &self.sys
    }

    /// Opens the systree for writing.
    pub fn write(&self) -> WriteGuard<'_> {
        self.sys.write()
    }
}

/// HashThread capabilities reported to scheduler for work assignment decisions.
///
/// Placeholder for future non-rate capabilities. Expected hashrate is a
/// runtime signal, declared via `HashThreadEvent::ExpectedHashRate`.
#[derive(Debug, Clone, Default)]
pub struct HashThreadCapabilities {
    // Future capabilities:
    // pub can_roll_version: bool,
    // pub version_roll_bits: u32,
    // pub can_roll_ntime: bool,
    // pub ntime_range: Option<std::ops::Range<u32>>,
    // pub can_iterate_extranonce: bool,
}

/// Current runtime status of a HashThread.
#[derive(Debug, Clone, Default)]
pub struct HashThreadStatus {
    /// Current hashrate estimate
    pub hashrate: HashRate,

    /// Number of shares found (at chip target level, before pool filtering)
    pub chip_shares_found: u64,

    /// Number of shares submitted to pool (after filtering)
    pub pool_shares_submitted: u64,

    /// Number of hardware errors detected
    pub hardware_errors: u64,

    /// Current chip temperature if available
    pub temperature_c: Option<f32>,

    /// Whether thread is actively working
    pub is_active: bool,
}

/// Events emitted by HashThreads back to the scheduler.
///
/// When a thread shuts down (USB unplug, fault, user request, etc.), it closes
/// its event channel instead of sending an event. The scheduler detects channel
/// closure and handles thread removal.
///
/// Note: Shares are sent via the task's dedicated `share_tx` channel, not
/// through this event channel. This separates share routing (task-specific)
/// from general thread events.
#[derive(Debug)]
pub enum HashThreadEvent {
    /// Work approaching exhaustion (warning to scheduler)
    WorkDepletionWarning {
        /// Estimated remaining time in milliseconds
        estimated_remaining_ms: u64,
    },

    /// Work completely exhausted
    WorkExhausted {
        /// Number of extranonce values searched
        extranonce_searched: u64,
    },

    /// Periodic status update
    StatusUpdate(HashThreadStatus),

    /// Feed-forward hashrate the thread declares it expects to deliver.
    ///
    /// Emitted after `configure()` and whenever the expectation changes.
    ExpectedHashRate(HashRate),
}

/// HashThread trait - the scheduler's view of a schedulable worker.
///
/// A HashThread represents a group of hashing engines that can be assigned work
/// as a unit. The scheduler interacts with threads through this trait without
/// needing to know about the underlying hardware topology.
///
/// Threads are autonomous actors that:
/// - Operate their hardware
/// - Report events asynchronously
#[async_trait]
pub trait HashThread: Send {
    /// Human-readable name for logging (e.g., "Bitaxe Gamma (e2f56f9b)")
    fn name(&self) -> &str;

    /// Get thread capabilities for scheduling decisions
    fn capabilities(&self) -> &HashThreadCapabilities;

    /// Configure the thread and declare its expected hashrate.
    ///
    /// Records settings, computes the expected hashrate, and emits
    /// `HashThreadEvent::ExpectedHashRate`. The thread becomes eligible for
    /// work; chip bring-up happens later, on the first job assignment.
    async fn configure(&mut self) -> Result<()>;

    /// Update current task (shares from old task still valid)
    ///
    /// Thread continues hashing old task until new task is ready. Late-arriving
    /// shares from the old task can still be submitted (they're valuable).
    /// Returns the old task for potential resumption (None if thread was idle).
    ///
    /// Used when pool sends updated job (difficulty change, new transactions in
    /// mempool) but the work is fundamentally still valid.
    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>>;

    /// Replace current task (old task invalidated)
    ///
    /// Old task is immediately invalid - discard it and don't submit shares
    /// from it. Returns the old task for tracking purposes (None if thread was
    /// idle).
    ///
    /// Used when blockchain tip changes (new prevhash) or pool signals
    /// clean_jobs.
    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>>;

    /// Put thread in idle state (low power, no hashing)
    ///
    /// Returns the current task if thread was working (None if already idle).
    /// Thread enters low-power mode, stops hashing.
    async fn go_idle(&mut self) -> Result<Option<HashTask>>;

    /// Sets the scheduler's requested share of full power (`0.0--1.0`),
    /// where `0.0` turns the thread off.
    ///
    /// A client setting on the thread takes precedence while set.
    /// Backends without power control ignore this call.
    async fn set_power_fraction(&mut self, _fraction: f32) -> Result<()> {
        Ok(())
    }

    /// Take ownership of the event receiver for this thread
    ///
    /// Called once by scheduler after thread creation. The scheduler uses this
    /// to receive events (shares, status updates, etc.) from the thread.
    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>>;

    /// Get current runtime status
    ///
    /// This is cached and may be slightly stale (updated periodically by
    /// thread's status updates).
    fn status(&self) -> HashThreadStatus;
}

// ---------------------------------------------------------------------------
// Work assignment types
// ---------------------------------------------------------------------------

/// Work assignment from scheduler to hash thread.
///
/// Contains the job template, allocated extranonce range, and a channel for
/// returning shares. The scheduler creates a channel for each task; shares
/// sent on that channel implicitly route back to the correct source.
///
/// If a thread has no HashTask (None), it's idle (low power, no hashing).
#[derive(Clone)]
pub struct HashTask {
    /// Job template (block header fields, merkle info, etc.)
    pub template: Arc<JobTemplate>,

    /// Extranonce range allocated to this thread.
    ///
    /// None for header-only mining (Stratum v2). Current HashThread
    /// implementations require extranonce iteration, so None will cause errors
    /// until header-only support is added.
    pub extranonce_range: Option<ExtranonceRange>,

    /// Extranonce value.
    ///
    /// When scheduler assigns work: starting extranonce.
    /// When stored as snapshot: the extranonce value that was used.
    /// None for header-only mining (Stratum v2).
    pub extranonce: Option<Extranonce>,

    /// Share target for thread-to-scheduler submission threshold.
    ///
    /// Thread sends shares meeting this target via `share_tx`. Allows
    /// scheduler to control message volume independently from pool submission
    /// difficulty. Typically set easier than source threshold for monitoring.
    pub share_target: Target,

    /// Current ntime value
    ///
    /// May be rolled forward during mining. To start, uses the job's time field.
    pub ntime: u32,

    /// Channel for submitting shares back to scheduler.
    ///
    /// Scheduler creates this channel and keeps the receiver. Thread sends
    /// valid shares here; channel ownership implicitly routes to correct source.
    pub share_tx: mpsc::Sender<Share>,
}

impl fmt::Debug for HashTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashTask")
            .field("template", &self.template)
            .field("extranonce_range", &self.extranonce_range)
            .field("extranonce", &self.extranonce)
            .field("share_target", &self.share_target)
            .field("ntime", &self.ntime)
            .field("share_tx", &"<channel>")
            .finish()
    }
}

/// Valid share found by a HashThread.
///
/// Contains the nonce and computed hash, plus header fields needed for pool
/// submission. Routing to the correct source is implicit: the scheduler knows
/// which source owns the channel that delivered this share.
#[derive(Debug, Clone)]
pub struct Share {
    /// Winning nonce
    pub nonce: u32,

    /// Computed block hash
    pub hash: BlockHash,

    /// Full block version with rolled bits applied.
    ///
    /// Contains the complete version field as it appears in the block header.
    pub version: Version,

    /// Block timestamp
    pub ntime: u32,

    /// Extranonce value used (None for header-only mining in Stratum v2)
    pub extranonce: Option<Extranonce>,

    /// Expected work this share represents for hashrate calculation.
    ///
    /// Computed from the task's share target via `Target::to_work()`.
    /// Uses the threshold target (not achieved difficulty) for stable
    /// estimates; achieved difficulty has high variance from lucky
    /// shares.
    pub expected_work: Work,
}

impl From<(Share, String)> for crate::job_source::Share {
    fn from((share, job_id): (Share, String)) -> Self {
        Self {
            job_id,
            nonce: share.nonce,
            time: share.ntime,
            version: share.version,
            extranonce: share.extranonce,
        }
    }
}
