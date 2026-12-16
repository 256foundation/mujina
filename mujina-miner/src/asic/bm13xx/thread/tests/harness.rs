use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use anyhow::Result;
use async_trait::async_trait;
use futures::{Sink, stream::Stream};
use tokio::sync::watch;
use tokio::time::Duration;

use super::super::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::bm13xx::command::{JobCommand, RegisterCommand};
use crate::asic::bm13xx::peripherals::ResetLine;
use crate::regulator::{Constraints, Consumer, Driver, DriverError, RampRate, Regulator};
use crate::types::Voltage;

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

    let thread = BM13xxThread::new(
        "test".into(),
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
