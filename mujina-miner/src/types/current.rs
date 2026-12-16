//! Current type for representing what a rail delivers.
//!
//! Stores current internally as microamperes (i64) for precision,
//! following the pattern of `std::time::Duration`. Signed, so a
//! current flowing the other way represents correctly. Convert on
//! access via the unit-specific methods.

use std::fmt;

use serde_json::Value;

use crate::systree::AttributeValue;

/// Current in microamperes.
///
/// A unit-aware current type. Stores microamperes internally for
/// precision; convert on access. Signed, so negative currents are
/// valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Current {
    ua: i64,
}

impl Current {
    /// Creates a current from microamperes.
    pub const fn from_ua(ua: i64) -> Self {
        Self { ua }
    }

    /// Creates a current from milliamperes.
    pub const fn from_ma(ma: i64) -> Self {
        Self { ua: ma * 1_000 }
    }

    /// Returns the current in microamperes.
    pub const fn ua(&self) -> i64 {
        self.ua
    }

    /// Returns the current in milliamperes.
    pub const fn ma(&self) -> i64 {
        self.ua / 1_000
    }

    /// Returns the current in amperes.
    pub const fn amperes(&self) -> f32 {
        self.ua as f32 / 1_000_000.0
    }
}

/// Renders in amperes, so a name takes the `_a` suffix.
impl AttributeValue for Current {
    const UNIT: Option<&'static str> = Some("a");

    fn to_json(&self) -> Value {
        Value::from(self.ua as f64 / 1_000_000.0)
    }
}

impl fmt::Display for Current {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3} A", self.amperes())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_ma() {
        let i = Current::from_ma(15_250);
        assert_eq!(i.ua(), 15_250_000);
        assert_eq!(i.ma(), 15_250);
        assert_eq!(i.amperes(), 15.25);
    }

    #[test]
    fn negative() {
        let i = Current::from_ma(-500);
        assert_eq!(i.amperes(), -0.5);
        assert!(i < Current::default());
    }

    #[test]
    fn renders_as_the_decimal_amperes_it_holds() {
        assert_eq!(Current::from_ma(1_234).to_json(), json!(1.234));
    }

    #[test]
    fn display() {
        assert_eq!(Current::from_ma(15_250).to_string(), "15.250 A");
    }
}
