//! Regulator reports and settings in the tree.

use std::ops::RangeInclusive;

use super::client::{ClientRequest, requested_range};
use super::consumer::ConsumerId;
use super::core::{Regulator, WeakRegulator, check_request};
use crate::systree::{Cursor, Report, Setting, WriteGuard, within};
use crate::types::{Current, Power, Temperature, Voltage};

/// A regulator's attributes in the tree.
///
/// The reports are measurements. The board's monitor reads them
/// from the chip and publishes them. The set point is not among
/// them, because the [`Regulator`] decides it.
///
/// The two settings are a client's request for voltage. Either may
/// be set alone. The minimum alone is a floor, the maximum alone is
/// a cap, and the two set equal fix the voltage. The request is one
/// more consumer of the regulator and does not override the others,
/// so a client that wants less voltage than a hash thread needs
/// lowers the thread first.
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

    /// The lowest voltage a client lets the regulator give, unset
    /// by default.
    pub target_min_voltage: Setting<Option<Voltage>>,

    /// The highest voltage a client lets the regulator give, unset
    /// by default.
    pub target_max_voltage: Setting<Option<Voltage>>,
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
    ///
    /// Returns them with the client's request, which the board puts
    /// into effect by spawning [`ClientRequest::follow`].
    ///
    /// Each setting refuses a value outside the regulator's
    /// constraints. A pair check refuses any combined request that
    /// leaves no voltage within the range allowed by the other
    /// consumers, including a minimum above the maximum. The refusal
    /// uses the regulator's own error text.
    pub fn attach(sys: &Cursor, regulator: &Regulator) -> (Self, ClientRequest) {
        let consumer = regulator.consumer("client");
        let limits = regulator.constraints().voltage.clone();

        let target_min_voltage =
            sys.setting_checked("target_min_voltage", None, within(limits.clone()));
        let target_max_voltage =
            sys.setting_checked("target_max_voltage", None, within(limits.clone()));
        sys.check_pair(
            &target_min_voltage,
            &target_max_voltage,
            request_check(limits.clone(), regulator.downgrade(), consumer.id()),
        );

        let request = ClientRequest::new(
            consumer,
            limits,
            target_min_voltage.clone(),
            target_max_voltage.clone(),
        );
        let attributes = Self {
            input_voltage: sys.report("input_voltage", None),
            voltage: sys.report("voltage", None),
            current: sys.report("current", None),
            power: sys.report("power", None),
            temperature: sys.report("temperature", None),
            target_min_voltage,
            target_max_voltage,
        };
        (attributes, request)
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

/// Returns the check over the client's two settings.
///
/// The handle on the regulator is weak, because a setting can stay
/// in the tree while its board is away. Once the regulator is gone
/// the request is checked against the limits alone.
fn request_check(
    limits: RangeInclusive<Voltage>,
    regulator: WeakRegulator,
    client: ConsumerId,
) -> impl Fn(&Option<Voltage>, &Option<Voltage>) -> Result<(), String> {
    move |minimum, maximum| {
        let Some(asked) = requested_range(&limits, *minimum, *maximum) else {
            return Ok(());
        };
        let available = match regulator.upgrade() {
            Some(regulator) => regulator.available_to(client),
            None => limits.clone(),
        };
        check_request(&asked, available).map_err(|refusal| refusal.to_string())
    }
}
