//! A fake regulator chip, for tests of what sits above a driver.

use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use parking_lot::Mutex;

use super::driver::{Driver, DriverError};
use crate::types::Voltage;

/// A chip that records what its driver wrote.
#[derive(Clone, Default)]
pub(crate) struct FakeChip {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    writes: Vec<Write>,
    health: Health,
}

/// One write the chip took.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Write {
    SetPoint(Voltage),
    Enable,
    Disable,
}

/// How the chip answers a write.
#[derive(Clone, Copy, Default)]
pub(crate) enum Health {
    #[default]
    Ready,
    NotReady,
    Failing,
    /// Fails a write of the set point and takes the others.
    FailingSetPoints,
}

impl FakeChip {
    /// Returns the writes the chip took, in order.
    pub(crate) fn writes(&self) -> Vec<Write> {
        self.state.lock().writes.clone()
    }

    /// Returns the set point the chip has, if one was written.
    pub(crate) fn set_point(&self) -> Option<Voltage> {
        self.writes().iter().rev().find_map(|write| match write {
            Write::SetPoint(voltage) => Some(*voltage),
            _ => None,
        })
    }

    /// Returns whether the driver has been dropped.
    ///
    /// True when only the test's handle remains.
    pub(crate) fn is_released(&self) -> bool {
        Arc::strong_count(&self.state) == 1
    }

    /// Returns whether the chip's output is on.
    pub(crate) fn is_on(&self) -> bool {
        self.writes()
            .iter()
            .rev()
            .find_map(|write| match write {
                Write::Enable => Some(true),
                Write::Disable => Some(false),
                Write::SetPoint(_) => None,
            })
            .unwrap_or(false)
    }

    pub(crate) fn turn(&self, health: Health) {
        self.state.lock().health = health;
    }

    fn take(&self, write: Write) -> Result<(), DriverError> {
        let mut state = self.state.lock();
        match (state.health, write) {
            (Health::NotReady, _) => Err(DriverError::NotReady),
            (Health::Failing, _) | (Health::FailingSetPoints, Write::SetPoint(_)) => {
                Err(DriverError::Failed(anyhow!("the bus did not answer")))
            }
            (Health::Ready | Health::FailingSetPoints, _) => {
                state.writes.push(write);
                Ok(())
            }
        }
    }
}

#[async_trait]
impl Driver for FakeChip {
    async fn set_voltage(&mut self, voltage: Voltage) -> Result<(), DriverError> {
        self.take(Write::SetPoint(voltage))
    }

    async fn enable(&mut self) -> Result<(), DriverError> {
        self.take(Write::Enable)
    }

    async fn disable(&mut self) -> Result<(), DriverError> {
        self.take(Write::Disable)
    }
}
