//! Systree attributes for a CPU mining thread.

use crate::asic::hash_thread::ThreadAttributes;
use crate::systree::{Cursor, Setting, within};
use crate::types::Ratio;

/// Default fraction of each second a CPU thread spends hashing.
pub const DEFAULT_DUTY: Ratio = Ratio::from_percent(50.0);

/// Minimum allowed duty cycle.
const MIN_DUTY: Ratio = Ratio::from_percent(0.0);

/// Maximum allowed duty cycle.
const MAX_DUTY: Ratio = Ratio::from_percent(100.0);

/// Systree attributes for a CPU mining thread.
///
/// Combines the standard hash thread attributes with the
/// client-configured duty cycle.
pub struct CpuThreadAttributes {
    /// Standard hash thread attributes.
    pub thread: ThreadAttributes,

    /// Fraction of each second the thread spends hashing.
    ///
    /// When unset, defaults to [`DEFAULT_DUTY`]. Duty cycling keeps a
    /// development machine from running flat out and avoids sustained
    /// load alerts on cloud instances.
    pub target_duty: Setting<Option<Ratio>>,
}

/// Returns the active duty cycle for a CPU thread.
///
/// Uses the client's setting when present, or scales [`DEFAULT_DUTY`]
/// by `power_fraction` otherwise. Scaling from [`DEFAULT_DUTY`] keeps
/// the global power setting from saturating a development machine's
/// cores unless a client explicitly asks for a higher duty.
pub fn effective_duty(client: Option<Ratio>, power_fraction: f32) -> Ratio {
    let fraction = if power_fraction.is_finite() {
        power_fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    client.unwrap_or_else(|| Ratio::from_factor(DEFAULT_DUTY.factor() * fraction))
}

/// Returns the power fraction corresponding to `duty`.
///
/// Full power is 100% duty (`MAX_DUTY`), so `power_fraction` and
/// `power_ceiling_fraction` stay in `0.0..=1.0` across all thread
/// types, with the default 50% duty reporting `0.5`.
pub fn power_share(duty: Ratio) -> f32 {
    duty.factor() / MAX_DUTY.factor()
}

impl CpuThreadAttributes {
    /// Attaches a CPU thread's attributes under a cursor.
    pub fn attach(sys: &Cursor) -> Self {
        let thread = ThreadAttributes::attach(sys);
        // A CPU board has no thermal ceiling, so a thread can run up
        // to full duty (1.0).
        thread
            .write()
            .set(&thread.power_ceiling, power_share(MAX_DUTY));
        Self {
            thread,
            target_duty: sys.setting_checked("target_duty", None, within(MIN_DUTY..=MAX_DUTY)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_duty_stands_over_the_power_fraction() {
        let asked = Some(Ratio::from_percent(80.0));
        assert_eq!(effective_duty(asked, 0.5), Ratio::from_percent(80.0));
    }

    #[test]
    fn the_power_fraction_scales_the_default_duty() {
        assert_eq!(effective_duty(None, 1.0), DEFAULT_DUTY);
        assert_eq!(effective_duty(None, 0.5), Ratio::from_percent(25.0));
        assert_eq!(effective_duty(None, 0.0), Ratio::from_percent(0.0));
    }

    #[test]
    fn power_share_maps_duty_into_unit_interval() {
        assert_eq!(power_share(MIN_DUTY), 0.0);
        assert_eq!(power_share(DEFAULT_DUTY), 0.5);
        assert_eq!(power_share(MAX_DUTY), 1.0);
    }
}
