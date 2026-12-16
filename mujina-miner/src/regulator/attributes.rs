//! What a regulator reports in the tree.

use crate::systree::{Cursor, Report, WriteGuard};
use crate::types::{Current, Power, Temperature, Voltage};

/// What a voltage regulator reports in the tree.
///
/// These are measurements. The board's monitor reads them from the
/// chip and publishes them. The set point is not among them,
/// because the [`Regulator`](super::Regulator) decides it.
pub struct RegulatorAttributes {
    /// The voltage at the regulator's input.
    pub input_voltage: Report<Option<Voltage>>,

    /// The measured voltage on the rail.
    pub voltage: Report<Option<Voltage>>,

    /// The current the rail delivers.
    pub current: Report<Option<Current>>,

    /// The power the rail delivers.
    pub power: Report<Option<Power>>,

    /// The regulator's own temperature.
    pub temperature: Report<Option<Temperature>>,
}

/// Measurements from one monitor pass of a regulator chip.
///
/// A failed read produces `None`. Each field matches the report of
/// the same name in [`RegulatorAttributes`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RegulatorReadings {
    pub input_voltage: Option<Voltage>,
    pub voltage: Option<Voltage>,
    pub current: Option<Current>,
    pub power: Option<Power>,
    pub temperature: Option<Temperature>,
}

impl RegulatorAttributes {
    /// Attaches a regulator's attributes under a cursor.
    pub fn attach(sys: &Cursor) -> Self {
        Self {
            input_voltage: sys.report("input_voltage", None),
            voltage: sys.report("voltage", None),
            current: sys.report("current", None),
            power: sys.report("power", None),
            temperature: sys.report("temperature", None),
        }
    }

    /// Publishes one pass's readings under the caller's guard.
    ///
    /// A read that failed publishes null rather than leaving the
    /// previous measurement looking current.
    pub fn publish(&self, guard: &mut WriteGuard<'_>, readings: &RegulatorReadings) {
        guard.set(&self.input_voltage, readings.input_voltage);
        guard.set(&self.voltage, readings.voltage);
        guard.set(&self.current, readings.current);
        guard.set(&self.power, readings.power);
        guard.set(&self.temperature, readings.temperature);
    }
}
