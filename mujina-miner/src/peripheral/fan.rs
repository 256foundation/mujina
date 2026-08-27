//! Fan reports and settings in the tree.

use crate::systree::{Cursor, Report, Setting, within};
use crate::types::Ratio;

/// The slowest a fan may be asked to turn.
const MIN_DUTY: Ratio = Ratio::from_percent(0.0);

/// The fastest a fan may be asked to turn.
const MAX_DUTY: Ratio = Ratio::from_percent(100.0);

/// A fan's attributes in the tree.
///
/// Pairs the client's requested duty with the controller's reported
/// duty and the measured fan speed.
pub struct FanAttributes {
    /// How fast the fan turns.
    pub rpm: Report<Option<u32>>,

    /// The share of full power the controller drives the fan at.
    pub duty: Report<Option<Ratio>>,

    /// The share of full power a client asks for.
    ///
    /// Unset means the daemon chooses the duty. Without a thermal
    /// control loop, the daemon selects full power.
    pub target_duty: Setting<Option<Ratio>>,
}

impl FanAttributes {
    /// Attaches a fan's attributes under a cursor.
    pub fn attach(sys: &Cursor) -> Self {
        Self {
            rpm: sys.report("rpm", None),
            duty: sys.report("duty", None),
            target_duty: sys.setting_checked("target_duty", None, within(MIN_DUTY..=MAX_DUTY)),
        }
    }
}
