//! BM13xx HashThread implementation.
//!
//! Provides the [`HashThread`] implementation for BM13xx family ASIC
//! chips (BM1362, BM1366, BM1370). A [`BM13xxThread`] manages a chain
//! of BM13xx chips on a shared serial bus through an actor task that
//! handles work assignment, share filtering, and operating-point
//! control.

mod bring_up;
mod work;

#[cfg(test)]
mod tests;

use std::ops::{ControlFlow, RangeInclusive};
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::{SinkExt, stream::Stream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, Duration, MissedTickBehavior};

use super::chain::Chain;
use super::chip_config::ChipConfig;
use super::command::{ChipCommandSink, JobCommand, SinkError};
use super::peripherals::BoardPeripherals;
use super::reader::{Reader, ReaderChannels};
use super::register::{Log2Difficulty, PllDivider};
use super::response::{RegisterResponse, Response};
use super::topology::TopologySpec;
use crate::{
    asic::hash_thread::{
        HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus,
    },
    job_source::GeneralPurposeBits,
    tracing::prelude::*,
    types::{Frequency, ShareRate},
};
use work::{ChipJobTracker, task_to_job_full};

/// BM13xx [`HashThread`] implementation.
///
/// Represents a chain of BM13xx chips as a schedulable worker. The
/// thread manages serial communication with the chips, filters shares,
/// and reports events. Chain bring-up starts when first work is
/// assigned.
pub struct BM13xxThread {
    /// Human-readable name for logging.
    name: String,

    /// Channel for sending commands to the actor.
    command_tx: mpsc::Sender<ThreadCommand>,

    /// Event receiver taken by the scheduler.
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,

    /// Cached thread capabilities.
    capabilities: HashThreadCapabilities,

    /// Shared status updated by the actor task.
    status: Arc<RwLock<HashThreadStatus>>,
}

impl BM13xxThread {
    /// Creates a new BM13xx thread for chip communication.
    ///
    /// The thread starts with the chips in reset. Chain bring-up runs
    /// when first work is assigned.
    ///
    /// # Arguments
    /// * `name` - Human-readable name for logging (e.g., "Bitaxe Gamma (e2f56f9b)")
    /// * `config` - Chip model configuration (identity, PLL parameters)
    /// * `topology` - The board's declared chip wiring
    /// * `chip_responses` - Stream of decoded responses from chips
    /// * `chip_commands` - Sink for sending encoded commands to chips
    /// * `peripherals` - Hardware interfaces from board (reset line, regulator, etc.)
    /// * `shutdown_rx` - Shutdown signal from the board; a send or a
    ///   dropped sender requests shutdown
    pub fn new<R, W>(
        name: String,
        config: ChipConfig,
        topology: TopologySpec,
        chip_responses: R,
        chip_commands: W,
        peripherals: BoardPeripherals,
        shutdown_rx: watch::Receiver<()>,
    ) -> Self
    where
        R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
        W: ChipCommandSink + Unpin + Send + 'static,
        SinkError<W>: std::error::Error + Send + Sync + 'static,
    {
        let (command_tx, command_rx) = mpsc::channel(10);
        let (event_tx, event_rx) = mpsc::channel(100);

        let status = Arc::new(RwLock::new(HashThreadStatus::default()));

        let (reader, channels) = Reader::spawn(chip_responses);
        let actor = Actor::new(
            config,
            topology,
            event_tx,
            Arc::clone(&status),
            chip_commands,
            peripherals,
            reader,
        );
        tokio::spawn(actor.run(command_rx, shutdown_rx, channels));

        Self {
            name,
            command_tx,
            event_rx: Some(event_rx),
            capabilities: HashThreadCapabilities::default(),
            status,
        }
    }
}

#[async_trait]
impl HashThread for BM13xxThread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        self.command_tx
            .send(ThreadCommand::Configure)
            .await
            .map_err(|_| anyhow!("command channel closed"))
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::UpdateTask {
                new_task,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::ReplaceTask {
                new_task,
                response_tx,
            })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = oneshot::channel();

        self.command_tx
            .send(ThreadCommand::GoIdle { response_tx })
            .await
            .map_err(|_| anyhow!("command channel closed"))?;

        response_rx
            .await
            .map_err(|_| anyhow!("no response from thread"))?
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.read().unwrap().clone()
    }
}

/// Command messages sent from the scheduler to the thread.
#[derive(Debug)]
enum ThreadCommand {
    /// Declares expected hashrate and readies the thread for work.
    Configure,

    /// Updates the current task while keeping shares from prior jobs
    /// valid.
    UpdateTask {
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Replaces the current task and invalidates shares from prior
    /// jobs.
    ReplaceTask {
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },

    /// Stops hashing and turns the chain off.
    GoIdle {
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
    },
}

/// Internal actor for [`BM13xxThread`].
///
/// Channels awaited by the select loop are passed to `run` rather than
/// stored as fields so the loop can borrow them independently of actor
/// state.
struct Actor<W> {
    /// Chip model configuration (identity, PLL parameters).
    config: ChipConfig,

