//! Power type for representing what a rail delivers.
//!
//! Stores power internally as microwatts (i64) for precision,
//! following the pattern of `std::time::Duration`. Convert on
//! access via the unit-specific methods.

use std::fmt;

use serde_json::Value;

use crate::systree::AttributeValue;

/// Power in microwatts.
///
/// A unit-aware power type. Stores microwatts internally for
/// precision; convert on access. Signed, as [`Current`] is.
///
/// [`Current`]: super::Current
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Power {
    uw: i64,
}

impl Power {
    /// Creates a power from microwatts.
    pub const fn from_uw(uw: i64) -> Self {
        Self { uw }
    }

    /// Creates a power from milliwatts.
    pub const fn from_mw(mw: i64) -> Self {
        Self { uw: mw * 1_000 }
    }

    /// Returns the power in microwatts.
    pub const fn uw(&self) -> i64 {
        self.uw
    }

    /// Returns the power in milliwatts.
    pub const fn mw(&self) -> i64 {
        self.uw / 1_000
    }

    /// Returns the power in watts.
    pub const fn watts(&self) -> f32 {
        self.uw as f32 / 1_000_000.0
    }
}

/// Renders in watts, so a name takes the `_w` suffix.
impl AttributeValue for Power {
    const UNIT: Option<&'static str> = Some("w");

    fn to_json(&self) -> Value {
        Value::from(self.uw as f64 / 1_000_000.0)
    }
}

impl fmt::Display for Power {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3} W", self.watts())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_mw() {
        let p = Power::from_mw(17_500);
        assert_eq!(p.uw(), 17_500_000);
        assert_eq!(p.mw(), 17_500);
        assert_eq!(p.watts(), 17.5);
    }

    #[test]
    fn ordering() {
        assert!(Power::from_mw(900) < Power::from_mw(17_500));
        assert!(Power::from_mw(-1) < Power::default());
    }

    #[test]
    fn renders_as_the_decimal_watts_it_holds() {
        assert_eq!(Power::from_mw(17_537).to_json(), json!(17.537));
    }

    #[test]
    fn display() {
        assert_eq!(Power::from_mw(17_500).to_string(), "17.500 W");
    }
}
