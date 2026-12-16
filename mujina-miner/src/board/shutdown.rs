//! Hash chain teardown during board shutdown.
//!
//! Each board's shutdown future runs these steps after its monitor task
//! stops: signal the hash thread to exit, assert chip reset, and
//! disable the core power rail.

use std::time::Duration;

use tokio::{sync::watch, time};

use super::ShutdownReason;
use crate::asic::bm13xx::peripherals::ResetLine;
use crate::regulator::Regulator;
use crate::tracing::prelude::*;

/// Hardware handles and signals required to shut down a hash chain.
pub(super) struct ChainShutdown {
    /// Shutdown signal to the hash thread.
    ///
    /// Sending requests shutdown. Dropping the receiver signals that
    /// the thread has exited.
    thread_shutdown: watch::Sender<()>,

    /// Chip reset line.
    reset_line: Box<dyn ResetLine>,

    /// Core power rail regulator.
    regulator: Regulator,
}

impl ChainShutdown {
    pub fn new(
        thread_shutdown: watch::Sender<()>,
        reset_line: Box<dyn ResetLine>,
        regulator: Regulator,
    ) -> Self {
        Self {
            thread_shutdown,
            reset_line,
            regulator,
        }
    }

    /// Stops the hash thread, then asserts reset and disables the core
    /// rail on graceful shutdown.
    ///
    /// On [`ShutdownReason::Graceful`], the hash thread powers down the
    /// chain as it exits. Reset assertion and regulator disable still
    /// run afterward so the chips lose power even if the thread times
    /// out. On [`ShutdownReason::Disconnected`], hardware writes are
    /// skipped after waiting for thread exit because the USB device is
    /// no longer present.
    pub async fn run(mut self, reason: ShutdownReason) {
        // The thread drops its receiver on exit after disabling the
        // chain, so closed() indicates completion. A failed send means
        // the thread has already exited.
        const THREAD_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
        let _ = self.thread_shutdown.send(());
        if time::timeout(THREAD_EXIT_TIMEOUT, self.thread_shutdown.closed())
            .await
            .is_err()
        {
            warn!("Timed out waiting for thread to exit");
        }

        if reason == ShutdownReason::Disconnected {
            return;
        }

        if let Err(e) = self.reset_line.assert().await {
            warn!("Failed to assert the chips' reset: {}", e);
        }

        // Disable through the regulator abstraction rather than the
        // chip directly so the regulator updates its cached state.
        match self.regulator.force_disable().await {
            Ok(()) => debug!("Core voltage turned off"),
            Err(e) => warn!("Failed to disable output: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::Result;
    use async_trait::async_trait;
    use parking_lot::Mutex;

    use super::*;
    use crate::regulator::fake::{FakeChip, Write};
    use crate::regulator::{Constraints, Consumer, RampRate};
    use crate::types::Voltage;

    /// Recorded shutdown event.
    #[derive(Debug, PartialEq)]
    enum Step {
        ThreadExited,
        ResetAsserted { rail_on: bool },
    }

    type Steps = Arc<Mutex<Vec<Step>>>;

    /// Reset line double that records each assertion and whether the
    /// regulator output was enabled at that moment.
    struct RecordingLine {
        steps: Steps,
        chip: FakeChip,
    }

    #[async_trait]
    impl ResetLine for RecordingLine {
        async fn assert(&mut self) -> Result<()> {
            let rail_on = self.chip.is_on();
            self.steps.lock().push(Step::ResetAsserted { rail_on });
            Ok(())
        }

        async fn release(&mut self) -> Result<()> {
            Ok(())
        }
    }

    /// Test harness with an enabled core rail and recorded shutdown
    /// steps.
    struct Chain {
        shutdown: ChainShutdown,
        thread: watch::Receiver<()>,
        chip: FakeChip,
        steps: Steps,
        _consumer: Consumer,
    }

    async fn chain() -> Chain {
        let chip = FakeChip::default();
        let constraints = Constraints {
            voltage: Voltage::from_volts(1.0)..=Voltage::from_volts(1.3),
            ramp_rate: RampRate::from_mv_per_us(1.0),
            turn_on_time: Duration::ZERO,
        };
        let regulator = Regulator::new(Box::new(chip.clone()), constraints);
        let mut consumer = regulator.consumer("hash thread");
        consumer.enable().await.expect("the fake chip takes it");

        let steps = Steps::default();
        let line = RecordingLine {
            steps: steps.clone(),
            chip: chip.clone(),
        };
        let (thread_shutdown, thread) = watch::channel(());
        Chain {
            shutdown: ChainShutdown::new(thread_shutdown, Box::new(line), regulator),
            thread,
            chip,
            steps,
            _consumer: consumer,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_thread_exits_before_the_chips_lose_reset_and_power() {
        let Chain {
            shutdown,
            mut thread,
            chip,
            steps,
            _consumer,
        } = chain().await;
        let exited = steps.clone();
        tokio::spawn(async move {
            let _ = thread.changed().await;
            exited.lock().push(Step::ThreadExited);
        });

        shutdown.run(ShutdownReason::Graceful).await;

        assert_eq!(
            *steps.lock(),
            [Step::ThreadExited, Step::ResetAsserted { rail_on: true }]
        );
        assert_eq!(chip.writes().last(), Some(&Write::Disable));
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_that_does_not_exit_still_loses_reset_and_power() {
        let Chain {
            shutdown,
            thread: _stuck,
            chip,
            steps,
            _consumer,
        } = chain().await;

        shutdown.run(ShutdownReason::Graceful).await;

        assert_eq!(*steps.lock(), [Step::ResetAsserted { rail_on: true }]);
        assert!(!chip.is_on());
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_shutdown_waits_for_thread_without_hardware_writes() {
        let Chain {
            shutdown,
            mut thread,
            chip,
            steps,
            _consumer,
        } = chain().await;
        let writes_before = chip.writes().len();
        let exited = steps.clone();
        tokio::spawn(async move {
            let _ = thread.changed().await;
            exited.lock().push(Step::ThreadExited);
        });

        shutdown.run(ShutdownReason::Disconnected).await;

        assert_eq!(*steps.lock(), [Step::ThreadExited]);
        assert_eq!(
            chip.writes().len(),
            writes_before,
            "disconnected shutdown must not write to regulator hardware"
        );
    }
}
