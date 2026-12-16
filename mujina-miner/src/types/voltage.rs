//! Voltage type for representing rail and supply voltages.
//!
//! Stores voltage internally as microvolts (i64) for precision,
//! following the pattern of `std::time::Duration`. Signed, so
//! negative voltages represent correctly. Convert on access via the
//! unit-specific methods.

use std::fmt;

use serde_json::Value;

use crate::systree::{AttributeValue, SettingValue, ValueError};

/// Voltage in microvolts.
///
/// A unit-aware voltage type. Stores microvolts internally for
/// precision; convert on access. Signed: negative voltages are
/// valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Voltage {
    uv: i64,
}

impl Voltage {
    /// Creates a voltage from microvolts.
    pub const fn from_uv(uv: i64) -> Self {
        Self { uv }
    }

    /// Creates a voltage from millivolts.
    pub const fn from_mv(mv: i32) -> Self {
        Self {
            uv: mv as i64 * 1_000,
        }
    }

    /// Creates a voltage from volts.
    pub const fn from_volts(volts: f32) -> Self {
        let scaled = volts as f64 * 1_000_000.0;
        let uv = if scaled >= 0.0 {
            (scaled + 0.5) as i64
        } else {
            (scaled - 0.5) as i64
        };
        Self { uv }
    }

    /// Returns the voltage in microvolts.
    pub const fn uv(&self) -> i64 {
        self.uv
    }

    /// Returns the voltage in millivolts, saturating at `i32` bounds.
    pub const fn mv(&self) -> i32 {
        let mv = self.uv / 1_000;
        if mv > i32::MAX as i64 {
            i32::MAX
        } else if mv < i32::MIN as i64 {
            i32::MIN
        } else {
            mv as i32
        }
    }

    /// Returns the voltage in volts.
    pub const fn volts(&self) -> f32 {
        self.uv as f32 / 1_000_000.0
    }
}

/// Renders in volts, so a name takes the `_v` suffix.
impl AttributeValue for Voltage {
    const UNIT: Option<&'static str> = Some("v");

    fn to_json(&self) -> Value {
        Value::from(self.uv as f64 / 1_000_000.0)
    }
}

impl SettingValue for Voltage {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        let Some(volts) = value.as_f64() else {
            return Err(ValueError::WrongType("a voltage in volts"));
        };
        let uv = (volts * 1_000_000.0).round();
        if !uv.is_finite() || uv < i64::MIN as f64 || uv >= i64::MAX as f64 {
            return Err(ValueError::Rejected(format!(
                "{volts} is out of range for a voltage"
            )));
        }
        Ok(Self::from_uv(uv as i64))
    }
}

impl fmt::Display for Voltage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3} V", self.volts())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_uv() {
        let v = Voltage::from_uv(1_150_000);
        assert_eq!(v.uv(), 1_150_000);
        assert_eq!(v.mv(), 1_150);
        assert_eq!(v.volts(), 1.15);
    }

    #[test]
    fn from_mv() {
        let v = Voltage::from_mv(1_150);
        assert_eq!(v.uv(), 1_150_000);
        assert_eq!(v.mv(), 1_150);
        assert_eq!(v.volts(), 1.15);
    }

    #[test]
    fn from_volts() {
        let v = Voltage::from_volts(1.15);
        assert_eq!(v.uv(), 1_150_000);
        assert_eq!(v.mv(), 1_150);
        assert_eq!(v.volts(), 1.15);
    }

    #[test]
    fn negative() {
        let v = Voltage::from_mv(-12_000);
        assert_eq!(v.uv(), -12_000_000);
        assert_eq!(v.mv(), -12_000);
        assert_eq!(v.volts(), -12.0);
        assert!(v < Voltage::default());
    }

    #[test]
    fn ordering() {
        let negative = Voltage::from_volts(-12.0);
        let low = Voltage::from_volts(0.9);
        let high = Voltage::from_volts(1.25);
        assert!(negative < low);
        assert!(low < high);
        assert!(Voltage::from_mv(-100) < Voltage::from_mv(-99));
    }

    #[test]
    fn default_is_zero() {
        let v = Voltage::default();
        assert_eq!(v.uv(), 0);
    }

    #[test]
    fn renders_as_the_decimal_volts_it_holds() {
        assert_eq!(Voltage::from_mv(1_150).to_json(), json!(1.15));
    }

    #[test]
    fn a_negative_voltage_renders_and_reads_back() {
        let offset = Voltage::from_mv(-20);

        assert_eq!(offset.to_json(), json!(-0.02));
        assert_eq!(
            Voltage::from_json(&json!(-0.02)).expect("a voltage"),
            offset
        );
    }

    #[test]
    fn what_it_renders_reads_back_as_the_same_voltage() {
        for uv in (800_000..=1_400_000).step_by(100) {
            let voltage = Voltage::from_uv(uv);
            let read = Voltage::from_json(&voltage.to_json()).expect("a voltage");
            assert_eq!(read, voltage);
        }
    }

    #[test]
    fn from_volts_rounds_to_nearest_microvolt() {
        // 0.29 in f32 is slightly below 0.29; rounding produces
        // 290_000 uV.
        assert_eq!(Voltage::from_volts(0.29).uv(), 290_000);
        assert_eq!(Voltage::from_volts(-0.29).uv(), -290_000);
    }

    #[test]
    fn mv_saturates_on_overflow() {
        assert_eq!(Voltage::from_uv(i64::MAX).mv(), i32::MAX);
        assert_eq!(Voltage::from_uv(i64::MIN).mv(), i32::MIN);
    }

    #[test]
    fn rejects_overflowing_json_numbers() {
        assert!(matches!(
            Voltage::from_json(&json!(1e40)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            Voltage::from_json(&json!(-1e40)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            Voltage::from_json(&json!(1e15)),
            Err(ValueError::Rejected(_))
        ));
    }
}