    /// Live model of the chip chain built from the board's declared
    /// topology.
    chain: Chain,

    /// Event channel to the scheduler.
    event_tx: mpsc::Sender<HashThreadEvent>,

    /// Shared status read by the handle.
    status: Arc<RwLock<HashThreadStatus>>,

    /// Sink for sending encoded commands to the chips.
    chip_commands: W,

    /// Hardware interfaces supplied by the board.
    peripherals: BoardPeripherals,

    /// Owner of the response demux task.
    ///
    /// Stored here so dropping the actor aborts the task and releases
    /// the serial stream.
    _reader: Reader,

    /// ASIC ticket mask difficulty.
    asic_difficulty: Log2Difficulty,

    /// Whether lazy chain initialization has run.
    chain_initialized: bool,

    /// Version-rolling mask currently programmed into the chips'
    /// `MidstateConfig` register.
    version_mask: GeneralPurposeBits,

    /// The task currently being hashed.
    current_task: Option<HashTask>,

    /// Tasks sent to the chip, by chip job id.
    chip_jobs: ChipJobTracker,
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    pub(super) fn new(
        config: ChipConfig,
        topology: TopologySpec,
        event_tx: mpsc::Sender<HashThreadEvent>,
        status: Arc<RwLock<HashThreadStatus>>,
        chip_commands: W,
        peripherals: BoardPeripherals,
        reader: Reader,
    ) -> Self {
        // ASIC ticket mask difficulty: ~1 nonce/sec at nameplate rate
        let asic_difficulty = Log2Difficulty::from_difficulty(
            ShareRate::per_second(1.0).to_difficulty(config.nameplate),
        );

        Self {
            config,
            chain: Chain::from_topology(&topology),
            event_tx,
            status,
            chip_commands,
            peripherals,
            _reader: reader,
            asic_difficulty,
            chain_initialized: false,
            version_mask: GeneralPurposeBits::full(),
            current_task: None,
            chip_jobs: ChipJobTracker::new(),
        }
    }

    /// Runs the actor loop until shutdown or channel closure.
    ///
    /// Handles scheduler commands, board shutdown and run signals,
    /// client settings, regulator events, and demuxed chip responses.
    /// Reset is asserted on startup to establish a known state. Chain
    /// bring-up runs when the scheduler assigns first work.
    async fn run(
        mut self,
        mut command_rx: mpsc::Receiver<ThreadCommand>,
        mut shutdown_rx: watch::Receiver<()>,
        channels: ReaderChannels,
    ) {
        let ReaderChannels {
            mut nonces,
            mut register_responses,
        } = channels;

        // Assert reset on startup to establish a known state.
        if let Err(e) = self.peripherals.reset_line.assert().await {
            warn!(error = %e, "Failed to assert chip reset on startup");
        }

        let mut ntime_ticker = time::interval(Duration::from_secs(1));
        ntime_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                // Shutdown signal (highest priority); an error means
                // the board dropped the sender, which requests
                // shutdown too
                _ = shutdown_rx.changed() => {
                    self.set_active(false);

                    // Exit actor loop (channel closure signals exit to the scheduler)
                    break;
                }

                // Commands from scheduler
                cmd = command_rx.recv() => {
                    let Some(cmd) = cmd else {
                        debug!("Thread handle dropped");
                        break;
                    };
                    match cmd {
                        ThreadCommand::Configure => self.configure().await,

                        ThreadCommand::UpdateTask { new_task, response_tx } => {
                            let flow = self
                                .assign_task(new_task, response_tx, false, &mut shutdown_rx, &mut register_responses)
                                .await;
                            if flow.is_break() {
                                break;
                            }
                            ntime_ticker.reset();
                        }

                        ThreadCommand::ReplaceTask { new_task, response_tx } => {
                            let flow = self
                                .assign_task(new_task, response_tx, true, &mut shutdown_rx, &mut register_responses)
                                .await;
                            if flow.is_break() {
                                break;
                            }
                            ntime_ticker.reset();
                        }

                        ThreadCommand::GoIdle { response_tx } => {
                            debug!("Going idle");

                            let old_task = self.current_task.take();
                            self.set_active(false);
                            response_tx.send(Ok(old_task)).ok();
                        }
                    }
                }

                // Nonce reports from the chips
                nonce = nonces.recv() => {
                    let Some(nonce) = nonce else {
                        warn!("Chip response stream ended");
                        break;
                    };
                    self.handle_nonce(nonce).await;
                }

                // Replies to register conversations; nothing asks
                // yet, so log and discard
                response = register_responses.recv() => {
                    let Some(response) = response else {
                        warn!("Chip response stream ended");
                        break;
                    };
                    trace!(
                        chip_address = %format!("0x{:02x}", response.chip_address),
                        register = ?response.register,
                        "Register read response"
                    );
                }

                // ntime rolling timer (roll forward every second)
                _ = ntime_ticker.tick(), if self.current_task.is_some() => {
                    self.roll_ntime().await;
                }
            }
        }

