//! A consumer's handle on a regulator.

use std::future;
use std::ops::RangeInclusive;

use tokio::sync::mpsc;

use super::constraints::Constraints;
use super::core::Regulator;
use super::error::Error;
use super::event::Event;
use crate::types::Voltage;

/// One consumer's handle on a regulator, with a request of its own.
///
/// The counterpart of the kernel's `struct regulator`.
/// [`Regulator::consumer`] gives one. A consumer has at most one
/// voltage request and one enable, and the regulator combines them
/// with those of the other consumers.
///
/// Dropping the handle withdraws both. A drop cannot wait for the
/// chip, so it leaves the write to a task on the Tokio runtime, and
/// outside a runtime the chip stays as it is until the next call on
/// the regulator. A consumer that needs the output off before it
/// goes away calls [`disable`](Self::disable) first.
pub struct Consumer {
    regulator: Regulator,
    id: ConsumerId,
    events: mpsc::Receiver<Event>,
}

impl Consumer {
    /// Asks for a voltage within the range.
    ///
    /// Replaces this consumer's earlier request. Returns the
    /// voltage the regulator gives once the output has reached it,
    /// which is the lowest voltage that suits all consumers. The
    /// request counts whether or not this consumer has enabled the
    /// output.
    ///
    /// While the driver cannot write the chip, the regulator
    /// records the request and returns the voltage it has decided
    /// on.
    ///
    /// # Errors
    ///
    /// [`Error::Refused`] when the range has no voltage that the
    /// constraints and the other consumers allow, and
    /// [`Error::Driver`] when the write failed. The earlier request
    /// stays in force after either.
    pub async fn set_voltage(&mut self, range: RangeInclusive<Voltage>) -> Result<Voltage, Error> {
        self.regulator.request(self.id, Some(range)).await
    }

    /// Withdraws the voltage request.
    ///
    /// The call writes nothing when this consumer has no request.
    ///
    /// # Errors
    ///
    /// [`Error::Driver`] when the write of the new set point
    /// failed. The request then stays in force.
    pub async fn clear_voltage(&mut self) -> Result<(), Error> {
        self.regulator.request(self.id, None).await.map(drop)
    }

    /// Turns the output on for this consumer.
    ///
    /// The output is on while at least one consumer has enabled it.
    /// A consumer's enable is a flag, not the count the kernel
    /// keeps, so a second call changes nothing and one
    /// [`disable`](Self::disable) undoes any number of them. Returns
    /// once the output has come up.
    ///
    /// # Errors
    ///
    /// [`Error::Driver`] with
    /// [`DriverError::NotReady`](super::DriverError::NotReady) while
    /// the driver cannot write the chip, and with
    /// [`DriverError::Failed`](super::DriverError::Failed) when a
    /// write failed. The enable is not recorded after either.
    pub async fn enable(&mut self) -> Result<(), Error> {
        self.regulator.enable(self.id).await
    }

    /// Ends this consumer's use of the output.
    ///
    /// The output goes off when the last consumer that enabled it
    /// has disabled it. The voltage request stays.
    ///
    /// # Errors
    ///
    /// [`Error::Driver`] when the output could not be turned off.
    /// The enable then stays recorded.
    pub async fn disable(&mut self) -> Result<(), Error> {
        self.regulator.disable(self.id).await
    }

    /// Returns the constraints of the regulator.
    ///
    /// A consumer with no maximum of its own asks up to the highest
    /// voltage they allow.
    pub fn constraints(&self) -> &Constraints {
        self.regulator.constraints()
    }

    /// Returns the present set point.
    ///
    /// See [`Regulator::voltage`].
    pub fn voltage(&self) -> Voltage {
        self.regulator.voltage()
    }

    /// Returns the next event from the regulator.
    ///
    /// Cancel safe, so it may be a branch of `tokio::select!`.
    ///
    /// Each consumer has a queue of its own, which only the changes
    /// of the others and of the regulator fill. The queue is
    /// bounded, so a consumer that never reads costs a few events.
    /// One that falls behind loses those it has not read and gets a
    /// single [`Event::RequestsChanged`] in their place. It then
    /// reads [`voltage`](Self::voltage) for the present set point.
    pub async fn event(&mut self) -> Event {
        if self.regulator.take_behind(self.id) {
            // The events still queued are as stale as the lost ones.
            while self.events.try_recv().is_ok() {}
            return Event::RequestsChanged;
        }
        match self.events.recv().await {
            Some(event) => event,
            // Unreachable while this handle keeps its entry in the
            // regulator, and with it the sender, alive.
            None => future::pending().await,
        }
    }

    /// Returns the identifier of this consumer.
    ///
    /// It is the argument of [`Regulator::available_to`].
    pub fn id(&self) -> ConsumerId {
        self.id
    }

    pub(super) fn new(regulator: Regulator, id: ConsumerId, events: mpsc::Receiver<Event>) -> Self {
        Self {
            regulator,
            id,
            events,
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.regulator.withdraw(self.id);
    }
}

/// Identifies one consumer of a regulator.
///
/// A plain value, so code that cannot keep the [`Consumer`] can
/// still ask the regulator about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConsumerId(pub(super) u64);
