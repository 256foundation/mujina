//! Why the regulator did not do what it was asked.

use std::ops::RangeInclusive;

use thiserror::Error;

use super::driver::DriverError;
use crate::types::Voltage;

/// Why the regulator did not do what a consumer asked.
#[derive(Debug, Error)]
pub enum Error {
    /// The request leaves no voltage that suits all consumers.
    #[error(
        "{} to {} is not available; the board and the other consumers leave {} to {}",
        asked.start(),
        asked.end(),
        available.start(),
        available.end()
    )]
    Refused {
        /// The range the consumer asked for.
        asked: RangeInclusive<Voltage>,
        /// The range the constraints and the other consumers leave.
        available: RangeInclusive<Voltage>,
    },

    /// The driver did not write the chip.
    ///
    /// [`DriverError::NotReady`] tells a chip that cannot be written
    /// yet from a write that failed.
    #[error(transparent)]
    Driver(#[from] DriverError),
}
