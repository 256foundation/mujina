//! Work distribution, nonce verification, and per-chip telemetry for a
//! BM13xx hash thread.

use std::cmp::max;

use anyhow::{Context as _, Result, anyhow};
use bitcoin::TxMerkleNode;
use bitcoin::block::Header as BlockHeader;
use futures::SinkExt;
use tokio::time::Duration;

use super::Actor;
use crate::{
    asic::{
        bm13xx::{
            chip_config::ChipConfig,
            command::{
                ChipCommandSink, Destination, JobCommand, JobFullFormat, RegisterCommand,
                SinkError, WriteRegister,
            },
            register::{Log2Difficulty, MidstateConfig, Register, TicketMask},
            response::{NonceFields, NonceResponse, RegisterResponse},
        },
        hash_thread::{HashTask, Share},
    },
    job_source::{GeneralPurposeBits, MerkleRootKind},
    systree::{Cursor, Report},
    tracing::prelude::*,
    types::{Difficulty, HashRate, HashrateEstimator, ShareRate},
};

/// The window a chip's hashrate is estimated over.
const CHIP_HASHRATE_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Work, job tracking, and per-chip telemetry state owned by [`Actor`].
pub(super) struct WorkState {
    /// Base ASIC ticket mask difficulty (~1 nonce/sec at nameplate).
    pub(super) base_asic_difficulty: Log2Difficulty,

    /// ASIC ticket mask difficulty currently programmed in the chips.
    pub(super) asic_difficulty: Log2Difficulty,

    /// Version-rolling mask currently programmed into the chips'
    /// `MidstateConfig` register.
    pub(super) version_mask: GeneralPurposeBits,

    /// The task currently being hashed.
    pub(super) current_task: Option<HashTask>,

    /// Tasks sent to the chip, by chip job id.
    pub(super) chip_jobs: ChipJobTracker,

    /// What each chip has done, by chain index.
    pub(super) chips: Vec<ChipTelemetry>,
}

impl WorkState {
    pub(super) fn new(config: &ChipConfig, chip_count: usize, sys: &Cursor) -> Self {
        let base_asic_difficulty = Log2Difficulty::from_difficulty(
            ShareRate::per_second(1.0).to_difficulty(config.nameplate),
        );
        let sys_chips = sys.child("chips");
        let chips = (0..chip_count)
            .map(|i| ChipTelemetry::attach(&sys_chips.child(&i.to_string())))
            .collect();

        Self {
            base_asic_difficulty,
            asic_difficulty: base_asic_difficulty,
            version_mask: GeneralPurposeBits::full(),
            current_task: None,
            chip_jobs: ChipJobTracker::new(),
            chips,
        }
    }
}

/// Snapshot of a task sent to the chips, together with its resolved
/// merkle root so nonce verification does not recompute coinbase
/// hashes and works for both fixed and computed merkle roots.
pub(super) struct TrackedJob {
    pub(super) task: HashTask,
    pub(super) merkle_root: TxMerkleNode,
}

/// Tracks tasks sent to chip hardware, indexed by `chip_job_id`.
///
/// BM13xx chips use 4-bit job IDs. This tracker stores snapshots of
/// each [`HashTask`] and its merkle root so nonce responses map back to
/// the task context (extranonce, ntime, merkle root).
pub(super) struct ChipJobTracker {
    jobs: [Option<TrackedJob>; 16],
    next_id: u8,
}

impl ChipJobTracker {
    pub(super) fn new() -> Self {
        Self {
            jobs: Default::default(),
            next_id: 0,
        }
    }

    pub(super) fn peek_next_id(&self) -> u8 {
        self.next_id
    }

    pub(super) fn insert(&mut self, task: HashTask, merkle_root: TxMerkleNode) -> u8 {
        let chip_job_id = self.next_id;
        self.jobs[chip_job_id as usize] = Some(TrackedJob { task, merkle_root });
        self.next_id = (self.next_id + 1) % (self.jobs.len() as u8);
        chip_job_id
    }

    pub(super) fn get(&self, chip_job_id: u8) -> Option<&TrackedJob> {
        self.jobs.get(chip_job_id as usize).and_then(|t| t.as_ref())
    }

    pub(super) fn clear(&mut self) {
        self.jobs = Default::default();
    }
}

