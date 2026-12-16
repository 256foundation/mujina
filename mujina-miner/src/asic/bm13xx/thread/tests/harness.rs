//! Shared mocks, fixtures, and helpers for BM13xx thread tests.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{Result, bail};
use async_trait::async_trait;
use futures::{Sink, stream, stream::Stream};
use tokio::sync::{mpsc, watch};
use tokio::time::{self, Duration};

use super::super::mover::{RAMP_STEP_INTERVAL, VOLTAGE_LEAD};
use super::super::{Actor, BM13xxThread};
use crate::asic::bm13xx::chip_config::{self, ChipConfig};
use crate::asic::bm13xx::command::{
    ChipCommandSink, Destination, JobCommand, ReadRegister, RegisterCommand, SinkError,
    WriteRegister,
};
use crate::asic::bm13xx::peripherals::{BoardPeripherals, ResetLine, RunSignal};
use crate::asic::bm13xx::reader::Reader;
use crate::asic::bm13xx::register::{
    ChipId, ChipModel, CoreRegisterValue, HashCountingNumber, PllDivider, Register, RegisterAddress,
};
use crate::asic::bm13xx::response::{NonceResponse, RegisterResponse, Response};
use crate::asic::bm13xx::topology::TopologySpec;
use crate::asic::hash_thread::{HashTask, HashThread, HashThreadEvent, ThreadAttributes};
use crate::config::{Configuration, Location};
use crate::regulator::{
    Constraints, Consumer, Driver, DriverError, RampRate, Regulator, RegulatorAttributes,
};
use crate::systree::{AttributeValue, Cursor, Selector, Tree, Unconfigured, WriteError};
use crate::types::{Difficulty, Frequency, HashRate, Voltage};

/// Upper limit of the test regulator, well above any test chain's
/// demand.
pub(super) const RAIL_TOP: Voltage = Voltage::from_volts(10.0);

/// Chips on the mock chain, each in its own voltage domain.
pub(super) const MOCK_CHIPS: usize = 2;

pub(super) const LEAD_MS: u64 = VOLTAGE_LEAD.as_millis() as u64;
pub(super) const STEP_MS: u64 = RAMP_STEP_INTERVAL.as_millis() as u64;

/// Timestamp well after bring-up settles on the actor's ramp ticks.
pub(super) const SETTLED_MS: u64 = 200 * STEP_MS;

/// Sink that accepts and discards all commands.
pub(super) struct NullSink;

impl Sink<RegisterCommand> for NullSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: RegisterCommand) -> Result<(), io::Error> {
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl Sink<JobCommand> for NullSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

/// Sink that is never ready, parking the first send forever.
pub(super) struct StallSink;

impl Sink<RegisterCommand> for StallSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }

    fn start_send(self: Pin<&mut Self>, _: RegisterCommand) -> Result<(), io::Error> {
        unreachable!("poll_ready never succeeds")
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }
}

impl Sink<JobCommand> for StallSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }

    fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
        unreachable!("poll_ready never succeeds")
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Pending
    }
}

/// Sink that records register commands and discards job commands.
#[derive(Default)]
pub(super) struct RecordingSink {
    pub(super) registers: Vec<RegisterCommand>,
}

