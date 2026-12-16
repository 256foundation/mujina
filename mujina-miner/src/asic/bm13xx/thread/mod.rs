//! BM13xx HashThread implementation.
//!
//! Provides the [`HashThread`] implementation for BM13xx family ASIC
//! chips (BM1362, BM1366, BM1370). A [`BM13xxThread`] manages a chain
//! of BM13xx chips on a shared serial bus through an actor task that
//! handles work assignment, share filtering, and operating-point
//! control.

mod bring_up;
mod mover;
mod work;

#[cfg(test)]
mod tests;

use std::future;
use std::mem;
use std::ops::ControlFlow;
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::stream::Stream;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, Duration, MissedTickBehavior};

use super::chain::Chain;
use super::chip_config::{ChipConfig, VoltageCurve};
use super::command::{ChipCommandSink, SinkError};
use super::peripherals::{BoardPeripherals, RunSignal};
use super::reader::{Reader, ReaderChannels};
use super::response::{RegisterResponse, Response};
use super::topology::TopologySpec;
use crate::{
    asic::hash_thread::{
        HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus,
        ThreadAttributes,
    },
    regulator,
    systree::{AttributeValue, Cursor, Fault, MemberStatus, Setting, within},
    tracing::prelude::*,
    types::{Frequency, HashRate, Voltage},
};
use bring_up::Lifecycle;
use mover::{Motion, Move, Mover, Progress, RAMP_STEP_INTERVAL};
use work::WorkState;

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
    ///
    /// * `name`: human-readable name for logging (for example,
    ///   `"Bitaxe Gamma (e2f56f9b)"`)
    /// * `attrs`: thread attributes in the systree under which per-chip
    ///   telemetry is published
    /// * `config`: chip model configuration (identity, PLL parameters)
    /// * `topology`: the board's declared chip wiring
    /// * `chip_responses`: stream of decoded responses from the chips
    /// * `chip_commands`: sink for sending encoded commands to the
    ///   chips
    /// * `peripherals`: hardware interfaces supplied by the board
    /// * `shutdown_rx`: shutdown signal from the board; sending or
    ///   dropping the sender requests shutdown
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per thing the board supplies"
    )]
    pub fn new<R, W>(
        name: String,
        attrs: ThreadAttributes,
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
            attrs,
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

    async fn set_power_fraction(&mut self, fraction: f32) -> Result<()> {
        self.command_tx
            .send(ThreadCommand::SetPowerFraction { fraction })
            .await
            .map_err(|_| anyhow!("command channel closed"))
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

    /// Sets the scheduler's requested share of full power.
    SetPowerFraction { fraction: f32 },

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
    /// Chip model configuration (identity, PLL parameters, voltage
    /// curve).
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

    /// Thread attributes in the systree.
    thread_attrs: ThreadAttributes,

    /// Thread's cursor in the systree.
    sys: Cursor,

    /// Thread fault, or unset while healthy.
    ///
    /// The thread raises the fault and a client clears it. While set,
    /// the thread requests no clock.
    fault: Fault<ThreadFault>,

    /// Client-requested share of full power.
    ///
    /// When unset, the scheduler's allocation applies.
    target_power_fraction: Setting<Option<f32>>,

    /// Per-chip offset added to the voltage curve, in volts.
    ///
    /// Negative values lower the voltage. Clients use this setting to
    /// request less or more voltage at a given clock than the default
    /// curve gives.
    ///
    /// The name omits a `target_` prefix because the thread only shifts
    /// its curve rather than driving a measured value toward the
    /// setting.
    chip_voltage_offset: Setting<Voltage>,

    /// Share of full power allocated by the scheduler.
    scheduled_fraction: f32,

    /// Maximum power fraction allowed by the board and the watch
    /// channel that announces changes.
    power_ceiling: f32,
    power_ceiling_rx: watch::Receiver<f32>,

    /// Last run signal received from the board.
    ///
    /// While set to stop, the thread requests no clock.
    run_signal: RunSignal,

    /// Current chain bring-up and runtime lifecycle state.
    lifecycle: Lifecycle,

    /// Whether turning the chain off failed.
    ///
    /// While set, the telemetry tick retries the off writes each second
    /// until a retry succeeds or bring-up powers the rail again.
    turn_off_failed: bool,

    /// Operating-point mover state (frequency, ramp motion, rail
    /// state).
    mover: Mover,

    /// Last operating-point summary published to the systree.
    published: Declaration,

    /// Whether the scheduler has called `configure()`.
    configured: bool,

    /// Last expected hashrate sent to the scheduler, or `None` before
    /// `configure()` completes its initial declaration.
    declared_hashrate: Option<HashRate>,

    /// Work, job tracking, and per-chip telemetry state.
    work: WorkState,

    /// Task assignment in progress, if any.
    ///
    /// Stored here so a stop or shutdown that interrupts the assignment
    /// can complete its reply.
    assignment: Option<Assignment>,
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per thing the board supplies"
    )]
    fn new(
        thread_attrs: ThreadAttributes,
        config: ChipConfig,
        topology: TopologySpec,
        event_tx: mpsc::Sender<HashThreadEvent>,
        status: Arc<RwLock<HashThreadStatus>>,
        chip_commands: W,
        peripherals: BoardPeripherals,
        reader: Reader,
    ) -> Self {
        let chain = Chain::from_topology(&topology);
        let rail_voltage = peripherals.regulator.voltage();
        let power_ceiling_rx = peripherals.power_ceiling.clone();
        let power_ceiling = clamp_non_negative(*power_ceiling_rx.borrow());
        let sys = thread_attrs.cursor().clone();
        let work = WorkState::new(&config, chain.chip_count(), &sys);
        let chip_voltage_offset = sys.setting_checked(
            "chip_voltage_offset",
            Voltage::default(),
            offset_check(&peripherals.regulator, chain.domain_count()),
        );

        let mut actor = Self {
            config,
            chain,
            event_tx,
            status,
            chip_commands,
            peripherals,
            _reader: reader,
            fault: sys.fault("fault", &thread_attrs.status),
            target_power_fraction: sys.setting_checked(
                "target_power_fraction",
                None,
                within(0.0..=1.0),
            ),
            chip_voltage_offset,
            scheduled_fraction: 1.0,
            power_ceiling,
            power_ceiling_rx,
            // Start in Run so the loop acts on an initial Stop from the
            // board.
            run_signal: RunSignal::Run,
            thread_attrs,
            sys,
            lifecycle: Lifecycle::Off,
            turn_off_failed: false,
            mover: Mover::new(rail_voltage),
            published: Declaration {
                hashrate: HashRate::default(),
                power_fraction: 0.0,
                power_ceiling: 0.0,
            },
            configured: false,
            declared_hashrate: None,
            work,
            assignment: None,
        };
        let initial = actor.declaration();
        actor.publish_declaration(initial);
        actor.published = initial;
        actor
    }

    /// Returns the chip model's voltage curve shifted by the client's
    /// offset, or `None` for a model without a measured curve.
    ///
    /// Both the voltage requests and the power model use this shifted
    /// curve. Computing it from the setting on each call applies a new
    /// offset immediately.
    fn curve(&self) -> Option<VoltageCurve> {
        let offset = self.chip_voltage_offset.get();
        self.config.core_voltage.map(|curve| curve.shifted(offset))
    }

    /// Returns the chip model's configuration with the shifted voltage
    /// curve for the power model.
    fn power_model(&self) -> ChipConfig {
        ChipConfig {
            core_voltage: self.curve(),
            ..self.config.clone()
        }
    }

    /// Runs the actor loop until shutdown or channel closure.
    ///
    /// Handles scheduler commands, board shutdown and run signals,
    /// client settings, regulator events, and demuxed chip responses.
    /// Reset is asserted on startup to establish a known state. Chain
    /// bring-up runs when the scheduler assigns first work.
    ///
    /// Shutdown and board stop signals preempt any active handler.
    /// Shutdown exits the loop and turns the chain off. A stop signal
    /// turns the chain off and keeps the loop running until the board
    /// signals run again.
    ///
    /// A failed bring-up raises the thread's fault and leaves the chain
    /// off until a client clears the fault.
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

        let mut telemetry_ticker = time::interval(Duration::from_secs(1));
        telemetry_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut ramp_ticker = time::interval(RAMP_STEP_INTERVAL);
        ramp_ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        // Subscribe before the loop so a change between setup and the
        // first select wakes the loop instead of being missed.
        let mut client_fraction = self.target_power_fraction.subscribe();
        client_fraction.borrow_and_update();
        let mut board_ceiling = self.power_ceiling_rx.clone();
        self.power_ceiling = clamp_non_negative(*board_ceiling.borrow_and_update());
        let mut voltage_offset = self.chip_voltage_offset.subscribe();
        voltage_offset.borrow_and_update();
        let mut fault = self.fault.subscribe();
        let mut board_signal = self.peripherals.run_signal.clone();
        self.declare_if_changed().await;

        // Set when the board lets a stopped thread run again, handled
        // on the next loop iteration.
        let mut resume = false;

        loop {
            // Each iteration waits for one event and handles it. Racing
            // the iteration against shutdown and board run signals lets
            // either preempt a handler at any await point.
            let signal_change = signal_other_than(self.run_signal, &mut board_signal);
            let turn = async {
                let was_moving = self.mover.motion.is_moving();
                // Re-evaluate the power fraction inside the turn so a
                // new stop signal can preempt any bring-up that
                // follows.
                if mem::take(&mut resume) {
                    self.apply_power_fraction(&mut register_responses).await;
                } else {
                    tokio::select! {
                        // Commands from scheduler
                        cmd = command_rx.recv() => {
                            let Some(cmd) = cmd else {
                                debug!("Thread handle dropped");
                                return ControlFlow::Break(());
                            };
                            match cmd {
                                ThreadCommand::Configure => self.configure().await,

                                ThreadCommand::UpdateTask { new_task, response_tx } => {
                                    self.assign_task(new_task, response_tx, false, &mut register_responses)
                                        .await;
                                    ntime_ticker.reset();
                                }

                                ThreadCommand::ReplaceTask { new_task, response_tx } => {
                                    self.assign_task(new_task, response_tx, true, &mut register_responses)
                                        .await;
                                    ntime_ticker.reset();
                                }

                                ThreadCommand::GoIdle { response_tx } => {
                                    debug!("Going idle");

                                    let old_task = self.work.current_task.take();
                                    self.turn_chain_off().await;
                                    response_tx.send(Ok(old_task)).ok();
                                }

                                ThreadCommand::SetPowerFraction { fraction } => {
                                    self.scheduled_fraction = clamp_fraction(fraction);
                                    self.apply_power_fraction(&mut register_responses).await;
                                }
                            }
                        }

                        // A client's own power fraction for this thread
                        Ok(()) = client_fraction.changed() => {
                            client_fraction.borrow_and_update();
                            self.apply_power_fraction(&mut register_responses).await;
                        }

                        // The board's ceiling on this thread's power
                        Ok(()) = board_ceiling.changed() => {
                            self.power_ceiling = clamp_non_negative(*board_ceiling.borrow_and_update());
                            info!(ceiling = self.power_ceiling, "Board changed the power ceiling");
                            self.apply_power_fraction(&mut register_responses).await;
                        }

                        // A client's offset of the voltage curve
                        Ok(()) = voltage_offset.changed() => {
                            let offset = *voltage_offset.borrow_and_update();
                            info!(%offset, "Client changed the voltage offset");
                            self.apply_power_fraction(&mut register_responses).await;
                        }

                        // A cleared fault lets the thread bring the
                        // chain up again. Raising the fault wakes this
                        // branch too and is ignored.
                        Ok(()) = fault.changed() => {
                            if fault.borrow_and_update().is_none() {
                                info!("Client cleared the fault");
                                self.apply_power_fraction(&mut register_responses).await;
                            }
                        }

                        // Nonce reports from the chips
                        nonce = nonces.recv() => {
                            let Some(nonce) = nonce else {
                                warn!("Chip response stream ended");
                                return ControlFlow::Break(());
                            };
                            self.handle_nonce(nonce).await;
                        }

                        // Unsolicited register responses, logged and
                        // counted
                        response = register_responses.recv() => {
                            let Some(response) = response else {
                                warn!("Chip response stream ended");
                                return ControlFlow::Break(());
                            };
                            self.take_register_response(response);
                        }

                        // Events from the core rail's regulator. The
                        // consumer stays on self because the mover
                        // sends requests through it, and this branch
                        // can await it because no other branch borrows
                        // self.
                        event = self.peripherals.regulator.event() => {
                            self.handle_regulator_event(event, &mut register_responses).await;
                        }

                        _ = telemetry_ticker.tick() => {
                            self.publish_chips();
                            if self.turn_off_failed {
                                debug!("Trying again to turn the chain off");
                                self.turn_off_failed = !self.write_chain_off().await;
                            }
                        }

                        // Step a bring-up or runtime operating-point
                        // move.
                        _ = ramp_ticker.tick(), if self.mover.motion.is_moving() => {
                            match self.step().await {
                                Ok(()) => {
                                    if self.lifecycle == Lifecycle::RampingForVerify
                                        && !self.mover.motion.is_moving()
                                        && self.mover.pll_written
                                    {
                                        if let Err(e) =
                                            self.finish_bring_up(&mut register_responses).await
                                        {
                                            self.handle_failed_start(e).await;
                                        } else {
                                            ntime_ticker.reset();
                                        }
                                    }
                                }
                                Err(e) if self.lifecycle == Lifecycle::RampingForVerify => {
                                    self.handle_failed_start(e).await;
                                }
                                Err(e) => {
                                    error!(error = %e, "Failed to move the chain");
                                }
                            }
                        }

                        // Roll ntime forward each second while hashing.
                        _ = ntime_ticker.tick(), if self.work.current_task.is_some() && self.lifecycle == Lifecycle::Running => {
                            self.roll_ntime().await;
                        }
                    }
                }
                if !was_moving && self.mover.motion.is_moving() {
                    ramp_ticker.reset_immediately();
                }
                // Publish any operating-point changes from this turn.
                self.declare_if_changed().await;
                ControlFlow::Continue(())
            };

            tokio::select! {
                biased;

                // A dropped sender also requests shutdown.
                _ = shutdown_rx.changed() => break,

                // Dropping an in-progress turn is safe. Shutdown and
                // stop both turn the chain off regardless of handler
                // progress. A run signal finds the chain off and
                // re-evaluates and declares its rate.
                signal = signal_change => {
                    self.run_signal = signal;
                    match signal {
                        RunSignal::Stop => self.stop().await,
                        RunSignal::Run => info!("Board lets the thread run again"),
                    }
                    resume = signal == RunSignal::Run;
                }

                flow = turn => {
                    if flow.is_break() {
                        break;
                    }
                }
            }
        }

        // Fail any assignment interrupted by shutdown because this
        // thread can no longer hash the task.
        self.answer_assignment(Err(anyhow!("the thread shut down")));
        self.set_active(false);
        self.disable_chain().await;
        // The board may outlive the thread (for example, when the chip
        // response stream ends), so mark the thread absent in the tree.
        {
            let attrs = &self.thread_attrs;
            let mut gone = attrs.write();
            gone.set(&attrs.status, MemberStatus::Absent);
            gone.set(&attrs.hashrate, HashRate::default());
        }
        debug!("BM13xx thread actor exiting");
    }

    /// Turns the chain off on a board stop signal and declares zero
    /// hashrate while keeping the current task.
    ///
    /// The signal may interrupt a handler at any await point, so this
    /// turns the chain off regardless of `lifecycle`. For example, an
    /// interrupted bring-up may have enabled the rail while `lifecycle`
    /// is still [`Lifecycle::Off`].
    async fn stop(&mut self) {
        info!("Board stopped the thread; turning the chain off");
        self.turn_chain_off().await;

        // Complete an interrupted assignment as if assigned while the
        // chain was off. Returning an error would make the scheduler
        // discard the task and close its share channel.
        if let Some(assignment) = &self.assignment {
            self.work.current_task = Some(assignment.new_task.clone());
            self.answer_assignment(Ok(()));
        }

        self.declare_if_changed().await;
    }

    /// Turns the chain off, clears tracked chip jobs, and marks the
    /// thread inactive.
    ///
    /// If an off write fails, the telemetry tick retries it each second
    /// until it succeeds or bring-up powers the rail again.
    async fn turn_chain_off(&mut self) {
        self.turn_off_failed = !self.disable_chain().await;
        self.lifecycle = Lifecycle::Off;
        self.work.chip_jobs.clear();
        self.set_active(false);
    }

    /// Turns the chain off and resets mover clock state.
    ///
    /// Returns whether the hardware writes succeeded. On an unplugged
    /// board these writes fail and log warnings.
    async fn disable_chain(&mut self) -> bool {
        let off = self.write_chain_off().await;
        self.mover.reset_on_disable();
        off
    }

    /// Asserts chip reset, disables the core rail, and withdraws the
    /// thread's voltage request.
    ///
    /// Idempotent and safe before bring-up. The core rail shuts down
    /// unless another consumer keeps it enabled. Withdrawing the
    /// voltage request allows a client to set a lower maximum while the
    /// chain is off. Returns whether the hardware writes succeeded.
    async fn write_chain_off(&mut self) -> bool {
        let reset = self.peripherals.reset_line.assert().await;
        if let Err(e) = &reset {
            warn!(error = %e, "Failed to assert chip reset");
        }
        let rail = self.peripherals.regulator.disable().await;
        if let Err(e) = &rail {
            warn!(error = %e, "Failed to disable core voltage");
            return false;
        }
        if let Err(e) = self.peripherals.regulator.clear_voltage().await {
            warn!(error = %e, "Failed to withdraw the core voltage request");
            return false;
        }
        self.mover
            .clear_rail_request(self.peripherals.regulator.voltage());
        reset.is_ok()
    }

    /// Declares the thread's expected hashrate to the scheduler,
    /// whether or not it changed.
    async fn configure(&mut self) {
        self.configured = true;
        self.declare_expected_hashrate().await;
    }

    /// Returns the effective share of full power for the thread.
    ///
    /// Uses the client's setting when set, or the scheduler's
    /// allocation otherwise, capped by the board's power ceiling.
    /// Returns `0.0` while the board stop signal or thread fault is
    /// active.
    fn effective_power_fraction(&self) -> f32 {
        if self.run_signal == RunSignal::Stop || self.fault.get().is_some() {
            return 0.0;
        }
        self.target_power_fraction
            .get()
            .unwrap_or(self.scheduled_fraction)
            .min(self.power_ceiling)
    }

    /// Returns the target clock frequency for the chain, or `None`
    /// when off.
    ///
    /// Computes the frequency that draws the effective power fraction
    /// at the actual rail voltage. When another consumer keeps the
    /// rail above the chain's own curve, the same power fraction
    /// yields a lower clock.
    fn target_frequency(&self) -> Option<Frequency> {
        self.power_model().frequency_for_power_fraction(
            self.effective_power_fraction(),
            self.mover.voltage_floor(self.chain.domain_count()),
        )
    }

    /// Returns the frequency used for hashrate reporting, or `None`
    /// when off.
    ///
    /// Uses the target frequency, including while ramping toward it.
    /// When a refused voltage request, unready regulator, or failed
    /// step stops the ramp short, reports the frequency reached.
    fn reported_frequency(&self) -> Option<Frequency> {
        if self.mover.motion.is_short() {
            self.mover.current_freq
        } else {
            self.target_frequency()
        }
    }

    /// Returns the modeled power fraction at
    /// [`Self::reported_frequency`], or `0.0` when off.
    fn reported_power_fraction(&self) -> f32 {
        let Some(freq) = self.reported_frequency() else {
            return 0.0;
        };
        let floor = self.mover.voltage_floor(self.chain.domain_count());
        self.power_model().power_fraction_at(freq, floor)
    }

    /// Publishes a declaration to the thread's systree attributes.
    fn publish_declaration(&self, now: Declaration) {
        let attrs = &self.thread_attrs;
        let mut published = attrs.write();
        published.set(&attrs.hashrate, now.hashrate);
        published.set(&attrs.power_fraction, now.power_fraction);
        published.set(&attrs.power_ceiling, now.power_ceiling);
    }

    /// Returns the expected hashrate at the reported frequency, or
    /// zero when off.
    ///
    /// Scales the chain's nameplate rate linearly by clock frequency.
    fn expected_hashrate(&self) -> HashRate {
        match self.reported_frequency() {
            Some(freq) => {
                let scale = freq.hz() as f64 / self.config.default_freq.hz() as f64;
                let full = self.config.nameplate * self.chain.chip_count();
                HashRate::from_megahashes(full.as_megahashes() * scale)
            }
            None => HashRate::default(),
        }
    }

    /// Builds the current operating-point declaration.
    fn declaration(&self) -> Declaration {
        Declaration {
            hashrate: self.expected_hashrate(),
            power_fraction: self.reported_power_fraction(),
            power_ceiling: self.power_ceiling,
        }
    }

    /// Publishes any changed operating-point attributes to the tree
    /// and notifies the scheduler when the expected hashrate changes
    /// after `configure()`.
    async fn declare_if_changed(&mut self) {
        let now = self.declaration();
        if self.published != now {
            self.publish_declaration(now);
            self.published = now;
        }
        if self.configured && self.declared_hashrate != Some(now.hashrate) {
            if self
                .event_tx
                .send(HashThreadEvent::ExpectedHashRate(now.hashrate))
                .await
                .is_err()
            {
                debug!("Event channel closed while declaring the hashrate");
            }
            self.declared_hashrate = Some(now.hashrate);
        }
    }

    /// Publishes the current operating point to the systree and sends
    /// the expected hashrate to the scheduler.
    ///
    /// Updates `declared_hashrate` only after the send completes so an
    /// interrupted declaration is retried.
    async fn declare_expected_hashrate(&mut self) {
        let now = self.declaration();
        self.publish_declaration(now);
        self.published = now;
        if self
            .event_tx
            .send(HashThreadEvent::ExpectedHashRate(now.hashrate))
            .await
            .is_err()
        {
            debug!("Event channel closed while declaring the hashrate");
        }
        self.declared_hashrate = Some(now.hashrate);
    }

    /// Moves the chain toward the operating point for the effective
    /// power fraction.
    ///
    /// Turns the chain off at zero fraction, starts bring-up when off
    /// with waiting work, or ramps an active chain. A chain stopped
    /// short by a voltage refusal asks the regulator again. A chain
    /// already at its target clock after a voltage offset change ramps
    /// the voltage alone. A failed bring-up raises the thread's fault.
    async fn apply_power_fraction(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) {
        let fraction = self.effective_power_fraction();
        match self.target_frequency() {
            None => {
                if self.lifecycle != Lifecycle::Off {
                    info!(fraction, "Power fraction is zero; holding the chain off");
                    self.turn_chain_off().await;
                }
                // Clear StoppedShort now that the chain is wanted off.
                self.mover.motion = Motion::AtRest;
            }
            Some(target) if self.lifecycle != Lifecycle::Off => {
                if self.mover.motion.is_short() {
                    if Some(target) >= self.mover.current_freq {
                        // Retry the voltage request that the regulator
                        // refused before writing anything to the chain.
                        debug!(
                            fraction,
                            target_mhz = target.mhz(),
                            "Asking again for the voltage the regulator refused"
                        );
                        self.mover.motion = Motion::Moving(Move {
                            wanted: target,
                            progress: Progress::AskingAgain,
                        });
                        return;
                    }
                    self.mover.motion = Motion::AtRest;
                }

                // Compare against a running move's destination rather
                // than the current clock.
                let headed = match self.mover.motion {
                    Motion::Moving(moving) => Some(moving.wanted),
                    Motion::AtRest | Motion::StoppedShort => self.mover.current_freq,
                };
                if headed != Some(target) {
                    info!(
                        fraction,
                        target_mhz = target.mhz(),
                        "Moving the chain to a new operating point"
                    );
                    self.mover.seek(target);
                } else if !self.mover.motion.is_moving() && !self.rail_is_at_the_need_of(target) {
                    // The clock already matches, so ramp only the
                    // voltage to match the shifted curve.
                    debug!(target_mhz = target.mhz(), "Moving the voltage alone");
                    self.mover.motion = Motion::Moving(Move {
                        wanted: target,
                        progress: Progress::UnderWay,
                    });
                }
            }
            // Stay off without work until a task arrives. The
            // operating point is still declared at the end of the turn.
            Some(target) => {
                if self.work.current_task.is_some() {
                    info!(fraction, target_mhz = target.mhz(), "Bringing the chain up");
                    if let Err(e) = self.start_bring_up(target, register_responses).await {
                        self.handle_failed_start(e).await;
                    }
                }
            }
        }
    }

    /// Assigns a new task and sends its first job to the chain.
    ///
    /// Starts chain bring-up asynchronously on the first assignment.
    /// Setting `replace` clears tracked chip jobs and invalidates their
    /// shares. When the chain is off or ramping, stores the task and
    /// replies immediately without blocking the scheduler for bring-up.
    async fn assign_task(
        &mut self,
        new_task: HashTask,
        response_tx: oneshot::Sender<Result<Option<HashTask>>>,
        replace: bool,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) {
        let verb = if replace { "Replacing" } else { "Updating" };
        if let Some(ref old) = self.work.current_task {
            debug!(
                old_job = %old.template.id,
                new_job = %new_task.template.id,
                "{verb} work"
            );
        } else {
            debug!(new_job = %new_task.template.id, "{verb} work from idle");
        }

        if replace {
            // Clear old jobs so shares from the replaced task are
            // ignored.
            self.work.chip_jobs.clear();
        }

        match self.lifecycle {
            Lifecycle::Off => {
                let old_task = self.work.current_task.replace(new_task);
                self.set_active(false);
                // Reply before starting bring-up so the scheduler is
                // never stalled by hardware bring-up delays.
                response_tx.send(Ok(old_task)).ok();
                self.start_bring_up_if_wanted(register_responses).await;
            }
            Lifecycle::RampingForVerify => {
                let old_task = self.work.current_task.replace(new_task);
                debug!("Chain is ramping for verification; updated waiting work");
                response_tx.send(Ok(old_task)).ok();
            }
            Lifecycle::Running => {
                // Store the in-progress assignment so a preempting stop
                // or shutdown can complete its reply.
                self.assignment = Some(Assignment {
                    new_task: new_task.clone(),
                    old_task: self.work.current_task.clone(),
                    response_tx,
                });

                // Send the task's first job before storing
                // `current_task` so a failed send does not orphan the
                // task on ntime_ticker.
                if let Err(e) = self.send_job(&new_task).await {
                    error!(error = %e, "Failed to send first job to chip");
                    if replace {
                        self.work.current_task = None;
                        self.set_active(false);
                    }
                    self.answer_assignment(Err(e));
                    return;
                }
                self.work.current_task = Some(new_task);
                if replace {
                    debug!("Sent first job to chip (old work invalidated)");
                } else {
                    debug!("Sent first job to chip");
                }

                self.set_active(true);
                self.answer_assignment(Ok(()));
            }
        }
    }

    /// Replies to the in-progress task assignment, if one exists.
    ///
    /// On success, returns the task that the new assignment replaced.
    fn answer_assignment(&mut self, result: Result<()>) {
        if let Some(assignment) = self.assignment.take() {
            let result = result.map(|()| assignment.old_task);
            assignment.response_tx.send(result).ok();
        }
    }

    /// Handles an event from the core rail's regulator.
    ///
    /// A rail voltage change can alter the target frequency for the
    /// current power fraction, prompting an active chain to move. A
    /// request change may lift a limit that stopped the chain short, so
    /// a stopped-short chain asks again. A `Ready` event starts a chain
    /// that waited on the regulator or restarts an active chain whose
    /// rail was reset.
    async fn handle_regulator_event(
        &mut self,
        event: regulator::Event,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) {
        let target = self.target_frequency();
        let ask_again = match event {
            regulator::Event::VoltageChanged(rail) => {
                trace!(%rail, "Another consumer moved the core rail");
                self.mover.rail_voltage = rail;
                false
            }
            // RequestsChanged also covers lagged events, including
            // voltage changes.
            regulator::Event::RequestsChanged => {
                self.mover.rail_voltage = self.peripherals.regulator.voltage();
                self.mover.motion.is_short()
            }
            // `Regulator::sync()` resets consumer enable state after
            // power loss or re-initialization. A chain that was off
            // because the regulator was not ready starts now. A chain
            // that was active lost its core rail and needs a fresh
            // bring-up from reset.
            regulator::Event::Ready => {
                self.mover.rail_voltage = self.peripherals.regulator.voltage();
                if self.lifecycle != Lifecycle::Off {
                    info!("Core rail regulator became ready again; restarting active chain");
                    self.turn_chain_off().await;
                    self.declare_expected_hashrate().await;
                    true
                } else {
                    self.mover.motion.is_short()
                }
            }
        };

        // Keep an off chain off. A new target alone does not trigger
        // bring-up.
        let replanned = self.target_frequency() != target;
        if ask_again || (replanned && self.lifecycle != Lifecycle::Off) {
            self.apply_power_fraction(register_responses).await;
        }
    }

    /// Updates the shared active flag.
    fn set_active(&self, is_active: bool) {
        self.status.write().unwrap().is_active = is_active;
    }
}

