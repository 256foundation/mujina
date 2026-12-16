//! What a regulator can do as fitted on a board.

use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::time::Duration;

use crate::types::Voltage;

/// Limits and timing of one regulator on one board.
///
/// The counterpart of the kernel's `regulation_constraints`. The
/// board supplies them, because the same chip has other limits on
/// another board. The timing is the regulator's capability alone. A
/// consumer that needs its load to settle waits for that itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraints {
    /// The range the output may be set to.
    pub voltage: RangeInclusive<Voltage>,

    /// How fast the output moves after a change of the set point.
    pub ramp_rate: RampRate,

    /// How long the output takes to come up after it is turned on.
    pub turn_on_time: Duration,
}

/// The rate at which a regulator's output moves to a new set point.
///
/// The unit is the microvolt per microsecond, as for the kernel's
/// `ramp_delay`. One microvolt per microsecond is one volt per
/// second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RampRate {
    uv_per_us: Option<NonZeroU32>,
}

impl RampRate {
    /// The rate of an output that needs no wait after a change.
    pub const INSTANT: Self = Self { uv_per_us: None };

    /// Creates a rate from microvolts per microsecond.
    ///
    /// Zero gives [`INSTANT`](Self::INSTANT), as a `ramp_delay` of
    /// zero does in the kernel.
    pub const fn from_uv_per_us(rate: u32) -> Self {
        Self {
            uv_per_us: NonZeroU32::new(rate),
        }
    }

    /// Creates a rate from millivolts per microsecond.
    ///
    /// This is the unit of the PMBus `VOUT_TRANSITION_RATE`, so a
    /// board can give the regulator and its chip the same number.
    /// Non-positive or non-finite rates return
    /// [`INSTANT`](Self::INSTANT). Positive rates below 1 uV/us clamp
    /// up to 1 uV/us so they never become instant.
    pub fn from_mv_per_us(rate: f32) -> Self {
        if rate <= 0.0 || !rate.is_finite() {
            return Self::INSTANT;
        }
        Self::from_uv_per_us(((rate * 1000.0).round() as u32).max(1))
    }

    /// Returns the time a move between two set points takes.
    pub fn ramp_time(&self, from: Voltage, to: Voltage) -> Duration {
        match self.uv_per_us {
            Some(rate) => {
                let change = from.uv().abs_diff(to.uv());
                Duration::from_micros(change.div_ceil(u64::from(rate.get())))
            }
            None => Duration::ZERO,
        }
    }
}
