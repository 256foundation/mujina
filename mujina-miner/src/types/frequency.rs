//! Frequency type for representing clock rates and oscillation frequencies.
//!
//! Stores frequency internally as microhertz (u64) for precision,
//! following the pattern of `std::time::Duration`. Convert on access
//! via the unit-specific methods.

use std::fmt;

use serde_json::Value;

use crate::systree::{AttributeValue, SettingValue, ValueError};

const UHZ_PER_HZ: u64 = 1_000_000;
const UHZ_PER_KHZ: u64 = 1_000_000_000;

/// Frequency in microhertz.
///
/// A unit-aware frequency type. Stores microhertz internally for
/// precision and converts on access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Frequency {
    uhz: u64,
}

impl Frequency {
    /// Creates a frequency from microhertz.
    pub const fn from_uhz(uhz: u64) -> Self {
        Self { uhz }
    }

    /// Creates a frequency from Hz, saturating on overflow.
    pub const fn from_hz(hz: u64) -> Self {
        Self {
            uhz: hz.saturating_mul(UHZ_PER_HZ),
        }
    }

    /// Creates a frequency from kHz.
    pub const fn from_khz(khz: u32) -> Self {
        Self {
            uhz: khz as u64 * UHZ_PER_KHZ,
        }
    }

    /// Creates a frequency from MHz, rounded to the nearest Hz.
    pub const fn from_mhz(mhz: f32) -> Self {
        let scaled = mhz as f64 * 1_000_000.0;
        let hz = if scaled > 0.0 {
            (scaled + 0.5) as u64
        } else {
            0
        };
        Self::from_hz(hz)
    }

    /// Returns the frequency in microhertz.
    pub const fn uhz(&self) -> u64 {
        self.uhz
    }

    /// Returns the frequency in whole Hz.
    pub const fn hz(&self) -> u64 {
        self.uhz / UHZ_PER_HZ
    }

    /// Returns the frequency in kHz, saturating at `u32::MAX`.
    pub const fn khz(&self) -> u32 {
        let khz = self.uhz / UHZ_PER_KHZ;
        if khz > u32::MAX as u64 {
            u32::MAX
        } else {
            khz as u32
        }
    }

    /// Returns the frequency in MHz.
    pub const fn mhz(&self) -> f32 {
        self.uhz as f32 / 1_000_000_000_000.0
    }
}

/// Renders in Hz, so a name takes the `_hz` suffix.
impl AttributeValue for Frequency {
    const UNIT: Option<&'static str> = Some("hz");

    fn to_json(&self) -> Value {
        Value::from(self.uhz as f64 / UHZ_PER_HZ as f64)
    }
}

impl SettingValue for Frequency {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        let Some(hz) = value.as_f64() else {
            return Err(ValueError::WrongType("a frequency in Hz"));
        };
        let uhz = (hz * UHZ_PER_HZ as f64).round();
        if !hz.is_finite() || hz < 0.0 || !uhz.is_finite() || uhz >= u64::MAX as f64 {
            return Err(ValueError::Rejected(format!(
                "{hz} is out of range for a frequency"
            )));
        }
        Ok(Self::from_uhz(uhz as u64))
    }
}

impl fmt::Display for Frequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.2} MHz", self.mhz())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn from_uhz() {
        let freq = Frequency::from_uhz(500_000);
        assert_eq!(freq.uhz(), 500_000);
        assert_eq!(freq.hz(), 0);
        assert_eq!(freq.to_json(), json!(0.5));
    }

    #[test]
    fn from_hz() {
        let freq = Frequency::from_hz(25_000_000);
        assert_eq!(freq.uhz(), 25_000_000_000_000);
        assert_eq!(freq.hz(), 25_000_000);
        assert_eq!(freq.khz(), 25_000);
        assert_eq!(freq.mhz(), 25.0);
    }

    #[test]
    fn from_khz() {
        let freq = Frequency::from_khz(25_000);
        assert_eq!(freq.hz(), 25_000_000);
        assert_eq!(freq.khz(), 25_000);
        assert_eq!(freq.mhz(), 25.0);
    }

    #[test]
    fn from_mhz() {
        let freq = Frequency::from_mhz(400.0);
        assert_eq!(freq.mhz(), 400.0);
        assert_eq!(freq.khz(), 400_000);
        assert_eq!(freq.hz(), 400_000_000);
    }

    #[test]
    fn what_it_renders_reads_back_as_the_same_frequency() {
        for frequency in [
            Frequency::from_hz(487_500_000),
            Frequency::from_uhz(500_000),
        ] {
            let read = Frequency::from_json(&frequency.to_json()).expect("a frequency");
            assert_eq!(read, frequency);
        }
    }

    #[test]
    fn reads_fractional_hz_from_json() {
        assert_eq!(
            Frequency::from_json(&json!(400_000_000.0)).unwrap(),
            Frequency::from_mhz(400.0)
        );
        assert_eq!(
            Frequency::from_json(&json!(4e8)).unwrap(),
            Frequency::from_mhz(400.0)
        );
        assert_eq!(
            Frequency::from_json(&json!(0.5)).unwrap(),
            Frequency::from_uhz(500_000)
        );
        assert_eq!(
            Frequency::from_json(&json!(400_000_000.25)).unwrap(),
            Frequency::from_uhz(400_000_000_250_000)
        );
        assert!(matches!(
            Frequency::from_json(&json!(-0.1)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            Frequency::from_json(&json!(-1.0)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            Frequency::from_json(&json!("fast")),
            Err(ValueError::WrongType(_))
        ));
    }

    #[test]
    fn fractional_mhz() {
        let freq = Frequency::from_mhz(62.5);
        assert_eq!(freq.hz(), 62_500_000);
        assert_eq!(freq.mhz(), 62.5);
    }

    #[test]
    fn ordering() {
        let low = Frequency::from_mhz(50.0);
        let high = Frequency::from_mhz(600.0);
        assert!(low < high);
    }

    #[test]
    fn default_is_zero() {
        let freq = Frequency::default();
        assert_eq!(freq.hz(), 0);
    }

    #[test]
    fn from_mhz_rounds_to_nearest_hz() {
        // 0.29 in f32 is slightly below 0.29; rounding produces
        // 290_000 Hz.
        assert_eq!(Frequency::from_mhz(0.29).hz(), 290_000);
        assert_eq!(Frequency::from_mhz(-1.0).hz(), 0);
    }

    #[test]
    fn khz_saturates_on_overflow() {
        assert_eq!(Frequency::from_hz(u64::MAX).khz(), u32::MAX);
    }

    #[test]
    fn rejects_overflowing_json_numbers() {
        assert!(matches!(
            Frequency::from_json(&json!(1e40)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            Frequency::from_json(&json!(2e13)),
            Err(ValueError::Rejected(_))
        ));
    }
}
