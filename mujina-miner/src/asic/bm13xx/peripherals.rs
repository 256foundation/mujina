//! Board-supplied hardware interfaces for a BM13xx hash thread.
//!
//! A board assembles these and hands them to the thread it creates.
//! The thread operates them; the board decides what hardware sits
//! behind each one.

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::watch;

use crate::regulator::Consumer;

/// The chips' reset line.
///
/// Hash threads hold the chips in reset until bring-up and assert
/// reset again at shutdown. What drives the line (a GPIO, a
/// management protocol command, etc.) is the board's concern.
#[async_trait]
pub trait ResetLine: Send + Sync {
    /// Asserts reset, stopping the chips.
    async fn assert(&mut self) -> Result<()>;

    /// Releases reset, letting the chips run.
    async fn release(&mut self) -> Result<()>;
}

/// Hardware interfaces provided by the board to the hash thread.
///
/// Every board supplies every interface. A board whose hardware
/// lacks a control (a fixed rail, no host-driven reset) supplies an
/// implementation declaring that, such as a regulator whose disable
/// is a no-op, rather than omitting the interface.
pub struct BoardPeripherals {
    /// The chips' reset line
    pub reset_line: Box<dyn ResetLine>,

    /// Thread's consumer handle for the core rail regulator.
    ///
    /// Requests core voltage and rail enable state through this handle.
    /// Because other consumers may share the regulator, the rail can
    /// sit above what this thread requested.
    pub regulator: Consumer,

    /// Maximum power fraction the board allows for this thread
    /// (`0.0..=1.0`).
    ///
    /// The board lowers this value as chip temperature approaches its
    /// limit, and the thread applies the smaller of this ceiling and
    /// its requested power fraction. Boards without a die sensor supply
    /// [`unlimited_power`].
    pub power_ceiling: watch::Receiver<f32>,

    /// Run signal from the board for this chain.
    ///
    /// Separate from the power ceiling and from the thread's shutdown
    /// signal. A dropped sender leaves the last value in force.
    pub run_signal: watch::Receiver<RunSignal>,
}

/// Board command controlling whether a thread may run its chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunSignal {
    /// Allows the chain to run.
    ///
    /// After a stop, the thread brings the chain back up if work is
    /// assigned.
    Run,

    /// Requires the chain to stay off.
    ///
    /// The thread preempts active work to assert chip reset, disable
    /// the core rail, and report zero hashrate. It keeps its current
    /// task and accepts new tasks without starting bring-up.
    Stop,
}

/// Returns a power ceiling receiver fixed at `1.0`.
///
/// The sender is dropped, so the receiver never reports a change.
pub fn unlimited_power() -> watch::Receiver<f32> {
    let (_, rx) = watch::channel(1.0);
    rx
}