/// Per-chip telemetry kept by the actor and published each second.
pub(super) struct ChipTelemetry {
    pub(super) attrs: ChipAttributes,
    estimator: HashrateEstimator,
    nonces: u64,
    hardware_errors: u64,
    core_register_reports: u64,
}

impl ChipTelemetry {
    fn attach(sys: &Cursor) -> Self {
        Self {
            attrs: ChipAttributes::attach(sys),
            estimator: HashrateEstimator::new(CHIP_HASHRATE_WINDOW),
            nonces: 0,
            hardware_errors: 0,
            core_register_reports: 0,
        }
    }
}

/// Per-chip attributes published in the systree under a thread.
pub(super) struct ChipAttributes {
    /// Address assigned to the chip at enumeration.
    pub(super) address: Report<u8>,

    /// Nonces reported by the chip since the thread started.
    nonces: Report<u64>,

    /// Reported nonces whose hash fell short of the chip's own ticket
    /// mask.
    hardware_errors: Report<u64>,

    /// Unsolicited core register value responses sent by the chip.
    core_register_reports: Report<u64>,

    /// Hashrate estimated from reported nonces over the trailing
    /// window.
    ///
    /// Named `estimated_hashes` to distinguish this measured estimate
    /// from the thread's declared `hashes_per_s`.
    hashrate: Report<HashRate>,
}