/// Operating-point summary published by a thread.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Declaration {
    hashrate: HashRate,
    power_fraction: f32,
    power_ceiling: f32,
}

/// Task assignment in progress.
struct Assignment {
    /// Task assigned by the scheduler.
    new_task: HashTask,

    /// Previous task returned to the scheduler on success.
    old_task: Option<HashTask>,

    /// Reply channel awaited by the scheduler.
    response_tx: oneshot::Sender<Result<Option<HashTask>>>,
}

/// Fault condition for a BM13xx thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadFault {
    /// Chain bring-up failed and the thread turned the chain off.
    StartFailed,
}

impl AttributeValue for ThreadFault {
    fn to_json(&self) -> Value {
        match self {
            Self::StartFailed => "start_failed",
        }
        .into()
    }
}

/// Returns the validator for a thread's `chip_voltage_offset` setting.
///
/// Rejects offsets larger in magnitude than the board's per-chip
/// voltage span to catch values entered in millivolts. Hardware
/// voltage protection stays with the regulator, which raises requests
/// below its minimum and refuses requests above its maximum.
fn offset_check(
    regulator: &regulator::Consumer,
    domains: usize,
) -> impl Fn(&Voltage) -> Result<(), String> + use<> {
    let (lowest, highest) = regulator.constraints().voltage.clone().into_inner();
    let span = Voltage::from_uv((highest.uv() - lowest.uv()) / domains.max(1) as i64);
    move |offset| {
        if offset.uv().abs() > span.uv() {
            Err(format!(
                "{offset} is further from zero than the {span} between the board's voltage \
                 limits for one chip"
            ))
        } else {
            Ok(())
        }
    }
}

/// Clamps a power ceiling to a finite non-negative value.
fn clamp_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Clamps a scheduled power fraction into `0.0..=1.0`, mapping
/// non-finite values to `0.0`.
fn clamp_fraction(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Waits until the board's run signal differs from `acted_on` and
/// returns the new signal.
///
/// If the board drops its sender, the last signal stays in force and
/// this future stays pending.
async fn signal_other_than(
    acted_on: RunSignal,
    board_signal: &mut watch::Receiver<RunSignal>,
) -> RunSignal {
    let other = board_signal
        .wait_for(|signal| *signal != acted_on)
        .await
        .map(|signal| *signal);
    match other {
        Ok(signal) => signal,
        Err(_) => future::pending().await,
    }
}
