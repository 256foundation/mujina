//! Systree attributes for a CPU mining thread.

use crate::asic::hash_thread::ThreadAttributes;
use crate::systree::{Cursor, Setting, within};
use crate::types::Ratio;

/// Default fraction of each second a CPU thread spends hashing.
pub const DEFAULT_DUTY: Ratio = Ratio::from_percent(50.0);

/// Minimum allowed duty cycle.
const MIN_DUTY: Ratio = Ratio::from_percent(1.0);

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

impl CpuThreadAttributes {
    /// Attaches a CPU thread's attributes under a cursor.
    pub fn attach(sys: &Cursor) -> Self {
        Self {
            thread: ThreadAttributes::attach(sys),
            target_duty: sys.setting_checked("target_duty", None, within(MIN_DUTY..=MAX_DUTY)),
        }
    }
}