impl Sink<RegisterCommand> for RecordingSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: RegisterCommand) -> Result<(), io::Error> {
        self.registers.push(item);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl Sink<JobCommand> for RecordingSink {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

/// Peripheral states observed by the tests.
#[derive(Clone)]
pub(super) struct PeripheralFlags {
    pub(super) reset_asserted: Arc<AtomicBool>,
    /// Whether a write that asserts the chips' reset fails.
    pub(super) reset_fails: Arc<AtomicBool>,
    /// Whether the output of the regulator chip is on.
    pub(super) rail_on: Arc<AtomicBool>,
    /// Whether the regulator chip fails a write of its set point.
    pub(super) rail_fails: Arc<AtomicBool>,
    /// Whether the regulator chip fails a write that turns its
    /// output off.
    pub(super) rail_off_fails: Arc<AtomicBool>,
    /// Whether the regulator chip is not ready for a write, as
    /// a chip without its input supply is.
    pub(super) rail_not_ready: Arc<AtomicBool>,
    /// Whether the chips of the mock chain answer no read.
    pub(super) chips_silent: Arc<AtomicBool>,
    /// Chip model reported during enumeration by the mock chain.
    pub(super) reported_model: Arc<Mutex<ChipModel>>,
    /// Unsolicited core register reports sent by the mock chain on
    /// each clock write.
    pub(super) reports_per_clock: Arc<AtomicUsize>,
    /// Whether a write of the clock to the mock chain fails.
    pub(super) clock_writes_fail: Arc<AtomicBool>,
    /// Core rail regulator wrapping a mock chip.
    pub(super) regulator: Regulator,
    /// The board's end of the power ceiling.
    pub(super) power_ceiling: Arc<watch::Sender<f32>>,
    /// The board's end of the stop and run signal.
    pub(super) run_signal: Arc<watch::Sender<RunSignal>>,
    /// What the thread did to the chain.
    pub(super) log: ChainLog,
}

impl Default for PeripheralFlags {
    fn default() -> Self {
        Self::with_limits(Voltage::default()..=RAIL_TOP)
    }
}

impl PeripheralFlags {
    /// Returns the states of a board whose regulator may give
    /// the voltages in `limits`.
    pub(super) fn with_limits(limits: std::ops::RangeInclusive<Voltage>) -> Self {
        let rail_on = Arc::<AtomicBool>::default();
        let rail_fails = Arc::<AtomicBool>::default();
        let rail_off_fails = Arc::<AtomicBool>::default();
        let rail_not_ready = Arc::<AtomicBool>::default();
        let log = ChainLog::new();
        let chip = MockRegulatorChip {
            rail_on: rail_on.clone(),
            fails: rail_fails.clone(),
            off_fails: rail_off_fails.clone(),
            not_ready: rail_not_ready.clone(),
            log: log.clone(),
        };
        // The regulator adds no wait of its own, so the times in
        // the log are the thread's.
        let constraints = Constraints {
            voltage: limits,
            ramp_rate: RampRate::INSTANT,
            turn_on_time: Duration::ZERO,
        };
        Self {
            reset_asserted: Arc::default(),
            reset_fails: Arc::default(),
            rail_on,
            rail_fails,
            rail_off_fails,
            rail_not_ready,
            chips_silent: Arc::default(),
            reported_model: Arc::new(Mutex::new(ChipModel::BM1370)),
            reports_per_clock: Arc::default(),
            clock_writes_fail: Arc::default(),
            regulator: Regulator::new(Box::new(chip), constraints),
            power_ceiling: Arc::new(watch::channel(1.0).0),
            run_signal: Arc::new(watch::channel(RunSignal::Run).0),
            log,
        }
    }
}

/// Single hardware action observed by the test mocks.
///
/// Rail and clock writes include the timestamp in milliseconds since
/// the test started. Sweep deadline writes record only their position
/// in the sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Did {
    ResetAsserted,
    ResetReleased,
    RailEnabled,
    RailDisabled,
    Rail(u64, Voltage),
    Clock(u64, PllDivider),
    Deadline(HashCountingNumber),
}

/// The record of what the thread did to the chain, in order,
/// shared by the mocks that see it.
#[derive(Clone)]
pub(super) struct ChainLog {
    began: time::Instant,
    entries: Arc<Mutex<Vec<Did>>>,
}

impl ChainLog {
    pub(super) fn new() -> Self {
        Self {
            began: time::Instant::now(),
            entries: Arc::default(),
        }
    }

    /// Returns the milliseconds since the test began.
    pub(super) fn now_ms(&self) -> u64 {
        self.began.elapsed().as_millis() as u64
    }

    /// Waits until `ms` milliseconds after the test began.
    pub(super) async fn at(&self, ms: u64) {
        time::sleep_until(self.began + Duration::from_millis(ms)).await;
    }

    pub(super) fn push(&self, did: Did) {
        self.entries.lock().unwrap().push(did);
    }

    /// Returns what was recorded since the last call.
    pub(super) fn take(&self) -> Vec<Did> {
        std::mem::take(&mut self.entries.lock().unwrap())
    }
}

pub(super) struct MockResetLine(pub(super) PeripheralFlags);

#[async_trait]
impl ResetLine for MockResetLine {
    async fn assert(&mut self) -> Result<()> {
        if self.0.reset_fails.load(Ordering::SeqCst) {
            bail!("the reset line did not answer");
        }
        self.0.reset_asserted.store(true, Ordering::SeqCst);
        self.0.log.push(Did::ResetAsserted);
        Ok(())
    }

    async fn release(&mut self) -> Result<()> {
        self.0.reset_asserted.store(false, Ordering::SeqCst);
        self.0.log.push(Did::ResetReleased);
        Ok(())
    }
}

/// A regulator chip that records what its driver wrote.
struct MockRegulatorChip {
    rail_on: Arc<AtomicBool>,
    fails: Arc<AtomicBool>,
    off_fails: Arc<AtomicBool>,
    not_ready: Arc<AtomicBool>,
    log: ChainLog,
}

impl MockRegulatorChip {
    fn ready(&self) -> Result<(), DriverError> {
        if self.not_ready.load(Ordering::SeqCst) {
            return Err(DriverError::NotReady);
        }
        Ok(())
    }
}

#[async_trait]
impl Driver for MockRegulatorChip {
    async fn set_voltage(&mut self, voltage: Voltage) -> Result<(), DriverError> {
        self.ready()?;
        if self.fails.load(Ordering::SeqCst) {
            return Err(DriverError::Failed(anyhow::anyhow!(
                "the bus did not answer"
            )));
        }
        self.log.push(Did::Rail(self.log.now_ms(), voltage));
        Ok(())
    }

