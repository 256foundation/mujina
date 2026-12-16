//! Work distribution and nonce verification for a BM13xx hash thread.

use std::cmp::max;

use anyhow::{Context as _, Result, anyhow};
use bitcoin::block::Header as BlockHeader;
use futures::SinkExt;

use super::Actor;
use crate::{
    asic::{
        bm13xx::{
            command::{
                ChipCommandSink, Destination, JobCommand, JobFullFormat, RegisterCommand,
                SinkError, WriteRegister,
            },
            register::{MidstateConfig, Register},
            response::NonceResponse,
        },
        hash_thread::{HashTask, Share},
    },
    job_source::GeneralPurposeBits,
    tracing::prelude::*,
    types::Difficulty,
};

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    pub(super) async fn update_version_mask(&mut self, new_mask: GeneralPurposeBits) -> Result<()> {
        if new_mask == self.version_mask {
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
        self.version_mask = new_mask;
        Ok(())
    }

    pub(super) async fn handle_nonce(&mut self, nonce_response: NonceResponse) {
        let NonceResponse {
            nonce,
            job_id,
            version,
            excess_difficulty,
            subcore_id,
        } = nonce_response;

        // Look up the task for this job_id
        if let Some(task) = self.chip_jobs.get(job_id) {
            let template = task.template.as_ref();

            let full_version = template.version.apply_masked(version);

            // Compute merkle root for this task's extranonce
            match task
                .extranonce
                .as_ref()
                .and_then(|extranonce| template.compute_merkle_root(extranonce).ok())
            {
                Some(merkle_root) => {
                    // Build block header
                    let header = BlockHeader {
                        version: full_version,
                        prev_blockhash: template.prev_blockhash,
                        merkle_root,
                        time: task.ntime,
                        bits: template.bits,
                        nonce,
                    };

                    // Compute hash
                    let hash = header.block_hash();

                    // Validate against task share target
                    if task.share_target.is_met_by(hash) {
                        // Attribute work at the harder of the
                        // ASIC ticket mask and the scheduler
                        // target, since the actual filter is
                        // whichever is stricter.
                        let expected_work =
                            max(self.asic_difficulty.to_work(), task.share_target.to_work());

                        let share = Share {
                            nonce,
                            hash,
                            version: full_version,
                            ntime: task.ntime,
                            extranonce: task.extranonce,
                            expected_work,
                        };

                        // Send via task's dedicated channel
                        if task.share_tx.send(share).await.is_err() {
                            // Channel closed = task replaced, share is stale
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
                }
                None => {
                    error!(
                        chip_job_id = job_id,
                        "Failed to compute merkle root for nonce"
                    );
                }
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
    pub(super) async fn roll_ntime(&mut self) {
        let task = self.current_task.as_mut().unwrap();

        // Increment ntime
        task.ntime += 1;

        // Convert to chip format and send
        match task_to_job_full(task, self.chip_jobs.insert(task.clone())) {
            Ok(job_data) => {
                if let Err(e) = self.chip_commands.send(JobCommand::JobFull(job_data)).await {
                    error!(error = ?e, "Failed to send JobFull to chip");
                } else {
                    trace!(ntime = task.ntime, "Sent ntime-rolled job to chip");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to convert task to JobFull");
            }
        }
    }
}

pub(super) struct ChipJobTracker {
    tasks: [Option<HashTask>; 16],
    next_id: u8,
}

impl ChipJobTracker {
    pub(super) fn new() -> Self {
        Self {
            tasks: Default::default(),
            next_id: 0,
        }
    }

    pub(super) fn insert(&mut self, task: HashTask) -> u8 {
        let chip_job_id = self.next_id;
        self.tasks[chip_job_id as usize] = Some(task);
        self.next_id = (self.next_id + 1) % (self.tasks.len() as u8);
        chip_job_id
    }

    pub(super) fn get(&self, chip_job_id: u8) -> Option<&HashTask> {
        self.tasks
            .get(chip_job_id as usize)
            .and_then(|t| t.as_ref())
    }

    pub(super) fn clear(&mut self) {
        self.tasks = Default::default();
    }
}

/// Convert HashTask to JobFullFormat for chip hardware.
///
/// Extracts or computes the merkle root, then builds a JobFullFormat with all
/// block header fields. For computed merkle roots, requires extranonce. For fixed merkle
/// roots (Stratum v2 header-only), uses the template's fixed value directly.
pub(super) fn task_to_job_full(task: &HashTask, chip_job_id: u8) -> Result<JobFullFormat> {
    use crate::job_source::MerkleRootKind;

    let template = task.template.as_ref();

    // Get merkle root (computed or fixed)
    let merkle_root = match &template.merkle_root {
        MerkleRootKind::Computed(_) => {
            // Extract extranonce (required for computed merkle roots)
            let extranonce = task
                .extranonce
                .as_ref()
                .ok_or_else(|| anyhow!("extranonce required for computed merkle root"))?;

            // Compute merkle root for this extranonce
            template
                .compute_merkle_root(extranonce)
                .context("merkle root computation failed")?
        }
        MerkleRootKind::Fixed(merkle_root) => *merkle_root,
    };

    Ok(JobFullFormat {
        job_id: chip_job_id,
        num_midstates: 1,
        starting_nonce: 0,
        nbits: template.bits,
        ntime: task.ntime,
        merkle_root,
        prev_block_hash: template.prev_blockhash,
        version: template.version.base(),
    })
}