impl ChipAttributes {
    fn attach(sys: &Cursor) -> Self {
        Self {
            address: sys.report("address", 0),
            nonces: sys.report("nonces", 0),
            hardware_errors: sys.report("hardware_errors", 0),
            core_register_reports: sys.report("core_register_reports", 0),
            hashrate: sys.report("estimated_hashes", HashRate::default()),
        }
    }
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    /// Updates the chips' version-rolling mask when the job's mask
    /// changes.
    pub(super) async fn update_version_mask(&mut self, new_mask: GeneralPurposeBits) -> Result<()> {
        if new_mask == self.work.version_mask {
            return Ok(());
        }
        let mask_u16 = new_mask.to_u16();
        debug!(
            version_mask = format!("{mask_u16:#06x}"),
            "Updating chip version mask"
        );
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MidstateConfig(MidstateConfig::with_version_mask(mask_u16)),
            }))
            .await
            .map_err(|e| anyhow!("failed to send version mask to chip: {e:?}"))?;
        self.work.version_mask = new_mask;
        Ok(())
    }

    /// Computes the ASIC ticket mask difficulty for `task`, clamping
    /// the chip model's base difficulty down when `task.share_target`
    /// is easier so valid shares are never filtered out in hardware.
    fn effective_asic_difficulty(&self, task: &HashTask) -> Log2Difficulty {
        let target_diff =
            Log2Difficulty::from_difficulty(Difficulty::from_target(task.share_target));
        if target_diff.exponent() < self.work.base_asic_difficulty.exponent() {
            target_diff
        } else {
            self.work.base_asic_difficulty
        }
    }

    /// Updates the chips' ticket mask when the effective ASIC
    /// difficulty changes.
    pub(super) async fn update_ticket_mask(
        &mut self,
        new_difficulty: Log2Difficulty,
    ) -> Result<()> {
        if new_difficulty == self.work.asic_difficulty {
            return Ok(());
        }
        debug!(
            old = %self.work.asic_difficulty,
            new = %new_difficulty,
            "Updating chip ticket mask"
        );
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::TicketMask(TicketMask::new(new_difficulty)),
            }))
            .await
            .map_err(|e| anyhow!("failed to send ticket mask to chip: {e:?}"))?;
        self.work.asic_difficulty = new_difficulty;
        Ok(())
    }

    /// Sends a task's job to the chain under a fresh chip job id.
    pub(super) async fn send_job(&mut self, task: &HashTask) -> Result<()> {
        let merkle_root = compute_task_merkle_root(task).context("failed to convert task")?;
        let chip_job_id = self.work.chip_jobs.peek_next_id();
        let job_data = build_job_full(task, chip_job_id, merkle_root);

        self.update_version_mask(task.template.version.gp_bits_mask())
            .await?;
        let effective_diff = self.effective_asic_difficulty(task);
        self.update_ticket_mask(effective_diff).await?;

        self.chip_commands
            .send(JobCommand::JobFull(job_data))
            .await
            .map_err(|e| anyhow!("failed to send job to chip: {e:?}"))?;
        self.work.chip_jobs.insert(task.clone(), merkle_root);
        Ok(())
    }

    /// Identifies the chip a nonce came from by chain index.
    ///
    /// A BM1362 seeds its nonce counter with its address, and the
    /// chain's even addresses keep that address readable in each nonce.
    /// A BM1370 does not, so its nonces are attributed only on a
    /// single-chip chain.
    fn chip_for_nonce(&self, nonce: u32) -> Option<usize> {
        match NonceFields::from_nonce(self.config.model, nonce) {
            NonceFields::BM1362 { chip_address, .. } => self
                .chain
                .index_of_address(chip_address)
                .map(|id| id.index()),
            NonceFields::BM1370 { .. } => (self.chain.chip_count() == 1).then_some(0),
        }
    }

    /// Records an unsolicited register response and counts unsolicited
    /// core register reports.
    pub(super) fn take_register_response(&mut self, response: RegisterResponse) {
        trace!(
            chip_address = %format!("0x{:02x}", response.chip_address),
            register = ?response.register,
            "Register read response"
        );
        if let Register::CoreRegisterValue(_) = response.register
            && let Some(id) = self.chain.index_of_address(response.chip_address)
        {
            self.work.chips[id.index()].core_register_reports += 1;
        }
    }

    /// Publishes each chip's counts and rate under one guard.
    pub(super) fn publish_chips(&mut self) {
        let rows: Vec<_> = self
            .work
            .chips
            .iter_mut()
            .map(|chip| {
                (
                    chip.nonces,
                    chip.hardware_errors,
                    chip.core_register_reports,
                    chip.estimator.hashrate(),
                )
            })
            .collect();
        let mut published = self.sys.write();
        for (chip, (nonces, hardware_errors, core_register_reports, hashrate)) in
            self.work.chips.iter().zip(rows)
        {
            published.set(&chip.attrs.nonces, nonces);
            published.set(&chip.attrs.hardware_errors, hardware_errors);
            published.set(&chip.attrs.core_register_reports, core_register_reports);
            published.set(&chip.attrs.hashrate, hashrate);
        }
    }

    /// Handles one nonce report from the chips.
    pub(super) async fn handle_nonce(&mut self, nonce_response: NonceResponse) {
        let NonceResponse {
            nonce,
            job_id,
            version,
            excess_difficulty,
            subcore_id,
        } = nonce_response;

        let chip = self.chip_for_nonce(nonce);
        if let Some(i) = chip {
            self.work.chips[i].nonces += 1;
        }

        if let Some(tracked) = self.work.chip_jobs.get(job_id) {
            let task = &tracked.task;
            let template = task.template.as_ref();

            let full_version = template.version.apply_masked(version);

            let header = BlockHeader {
                version: full_version,
                prev_blockhash: template.prev_blockhash,
                merkle_root: tracked.merkle_root,
                time: task.ntime,
                bits: template.bits,
                nonce,
            };

            let hash = header.block_hash();

            // A hash below the chip's ticket mask is a hardware error.
            // A hash meeting the mask samples the mask's expected work,
            // regardless of the job source's share target.
            if let Some(i) = chip {
                let telemetry = &mut self.work.chips[i];
                if Difficulty::from_hash(&hash) >= self.work.asic_difficulty.to_difficulty() {
                    telemetry
                        .estimator
                        .record(self.work.asic_difficulty.to_work());
                } else {
                    telemetry.hardware_errors += 1;
                }
            }

            if task.share_target.is_met_by(hash) {
                // Attribute work at the stricter of the ASIC ticket
                // mask and the scheduler target.
                let expected_work = max(
                    self.work.asic_difficulty.to_work(),
                    task.share_target.to_work(),
                );

                let share = Share {
                    nonce,
                    hash,
                    version: full_version,
                    ntime: task.ntime,
                    extranonce: task.extranonce,
                    expected_work,
                };

                if task.share_tx.send(share).await.is_err() {
                    debug!("Share channel closed (task replaced)");
                } else {
                    debug!(
                        chip_job_id = job_id,
                        nonce = format!("{:#x}", nonce),
                        hash = %hash,
                        hash_diff = %Difficulty::from_hash(&hash),
                        target_diff = %Difficulty::from_target(task.share_target),
                        "Share found and sent"
                    );
                }
            } else {
                trace!(
                    chip_job_id = job_id,
                    nonce = format!("{:#x}", nonce),
                    hash = %hash,
                    hash_diff = %Difficulty::from_hash(&hash),
                    target_diff = %Difficulty::from_target(task.share_target),
                    "Nonce does not meet target (filtered)"
                );
            }
        } else {
            trace!(
                chip_job_id = job_id,
                nonce = format!("{:#x}", nonce),
                "Nonce for unknown job_id (possibly stale)"
            );
        }

        let _ = (excess_difficulty, subcore_id);
    }

    /// Rolls the current task's ntime forward and sends the job to
    /// the chip.
    ///
    /// Rolling at 1 Hz keeps `ntime` close to wall-clock time while
    /// assuming the version-rolling mask provides enough header space
    /// to avoid exhausting the 32-bit nonce space within one second.
    /// Upstreams that disable or narrow version rolling can exhaust a
    /// single `ntime` faster than 1 Hz on high-hashrate chains, leaving
    /// chips to repeat work until the next tick. Scaling the roll
    /// interval or stepping extranonce is needed for narrow version
    /// masks.
    pub(super) async fn roll_ntime(&mut self) {
        let Some(current) = self.work.current_task.as_ref() else {
            return;
        };

        let mut rolled = current.clone();
        rolled.ntime = rolled.ntime.wrapping_add(1);

        // Resolve the merkle root and build JobFullFormat before
        // mutating `current_task` or `chip_jobs` so a conversion or
        // send failure leaves state intact.
        let merkle_root = match compute_task_merkle_root(&rolled) {
            Ok(root) => root,
            Err(e) => {
                error!(error = %e, "Failed to convert task to JobFull");
                return;
            }
        };
        let chip_job_id = self.work.chip_jobs.peek_next_id();
        let job_data = build_job_full(&rolled, chip_job_id, merkle_root);

        if let Err(e) = self.chip_commands.send(JobCommand::JobFull(job_data)).await {
            error!(error = ?e, "Failed to send JobFull to chip");
            return;
        }

        if let Some(task) = self.work.current_task.as_mut() {
            task.ntime = rolled.ntime;
        }
        self.work.chip_jobs.insert(rolled.clone(), merkle_root);
        trace!(ntime = rolled.ntime, "Sent ntime-rolled job to chip");
    }
}