    async fn enable(&mut self) -> Result<(), DriverError> {
        self.ready()?;
        self.rail_on.store(true, Ordering::SeqCst);
        self.log.push(Did::RailEnabled);
        Ok(())
    }

    async fn disable(&mut self) -> Result<(), DriverError> {
        self.ready()?;
        if self.off_fails.load(Ordering::SeqCst) {
            return Err(DriverError::Failed(anyhow::anyhow!(
                "the bus did not answer"
            )));
        }
        self.rail_on.store(false, Ordering::SeqCst);
        self.log.push(Did::RailDisabled);
        Ok(())
    }
}

/// Sink that emulates a BM13xx chip chain.
///
/// Records clock and sweep deadline writes and answers register reads
/// with the last written value. When `silent` is set, ignores all
/// reads.
pub(super) struct MockChain {
    log: ChainLog,
    silent: Arc<AtomicBool>,
    reported_model: Arc<Mutex<ChipModel>>,
    /// Unsolicited core register reports sent by the first chip on
    /// each clock write.
    reports_per_clock: Arc<AtomicUsize>,
    /// Whether a write of the clock fails.
    clock_writes_fail: Arc<AtomicBool>,
    written: Vec<Register>,
    replies: mpsc::UnboundedSender<Response>,
}

impl MockChain {
    fn reply(&self, chip_address: u8, register: Register) {
        let response = RegisterResponse {
            chip_address,
            register,
        };
        self.replies.send(Response::ReadRegister(response)).ok();
    }
}

impl Sink<RegisterCommand> for MockChain {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, command: RegisterCommand) -> Result<(), io::Error> {
        let silent = self.silent.load(Ordering::SeqCst);
        match command {
            RegisterCommand::WriteRegister(WriteRegister {
                register: Register::PllDivider(_),
                ..
            }) if self.clock_writes_fail.load(Ordering::SeqCst) => {
                return Err(io::Error::other("the chain did not take the clock"));
            }
            RegisterCommand::WriteRegister(WriteRegister { register, .. }) => {
                match register {
                    Register::PllDivider(pll) => {
                        self.log.push(Did::Clock(self.log.now_ms(), pll));
                        for _ in 0..self.reports_per_clock.load(Ordering::SeqCst) {
                            let report = CoreRegisterValue::decode([0; 4]);
                            self.reply(0, Register::CoreRegisterValue(report));
                        }
                    }
                    Register::HashCountingNumber(deadline) => {
                        self.log.push(Did::Deadline(deadline));
                    }
                    _ => {}
                }
                self.written
                    .retain(|old| old.address() != register.address());
                self.written.push(register);
            }
            RegisterCommand::ReadRegister(_) if silent => {}
            RegisterCommand::ReadRegister(ReadRegister {
                destination: Destination::Broadcast,
                register_address: RegisterAddress::ChipId,
            }) => {
                for _ in 0..MOCK_CHIPS {
                    let id = ChipId {
                        model: *self.reported_model.lock().unwrap(),
                        unknown: 0,
                        address: 0,
                    };
                    self.reply(0, Register::ChipId(id));
                }
            }
            RegisterCommand::ReadRegister(ReadRegister {
                destination: Destination::Chip(address),
                register_address,
            }) => {
                let written = self
                    .written
                    .iter()
                    .find(|register| register.address() == register_address);
                match written.cloned() {
                    // A healthy chip reports its PLL locked
                    Some(Register::PllDivider(pll)) => {
                        let pll = PllDivider {
                            locked: true,
                            ..pll
                        };
                        self.reply(address, Register::PllDivider(pll));
                    }
                    Some(register) => self.reply(address, register),
                    None => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

impl Sink<JobCommand> for MockChain {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

pub(super) fn spawn_thread<R, W>(
    chip_responses: R,
    chip_commands: W,
) -> (BM13xxThread, watch::Sender<()>, PeripheralFlags)
where
    R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
    W: ChipCommandSink + Unpin + Send + 'static,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    let sys = Tree::new(Arc::new(Unconfigured)).root();
    spawn_thread_in(
        &sys.child("threads").child("0"),
        chip_responses,
        chip_commands,
    )
}

pub(super) fn spawn_thread_in<R, W>(
    sys: &Cursor,
    chip_responses: R,
    chip_commands: W,
) -> (BM13xxThread, watch::Sender<()>, PeripheralFlags)
where
    R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
    W: ChipCommandSink + Unpin + Send + 'static,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    let flags = PeripheralFlags::default();
    let (thread, shutdown_tx) = spawn_thread_with(
        &flags,
        sys,
        TopologySpec::single_domain(1),
        chip_responses,
        chip_commands,
    );
    (thread, shutdown_tx, flags)
}

pub(super) fn spawn_thread_with<R, W>(
    flags: &PeripheralFlags,
    sys: &Cursor,
    topology: TopologySpec,
    chip_responses: R,
    chip_commands: W,
) -> (BM13xxThread, watch::Sender<()>)
where
    R: Stream<Item = Result<Response, std::io::Error>> + Unpin + Send + 'static,
    W: ChipCommandSink + Unpin + Send + 'static,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: flags.regulator.consumer("thread"),
        power_ceiling: flags.power_ceiling.subscribe(),
        run_signal: flags.run_signal.subscribe(),
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(());

    let thread = BM13xxThread::new(
        "test".into(),
        ThreadAttributes::attach(sys),
        chip_config::bm1370(),
        topology,
        chip_responses,
        chip_commands,
        peripherals,
        shutdown_rx,
    );

    (thread, shutdown_tx)
}

/// Builds a minimal task for driving the actor.
pub(super) fn test_task() -> HashTask {
    use crate::asic::bm13xx::test_data::esp_miner_job;
    use crate::job_source::{GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate};

    let template = Arc::new(JobTemplate {
        id: "test".into(),
        prev_blockhash: *esp_miner_job::wire_tx::PREV_BLOCKHASH,
        version: VersionTemplate::new(*esp_miner_job::wire_tx::VERSION, GeneralPurposeBits::full())
            .expect("Valid version template"),
        bits: *esp_miner_job::wire_tx::NBITS,
        share_target: crate::types::Difficulty::from(100_u64).to_target(),
        time: *esp_miner_job::wire_tx::NTIME,
        merkle_root: MerkleRootKind::Fixed(*esp_miner_job::wire_tx::MERKLE_ROOT),
    });
    let (share_tx, _share_rx) = mpsc::channel(1);

    HashTask {
        template,
        extranonce_range: None,
        extranonce: None,
        share_target: crate::types::Difficulty::from(100_u64).to_target(),
        ntime: *esp_miner_job::wire_tx::NTIME,
        share_tx,
    }
}

/// Spawns a thread on a mock chain and returns the record of
/// what the thread does to it.
pub(super) fn spawn_thread_on_mock_chain() -> (BM13xxThread, watch::Sender<()>, ChainLog) {
    let (thread, shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    (thread, shutdown_tx, flags.log)
}

/// Spawns a thread on a mock chain, and also returns the
/// regulator the thread is a consumer of.
pub(super) fn spawn_thread_on_mock_chain_and_regulator()
-> (BM13xxThread, watch::Sender<()>, ChainLog, Regulator) {
    let (thread, shutdown_tx, flags) = spawn_thread_on_mock_chain_in(&thread_cursor());
    (thread, shutdown_tx, flags.log, flags.regulator)
}

/// Returns a place for a thread in a tree of its own.
pub(super) fn thread_cursor() -> Cursor {
    let root = Tree::new(Arc::new(Unconfigured)).root();
    root.child("threads").child("0")
}

/// Spawns a thread on a mock chain at `sys`, and returns the
/// peripheral states with the record of what the thread does.
pub(super) fn spawn_thread_on_mock_chain_in(
    sys: &Cursor,
) -> (BM13xxThread, watch::Sender<()>, PeripheralFlags) {
    let flags = PeripheralFlags::default();
    let (thread, shutdown_tx) = spawn_thread_on_mock_chain_with(&flags, sys);
    (thread, shutdown_tx, flags)
}

/// Spawns a thread on a mock chain at `sys`, on a board with
/// the peripherals of `flags`.
pub(super) fn spawn_thread_on_mock_chain_with(
    flags: &PeripheralFlags,
    sys: &Cursor,
) -> (BM13xxThread, watch::Sender<()>) {
    let (replies, mut replies_rx) = mpsc::unbounded_channel();
    let chain = MockChain {
        log: flags.log.clone(),
        silent: flags.chips_silent.clone(),
        reported_model: flags.reported_model.clone(),
        reports_per_clock: flags.reports_per_clock.clone(),
        clock_writes_fail: flags.clock_writes_fail.clone(),
        written: Vec::new(),
        replies,
    };
    spawn_thread_with(
        flags,
        sys,
        TopologySpec::individual_domains(MOCK_CHIPS, false),
        stream::poll_fn(move |cx| replies_rx.poll_recv(cx).map(|reply| reply.map(Ok))),
        chain,
    )
}

/// Waits until the thread's async bring-up finishes and the chain is
/// active.
pub(super) async fn wait_active(thread: &BM13xxThread) {
    for _ in 0..2_000 {
        if thread.status().is_active {
            return;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    panic!("thread did not become active within 20s");
}

/// Brings the mock chain up at `fraction` of full power and
/// forgets what bring-up did to it.
pub(super) async fn bring_up(thread: &mut BM13xxThread, log: &ChainLog, fraction: f32) {
    thread.configure().await.unwrap();
    thread.set_power_fraction(fraction).await.unwrap();
    thread.update_task(test_task()).await.unwrap();
    wait_active(thread).await;
    log.take();
}

/// Returns the clock the mock chain runs at for a power fraction.
pub(super) fn clock_at(fraction: f32) -> Frequency {
    chip_config::bm1370()
        .frequency_for_power_fraction(fraction, None)
        .unwrap()
}

/// Returns the sequence of clocks visited from `from` to `to`,
/// inclusive.
///
/// Consecutive entries are one ramp step apart, with a shorter final
/// step onto `to` when needed.
pub(super) fn clocks(from: Frequency, to: Frequency) -> Vec<Frequency> {
    let step = chip_config::bm1370().ramp_step.hz();
    let mut hz = from.hz();
    let mut clocks = vec![from];
    while hz != to.hz() {
        hz = if hz < to.hz() {
            (hz + step).min(to.hz())
        } else {
            hz.saturating_sub(step).max(to.hz())
        };
        clocks.push(Frequency::from_hz(hz));
    }
    clocks
}

/// Returns the rail voltage the mock chain needs at `freq`.
pub(super) fn rail_need(freq: Frequency) -> Voltage {
    let curve = chip_config::bm1370().core_voltage.unwrap();
    let per_chip = curve.voltage_at(freq).volts();
    Voltage::from_volts(per_chip * MOCK_CHIPS as f32)
}

/// Returns the write that sets the mock chain's rail for `freq`.
pub(super) fn rail(at_ms: u64, freq: Frequency) -> Did {
    Did::Rail(at_ms, rail_need(freq))
}

/// Returns the write that sets the clock to `freq`.
pub(super) fn clock(at_ms: u64, freq: Frequency) -> Did {
    Did::Clock(at_ms, chip_config::bm1370().calculate_pll(freq).unwrap())
}

/// Returns the write of the sweep deadline sized for `freq`.
pub(super) fn deadline(freq: Frequency) -> Did {
    let config = chip_config::bm1370();
    let pll = config.calculate_pll(freq).unwrap();
    Did::Deadline(config.hash_counting_number(pll, MOCK_CHIPS))
}

/// Returns the writes of a runtime rising move from `clocks[0]` to
/// `*clocks.last()`, stepping directly into `clocks[1..]` without
/// rewriting `clocks[0]`.
pub(super) fn rising_steps(clocks: &[Frequency], at_ms: u64, apart_ms: u64) -> Vec<Did> {
    let mut writes = Vec::new();
    for (i, &freq) in clocks[1..].iter().enumerate() {
        let at = at_ms + i as u64 * apart_ms;
        writes.push(rail(at, freq));
        writes.push(clock(at + LEAD_MS, freq));
    }
    writes
}

/// Returns the writes of a runtime falling move from `clocks[0]` to
/// `*clocks.last()`, stepping directly into `clocks[1..]` without
/// rewriting `clocks[0]`.
pub(super) fn falling_steps(clocks: &[Frequency], at_ms: u64, apart_ms: u64) -> Vec<Did> {
    let mut writes = Vec::new();
    for (i, &freq) in clocks[1..].iter().enumerate() {
        let at = at_ms + i as u64 * apart_ms;
        writes.push(clock(at, freq));
        writes.push(rail(at + LEAD_MS, freq));
    }
    writes
}

/// Returns the writes of a bring-up rising ramp through `clocks`.
///
/// Starts at `at_ms` with `apart_ms` between steps. Each step writes
/// the rail voltage, then writes the clock after `LEAD_MS`. The first
/// step writes only the reset clock because the rail is already set
/// for it.
pub(super) fn rising(clocks: &[Frequency], at_ms: u64, apart_ms: u64) -> Vec<Did> {
    let mut writes = Vec::new();
    for (i, &freq) in clocks.iter().enumerate() {
        let at = at_ms + i as u64 * apart_ms;
        if i > 0 {
            writes.push(rail(at, freq));
        }
        writes.push(clock(at + LEAD_MS, freq));
    }
    writes
}

/// Splits a bring-up's record at the release of reset, and
/// counts the times after it from the start of the ramp's first
/// transition, a lead before the first clock write.
pub(super) fn split_at_reset_release(did: Vec<Did>) -> (Vec<Did>, Vec<Did>) {
    let release = did
        .iter()
        .position(|did| *did == Did::ResetReleased)
        .expect("bring-up releases reset");
    let after = &did[release + 1..];
    let base = after
        .iter()
        .find_map(|did| match did {
            Did::Clock(at, _) => Some(*at - LEAD_MS),
            _ => None,
        })
        .unwrap_or(0);
    let after = after
        .iter()
        .map(|did| match *did {
            Did::Rail(at, voltage) => Did::Rail(at - base, voltage),
            Did::Clock(at, pll) => Did::Clock(at - base, pll),
            other => other,
        })
        .collect();
    (did[..release].to_vec(), after)
}

/// Returns the writes that turn the mock chain off at `at_ms`.
///
/// Asserts reset, disables the rail output, and withdraws the voltage
/// request so the set point drops to the board's minimum.
pub(super) fn turn_off(at_ms: u64) -> [Did; 3] {
    [
        Did::ResetAsserted,
        Did::RailDisabled,
        Did::Rail(at_ms, Voltage::default()),
    ]
}

/// Returns whether a record ends with the writes that turn the
/// mock chain off, at any time.
pub(super) fn ends_with_turn_off(did: &[Did]) -> bool {
    match did.last() {
        Some(&Did::Rail(at_ms, _)) => did.ends_with(&turn_off(at_ms)),
        _ => false,
    }
}

/// Has another consumer of the regulator cap the rail at what
/// the mock chain needs at `freq`, and returns that consumer.
pub(super) async fn cap_rail_at(regulator: &Regulator, freq: Frequency) -> Consumer {
    let mut cap = regulator.consumer("cap");
    cap.set_voltage(Voltage::default()..=rail_need(freq))
        .await
        .unwrap();
    cap
}

/// Returns a clock part way up the ramp from a fifth of full
/// power to full power.
pub(super) fn part_way() -> Frequency {
    let ramp = clocks(clock_at(0.2), clock_at(1.0));
    ramp[ramp.len() / 2]
}

/// Brings the mock chain up at 0.2 power, caps the rail at `top`, and
/// requests full power at [`SETTLED_MS`].
///
/// Returns the capping consumer after the chain settles and clears
/// prior log entries.
pub(super) async fn stop_short_at(
    thread: &mut BM13xxThread,
    flags: &PeripheralFlags,
    top: Frequency,
) -> Consumer {
    bring_up(thread, &flags.log, 0.2).await;
    let cap = cap_rail_at(&flags.regulator, top).await;
    flags.log.at(SETTLED_MS).await;
    thread.set_power_fraction(1.0).await.unwrap();
    flags.log.at(2 * SETTLED_MS).await;
    flags.log.take();
    cap
}

/// Returns the writes for resuming a stopped-short move from
/// `clocks[0]` toward `wanted`.
///
/// Starts at `at_ms` with the next clock step and writes the sweep
/// deadline for `wanted` after the regulator grants the voltage.
pub(super) fn going_on(clocks: &[Frequency], at_ms: u64, wanted: Frequency) -> Vec<Did> {
    let mut writes = Vec::new();
    for (i, &freq) in clocks[1..].iter().enumerate() {
        let at = at_ms + i as u64 * STEP_MS;
        writes.push(rail(at, freq));
        if i == 0 {
            writes.push(deadline(wanted));
        }
        writes.push(clock(at + LEAD_MS, freq));
    }
    writes
}

/// Waits for the next rate the thread declares.
pub(super) async fn next_declared(events: &mut mpsc::Receiver<HashThreadEvent>) -> HashRate {
    loop {
        match events.recv().await {
            Some(HashThreadEvent::ExpectedHashRate(rate)) => return rate,
            Some(_) => {}
            None => panic!("the thread declares its hashrate"),
        }
    }
}

/// Returns the rate the thread declared last, if it declared
/// one since the last call.
pub(super) fn last_declared(events: &mut mpsc::Receiver<HashThreadEvent>) -> Option<HashRate> {
    let mut last = None;
    while let Ok(event) = events.try_recv() {
        if let HashThreadEvent::ExpectedHashRate(rate) = event {
            last = Some(rate);
        }
    }
    last
}

/// Returns an actor on a chain of one chip, for a test that
/// calls its parts without running it.
pub(super) fn idle_actor(flags: &PeripheralFlags) -> Actor<NullSink> {
    idle_actor_at(flags, &thread_cursor())
}

/// Returns such an actor at a place in a tree.
pub(super) fn idle_actor_at(flags: &PeripheralFlags, sys: &Cursor) -> Actor<NullSink> {
    let chain = TopologySpec::single_domain(1);
    idle_actor_with(flags, sys, chip_config::bm1370(), chain)
}

/// Returns an actor of a chip model on a chain, at a place in a
/// tree.
pub(super) fn idle_actor_with(
    flags: &PeripheralFlags,
    sys: &Cursor,
    config: ChipConfig,
    topology: TopologySpec,
) -> Actor<NullSink> {
    let (event_tx, _) = mpsc::channel(1);
    let (reader, _) = Reader::spawn(stream::pending::<Result<Response, io::Error>>());
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: flags.regulator.consumer("thread"),
        power_ceiling: flags.power_ceiling.subscribe(),
        run_signal: flags.run_signal.subscribe(),
    };
    Actor::new(
        ThreadAttributes::attach(sys),
        config,
        topology,
        event_tx,
        Arc::default(),
        NullSink,
        peripherals,
        reader,
    )
}

/// Returns a task whose merkle root the thread computes, so
/// that it hashes the nonces reported for it.
pub(super) fn task_with_a_coinbase() -> HashTask {
    use crate::job_source::test_blocks::block_881423;
    use crate::job_source::{
        ExtranonceRange, GeneralPurposeBits, JobTemplate, MerkleRootKind, MerkleRootTemplate,
        VersionTemplate,
    };

    let extranonce = block_881423::EXTRANONCE;
    let version = block_881423::VERSION.to_consensus() as u32 & !0x1fff_e000;
    let template = Arc::new(JobTemplate {
        id: "coinbase".into(),
        prev_blockhash: *block_881423::PREV_BLOCKHASH,
        version: VersionTemplate::new(
            bitcoin::block::Version::from_consensus(version as i32),
            GeneralPurposeBits::full(),
        )
        .unwrap(),
        bits: *block_881423::BITS,
        share_target: Difficulty::from(1_u64 << 40).to_target(),
        time: block_881423::TIME,
        merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
            coinbase_prefix: block_881423::coinbase_prefix_bytes().to_vec(),
            extranonce_prefix: block_881423::extranonce_prefix_bytes().to_vec(),
            extranonce_range: ExtranonceRange::full(extranonce.width()).unwrap(),
            coinbase_suffix: block_881423::coinbase_suffix_bytes().to_vec(),
            merkle_branches: block_881423::MERKLE_BRANCHES.clone(),
        }),
    });
    let (share_tx, _share_rx) = mpsc::channel(1);
    HashTask {
        template,
        extranonce_range: None,
        extranonce: Some(extranonce),
        share_target: Difficulty::from(1_u64 << 40).to_target(),
        ntime: block_881423::TIME,
        share_tx,
    }
}

/// Returns a nonce report for the [`task_with_a_coinbase`] block with
/// low bits toggled by `flip`.
///
/// A BM1362 encodes its chip address in the reported nonce.
pub(super) fn solution_report(job_id: u8, flip: u32) -> NonceResponse {
    use crate::job_source::test_blocks::block_881423;

    let rolled = (block_881423::VERSION.to_consensus() as u32 >> 13) as u16;
    NonceResponse {
        nonce: (block_881423::NONCE.swap_bytes() ^ flip).swap_bytes(),
        job_id,
        version: crate::job_source::GeneralPurposeBits::new(rolled),
        excess_difficulty: 0,
        subcore_id: 0,
    }
}

/// A thread on a mock chain, on a board in a tree that a client
/// can write, with the client's bounds on the core rail
/// followed.
pub(super) struct UnderAClient {
    pub(super) thread: BM13xxThread,
    pub(super) flags: PeripheralFlags,
    pub(super) configuration: Arc<Configuration>,
    pub(super) tree: Arc<Tree>,
    _shutdown_tx: watch::Sender<()>,
    _follower: tokio_util::sync::DropGuard,
}

impl UnderAClient {
    pub(super) fn spawn() -> Self {
        Self::spawn_with(PeripheralFlags::default(), None)
    }

    /// Spawns a thread on a board configured with `flags`.
    ///
    /// When `offset_at_start` is `Some`, stores the voltage offset rule
    /// in the configuration before the thread attaches its setting.
    pub(super) fn spawn_with(flags: PeripheralFlags, offset_at_start: Option<Voltage>) -> Self {
        let configuration = Configuration::load(Location::Defaults).expect("defaults need no file");
        let tree = Tree::new(configuration.clone());
        if let Some(offset) = offset_at_start {
            let rule: Selector = "/boards/*/threads/*/chip_voltage_offset_v"
                .parse()
                .expect("a valid selector");
            configuration
                .store(&tree, vec![(rule, offset.to_json())])
                .expect("a rule that waits for the thread");
        }
        let board = tree.root().child("boards").child("mock");
        let (thread, shutdown_tx) =
            spawn_thread_on_mock_chain_with(&flags, &board.child("threads").child("0"));

        let core = board.child("regulators").child("core");
        let (_attrs, client_request) = RegulatorAttributes::attach(&core, &flags.regulator);
        let cancel = tokio_util::sync::CancellationToken::new();
        tokio::spawn(client_request.follow(cancel.clone()));

        Self {
            thread,
            flags,
            configuration,
            tree,
            _shutdown_tx: shutdown_tx,
            _follower: cancel.drop_guard(),
        }
    }

    /// Returns the selector of the core rail's minimum or
    /// maximum.
    pub(super) fn bound(which: &str) -> Selector {
        format!("/boards/mock/regulators/core/target_{which}_voltage_v")
            .parse()
            .expect("a valid selector")
    }

    /// Writes a bound, as a client's PUT does.
    pub(super) fn write(&self, which: &str, voltage: Voltage) -> Result<(), Vec<WriteError>> {
        let write = (Self::bound(which), voltage.to_json());
        self.configuration.store(&self.tree, vec![write])
    }

    /// Forgets a bound, as a client's DELETE does.
    pub(super) fn delete(&self, which: &str) {
        assert!(
            self.configuration
                .forget(&self.tree, &Self::bound(which))
                .expect("bound delete should succeed")
        );
    }

    /// Returns the selector of the thread's voltage offset.
    pub(super) fn offset() -> Selector {
        "/boards/mock/threads/0/chip_voltage_offset_v"
            .parse()
            .expect("a valid selector")
    }

    /// Writes the thread's voltage offset, as a client's PUT
    /// does.
    pub(super) fn set_offset(&self, offset: Voltage) {
        let write = (Self::offset(), offset.to_json());
        self.configuration
            .store(&self.tree, vec![write])
            .expect("an offset the thread takes");
    }

    /// Returns the thread's place in the tree.
    pub(super) fn thread_sys(&self) -> Cursor {
        let board = self.tree.root().child("boards").child("mock");
        board.child("threads").child("0")
    }

    /// Clears the thread's fault, as a client's PUT of null
    /// does.
    pub(super) fn clear_fault(&self) {
        let fault = "/boards/mock/threads/0/fault"
            .parse()
            .expect("a valid selector");
        self.configuration
            .store(&self.tree, vec![(fault, serde_json::Value::Null)])
            .expect("a clear the thread takes");
    }
}

/// Returns the most the mock chain's chip model lets its rail
/// have.
pub(super) fn rail_limit() -> Voltage {
    let per_chip = chip_config::bm1370().core_voltage_limit.unwrap();
    Voltage::from_volts(per_chip.volts() * MOCK_CHIPS as f32)
}

/// Returns the fraction of full power drawn at `freq` and `rail`,
/// modeled as voltage squared times frequency.
///
/// Full power is the default clock on the chain's voltage curve.
pub(super) fn power_at(freq: Frequency, rail: Voltage) -> f32 {
    let full = chip_config::bm1370().default_freq;
    let draw = |rail: Voltage, freq: Frequency| rail.volts() * rail.volts() * freq.mhz();
    draw(rail, freq) / draw(rail_need(full), full)
}

/// Returns the clock of the last clock write in a record.
pub(super) fn last_clock(did: &[Did]) -> Frequency {
    let written = did
        .iter()
        .rev()
        .find_map(|did| match did {
            Did::Clock(_, pll) => Some(*pll),
            _ => None,
        })
        .expect("a clock write");
    clock_of(written)
}

/// Returns the clock on the ramp grid that a clock write sets.
pub(super) fn clock_of(written: PllDivider) -> Frequency {
    let config = chip_config::bm1370();
    clocks(*config.freq_range.start(), config.default_freq)
        .into_iter()
        .find(|&freq| config.calculate_pll(freq) == Some(written))
        .expect("a clock on the ramp grid")
}

/// Asserts that `picked` draws at least as near `fraction` of
/// full power as the clocks one ramp step from it, with the
/// rail kept at or above `floor`.
pub(super) fn assert_nearest_under(floor: Voltage, fraction: f32, picked: Frequency) {
    let step = chip_config::bm1370().ramp_step.hz();
    let error = |freq: Frequency| {
        let rail = rail_need(freq).max(floor);
        (power_at(freq, rail) - fraction).abs()
    };
    for neighbor in [picked.hz() - step, picked.hz() + step] {
        let neighbor = Frequency::from_hz(neighbor);
        assert!(
            error(picked) <= error(neighbor) + 1e-4,
            "{neighbor} draws nearer {fraction} than {picked}"
        );
    }
}

/// Returns the rail writes of a record, with their times.
pub(super) fn rail_writes(did: &[Did]) -> Vec<(u64, Voltage)> {
    did.iter()
        .filter_map(|did| match did {
            Did::Rail(at, voltage) => Some((*at, *voltage)),
            _ => None,
        })
        .collect()
}