        self.disable_chain().await;
        debug!("BM13xx thread actor exiting");
    }

    /// Asserts the chips' reset, then disables the core rail.
    /// Idempotent, and safe before bring-up. On an unplugged
    /// board both writes fail; the warnings are all that can be
    /// done.
    async fn disable_chain(&mut self) {
        if let Err(e) = self.peripherals.reset_line.assert().await {
            warn!(error = %e, "Failed to assert chip reset on exit");
        }
        if let Err(e) = self.peripherals.regulator.disable().await {
            warn!(error = %e, "Failed to disable core voltage on exit");
        }
    }

    /// Declares the thread's expected hashrate to the scheduler.
    async fn configure(&mut self) {
        // Nameplate rate for one chip; a rough stand-in for a real
        // frequency-derived estimate.
        let expected = self.config.nameplate;
        if self
            .event_tx
            .send(HashThreadEvent::ExpectedHashRate(expected))
            .await
            .is_err()
        {
            debug!("Event channel closed during configure");
        }
    }

    /// Takes a new task and sends its first job to the chip,
    /// initializing the chain on the first assignment. `replace`
    /// forgets prior jobs, invalidating their shares. Returns
    /// `Break` when the actor must exit because the board's
    /// shutdown signal cut bring-up short.
    async fn assign_task(
        &mut self,
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
        replace: bool,
        shutdown_rx: &mut watch::Receiver<()>,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> ControlFlow<()> {
        let verb = if replace { "Replacing" } else { "Updating" };
        if let Some(ref old) = self.current_task {
            debug!(
                old_job = %old.template.id,
                new_job = %new_task.template.id,
                "{verb} work"
            );
        } else {
            debug!(new_job = %new_task.template.id, "{verb} work from idle");
        }

        // The select watches for shutdown while bring-up runs, so
        // every await point in bring-up is an abort point.
        // Dropping the half-done future is safe because the actor
        // disables the chain on exit whatever the bring-up
        // progress.
        tokio::select! {
            result = self.ensure_chain_initialized(register_responses) => {
                if let Err(e) = result {
                    error!(error = %e, "Chain initialization failed");
                    response_tx.send(Err(e)).ok();
                    return ControlFlow::Continue(());
                }
            }

            _ = shutdown_rx.changed() => {
                debug!("Shutdown requested during bring-up");
                response_tx.send(Err(anyhow!("shut down during bring-up"))).ok();
                return ControlFlow::Break(());
            }
        }

        if replace {
            // Clear old jobs so shares from the replaced task are
            // ignored.
            self.chip_jobs.clear();
        }

        if let Err(e) = self
            .update_version_mask(new_task.template.version.gp_bits_mask())
            .await
        {
            error!(error = %e, "Failed to update chip version mask");
            response_tx.send(Err(e)).ok();
            return ControlFlow::Continue(());
        }

        // Send the task's first job; the ntime roller sends the rest
        let chip_job_id = self.chip_jobs.insert(new_task.clone());
        let old_task = self.current_task.replace(new_task.clone());
        match task_to_job_full(&new_task, chip_job_id) {
            Ok(job_data) => {
                if let Err(e) = self.chip_commands.send(JobCommand::JobFull(job_data)).await {
                    error!(error = ?e, "Failed to send first JobFull to chip");
                    let err = anyhow!("failed to send job to chip: {e:?}");
                    response_tx.send(Err(err)).ok();
                    return ControlFlow::Continue(());
                } else if replace {
                    debug!("Sent first job to chip (old work invalidated)");
                } else {
                    debug!("Sent first job to chip");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to convert task to JobFull");
                response_tx.send(Err(e)).ok();
                return ControlFlow::Continue(());
            }
        }

        self.set_active(true);
        response_tx.send(Ok(old_task)).ok();
        ControlFlow::Continue(())
    }

    fn set_active(&self, is_active: bool) {
        self.status.write().unwrap().is_active = is_active;
    }
}

pub(super) fn generate_frequency_ramp_steps(
    config: &ChipConfig,
    range: RangeInclusive<Frequency>,
    step: Frequency,
) -> Vec<PllDivider> {
    let target = *range.end();
    let mut configs = Vec::new();
    let mut current = *range.start();

    while current <= target {
        if let Some(pll) = config.calculate_pll(current) {
            configs.push(pll);
        }
        let next = Frequency::from_hz(current.hz() + step.hz());
        // A final short step ends the ramp exactly on the target
        current = if next > target && current < target {
            target
        } else {
            next
        };
    }

    configs
}
