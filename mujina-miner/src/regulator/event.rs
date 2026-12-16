//! What a consumer hears from the regulator.

use crate::types::Voltage;

/// A change caused by another consumer or by the regulator itself.
///
/// The counterpart of the kernel's regulator notifier. A consumer
/// does not hear its own changes, because the call that made them
/// returns the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Another consumer changed or withdrew its voltage request.
    ///
    /// A request the regulator refused before may now succeed. The
    /// kernel has no such event and sends nothing when a limit
    /// lifts without a change of voltage.
    ///
    /// The event goes out when the regulator records the request,
    /// before it writes the chip, so it comes ahead of the
    /// [`VoltageChanged`](Self::VoltageChanged) of the same change.
    /// It goes out once more when the write fails and the earlier
    /// request is back in force.
    RequestsChanged,

    /// Another consumer moved the set point to this voltage.
    ///
    /// The counterpart of the kernel's
    /// `REGULATOR_EVENT_VOLTAGE_CHANGE`.
    VoltageChanged(Voltage),

    /// The regulator synchronized its chip after being not ready.
    ///
    /// A call that found the regulator not ready may now succeed.
    /// A board whose input supply came on has such a regulator, and
    /// [`Regulator::sync`](super::Regulator::sync) sends the event
    /// to each consumer. The kernel has no such event.
    Ready,
}