/// Resolves the merkle root for `task` (fixed or computed from its
/// extranonce).
pub(super) fn compute_task_merkle_root(task: &HashTask) -> Result<TxMerkleNode> {
    let template = task.template.as_ref();
    match &template.merkle_root {
        MerkleRootKind::Computed(_) => {
            let extranonce = task
                .extranonce
                .as_ref()
                .ok_or_else(|| anyhow!("extranonce required for computed merkle root"))?;
            template
                .compute_merkle_root(extranonce)
                .context("merkle root computation failed")
        }
        MerkleRootKind::Fixed(merkle_root) => Ok(*merkle_root),
    }
}

/// Builds a [`JobFullFormat`] from `task` and its precomputed merkle
/// root.
fn build_job_full(task: &HashTask, chip_job_id: u8, merkle_root: TxMerkleNode) -> JobFullFormat {
    let template = task.template.as_ref();
    JobFullFormat {
        job_id: chip_job_id,
        num_midstates: 1,
        starting_nonce: 0,
        nbits: template.bits,
        ntime: task.ntime,
        merkle_root,
        prev_block_hash: template.prev_blockhash,
        version: template.version.base(),
    }
}

/// Converts a [`HashTask`] to [`JobFullFormat`] for chip hardware.
///
/// Extracts or computes the merkle root, then builds a `JobFullFormat`
/// with all block header fields. Computed merkle roots require an
/// extranonce, while fixed merkle roots (Stratum v2 header-only) use
/// the template's fixed value directly.
#[cfg(test)]
pub(super) fn task_to_job_full(task: &HashTask, chip_job_id: u8) -> Result<JobFullFormat> {
    let merkle_root = compute_task_merkle_root(task)?;
    Ok(build_job_full(task, chip_job_id, merkle_root))
}
