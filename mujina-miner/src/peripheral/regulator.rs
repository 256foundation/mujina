//! Voltage regulator consumer interface.
//!
//! The trait carries the contract between a board and the code that
//! consumes a rail. Regulator chip drivers in this layer implement
//! it; a board picks the implementation and hands it to the
//! consumer.

use anyhow::Result;
use async_trait::async_trait;

use crate::systree::{Cursor, Report, WriteGuard};
use crate::types::{Current, Power, Temperature, Voltage};

/// Voltage regulator control for a consumer of one rail.
///
/// A consumer handle: the board is the provider and sets the
/// limits; the consumer operates the rail through this handle.
/// Voltages here are set points, what the regulator is programmed
/// to deliver, never measurements. The measured rail voltage is
/// telemetry and lives outside this trait.
#[async_trait]
pub trait VoltageRegulator: Send + Sync {
    /// Enable the regulator output.
    async fn enable(&mut self) -> Result<()>;

    /// Disable the regulator output.
    async fn disable(&mut self) -> Result<()>;

    /// Whether the regulator output is enabled.
    ///
    /// Reports the switch state, not the rail: a disabled output
    /// reads false while the rail decays, and an enabled output
    /// reads true even if the rail has collapsed.
    async fn is_enabled(&mut self) -> Result<bool>;

    /// Set the output voltage set point.
    async fn set_voltage(&mut self, voltage: Voltage) -> Result<()>;

    /// The output voltage set point.
    ///
    /// The set point keeps its value while the output is disabled.
    async fn get_voltage(&mut self) -> Result<Voltage>;
}

/// What a voltage regulator reports in the tree.
pub struct RegulatorAttributes {
    /// The voltage at the regulator's input.
    pub input_voltage: Report<Option<Voltage>>,

    /// The voltage the rail actually reaches.
    pub voltage: Report<Option<Voltage>>,

    /// The current the rail delivers.
    pub current: Report<Option<Current>>,

    /// The power the rail delivers.
    pub power: Report<Option<Power>>,

    /// The regulator's own temperature.
    pub temperature: Report<Option<Temperature>>,
}

/// What one monitor pass read from a regulator chip, with `None`
/// for each read that failed.
///
/// Each field is the reading of the report of the same name in
/// [`RegulatorAttributes`].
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
    /// last good reading to look current.
    pub fn publish(&self, guard: &mut WriteGuard<'_>, readings: &RegulatorReadings) {
        guard.set(&self.input_voltage, readings.input_voltage);
        guard.set(&self.voltage, readings.voltage);
        guard.set(&self.current, readings.current);
        guard.set(&self.power, readings.power);
        guard.set(&self.temperature, readings.temperature);
    }
}
