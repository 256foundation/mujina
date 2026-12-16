use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use anyhow::Result;
use async_trait::async_trait;
use futures::{Sink, stream, stream::Stream};
use tokio::sync::{mpsc, watch};
use tokio::time::Duration;

use super::super::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::bm13xx::command::{JobCommand, RegisterCommand};
use crate::asic::bm13xx::peripherals::ResetLine;
use crate::asic::bm13xx::response::NonceResponse;
use crate::regulator::{Constraints, Consumer, Driver, DriverError, RampRate, Regulator};
use crate::systree::{Tree, Unconfigured};
use crate::types::{Difficulty, Voltage};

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

/// Peripheral states observed by the tests.
#[derive(Clone, Default)]
pub(super) struct PeripheralFlags {
    pub(super) reset_asserted: Arc<AtomicBool>,
    pub(super) rail_enabled: Arc<AtomicBool>,
}

pub(super) struct MockResetLine(pub(super) PeripheralFlags);

#[async_trait]
impl ResetLine for MockResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.0.reset_asserted.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn release(&mut self) -> Result<()> {
        self.0.reset_asserted.store(false, Ordering::SeqCst);
        Ok(())
    }
}

pub(super) struct MockRegulator(PeripheralFlags);

#[async_trait]
impl Driver for MockRegulator {
    async fn enable(&mut self) -> std::result::Result<(), DriverError> {
        self.0.rail_enabled.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn disable(&mut self) -> std::result::Result<(), DriverError> {
        self.0.rail_enabled.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn set_voltage(&mut self, _voltage: Voltage) -> std::result::Result<(), DriverError> {
        Ok(())
    }
}

pub(super) fn mock_regulator(flags: PeripheralFlags) -> Consumer {
    let constraints = Constraints {
        voltage: Voltage::from_volts(1.0)..=Voltage::from_volts(1.3),
        ramp_rate: RampRate::INSTANT,
        turn_on_time: Duration::ZERO,
    };
    Regulator::new(Box::new(MockRegulator(flags)), constraints).consumer("test")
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
    let flags = PeripheralFlags::default();
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: mock_regulator(flags.clone()),
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(());
    let sys = crate::systree::Tree::new(Arc::new(crate::systree::Unconfigured)).root();

    let thread = BM13xxThread::new(
        "test".into(),
        ThreadAttributes::attach(&sys),
        chip_config::bm1370(),
        TopologySpec::single_domain(1),
        chip_responses,
        chip_commands,
        peripherals,
        shutdown_rx,
    );

    (thread, shutdown_tx, flags)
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

/// Returns a place for a thread in a tree of its own.
pub(super) fn thread_cursor() -> Cursor {
    let root = Tree::new(Arc::new(Unconfigured)).root();
    root.child("threads").child("0")
}

/// Returns an actor with a null sink, for a test that calls its
/// parts without running it.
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
        regulator: mock_regulator(flags.clone()),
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
