//! The interface a regulator chip's driver implements.

use async_trait::async_trait;
use thiserror::Error;

use crate::types::Voltage;

/// Operations of one regulator chip.
///
/// The counterpart of the kernel's `regulator_ops`. A driver writes
/// what it is told and decides nothing. Its only caller is the
/// [`Regulator`](super::Regulator), which keeps the requests and
/// the timing, so a driver returns as soon as the chip has taken
/// the write.
#[async_trait]
pub trait Driver: Send {
    /// Sets the output voltage set point.
    ///
    /// The set point keeps its value while the output is off.
    async fn set_voltage(&mut self, voltage: Voltage) -> Result<(), DriverError>;

    /// Turns the output on.
    async fn enable(&mut self) -> Result<(), DriverError>;

    /// Turns the output off.
    async fn disable(&mut self) -> Result<(), DriverError>;
}

/// Why a driver did not do what it was told.
#[derive(Debug, Error)]
pub enum DriverError {
    /// The driver cannot write the chip yet.
    ///
    /// A chip without its input supply, or one the board has not
    /// configured, is in this state. The regulator records voltage
    /// requests meanwhile and writes them when the board calls
    /// [`Regulator::sync`](super::Regulator::sync).
    #[error("the regulator chip is not ready; its input supply may be off")]
    NotReady,

    /// The write failed.
    ///
    /// The text gives the whole chain of causes, so the error has no
    /// source of its own and a log line shows the cause with `%`.
    #[error("the regulator's driver could not write the chip: {0:#}")]
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for DriverError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}
