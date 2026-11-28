//! Voltage limit pair fixture for systree pair-check tests.

use crate::systree::{Cursor, Setting};

/// Attaches a minimum and a maximum voltage under a cursor, with a
/// check that refuses a minimum above the maximum.
pub fn attach_limits(core: &Cursor) -> (Setting<Option<f64>>, Setting<Option<f64>>) {
    let minimum = core.setting("target_min_voltage_v", None::<f64>);
    let maximum = core.setting("target_max_voltage_v", None::<f64>);
    core.check_pair(&minimum, &maximum, in_order);
    (minimum, maximum)
}

/// Rejects a minimum above a maximum and accepts unset values.
pub fn in_order(minimum: &Option<f64>, maximum: &Option<f64>) -> Result<(), String> {
    match (minimum, maximum) {
        (Some(minimum), Some(maximum)) if minimum > maximum => Err(format!(
            "the minimum, {minimum}, is above the maximum, {maximum}"
        )),
        _ => Ok(()),
    }
}
