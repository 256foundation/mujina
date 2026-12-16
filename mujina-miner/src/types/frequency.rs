//! Frequency type for representing clock rates and oscillation frequencies.
//!
//! Stores frequency internally as Hz (u64) for precision, following the
//! pattern of `std::time::Duration`. Convert on access via the unit-
//! specific methods.

use std::fmt;

use serde_json::Value;

use crate::systree::{AttributeValue, SettingValue, ValueError};

/// Frequency in Hz.
///
/// A unit-aware frequency type. Stores Hz internally for precision;
/// convert on access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Frequency {
    hz: u64,
}

impl Frequency {
    /// Creates a frequency from Hz.
    pub const fn from_hz(hz: u64) -> Self {
        Self { hz }
    }

    /// Creates a frequency from kHz.
    pub const fn from_khz(khz: u32) -> Self {
        Self {
            hz: khz as u64 * 1_000,
        }
    }

    /// Creates a frequency from MHz.
    pub const fn from_mhz(mhz: f32) -> Self {
        let scaled = mhz as f64 * 1_000_000.0;
        let hz = if scaled > 0.0 {
            (scaled + 0.5) as u64
        } else {
            0
        };
        Self { hz }
    }

    /// Returns the frequency in Hz.
    pub const fn hz(&self) -> u64 {
        self.hz
    }

    /// Returns the frequency in kHz, saturating at `u32::MAX`.
    pub const fn khz(&self) -> u32 {
        let khz = self.hz / 1_000;
        if khz > u32::MAX as u64 {
            u32::MAX
        } else {
            khz as u32
        }
    }

    /// Returns the frequency in MHz.
    pub const fn mhz(&self) -> f32 {
        self.hz as f32 / 1_000_000.0
    }
}

/// Renders in Hz, so a name takes the `_hz` suffix.
impl AttributeValue for Frequency {
    const UNIT: Option<&'static str> = Some("hz");

    fn to_json(&self) -> Value {
        Value::from(self.hz())
    }
}

impl SettingValue for Frequency {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        if let Some(hz) = value.as_u64() {
            return Ok(Self::from_hz(hz));
        }
        // A YAML or JSON writer may put a whole number of Hz down as
        // a float, as in 400000000.0 or 4e8.
        if let Some(hz) = value.as_f64() {
            if !hz.is_finite() || hz >= u64::MAX as f64 {
                return Err(ValueError::Rejected(format!(
                    "{hz} is out of range for a frequency"
                )));
            }
            if hz >= 0.0 && hz.fract() == 0.0 {
                return Ok(Self::from_hz(hz as u64));
            }
        }
        Err(ValueError::WrongType("a frequency in whole Hz"))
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
    fn from_hz() {
        let freq = Frequency::from_hz(25_000_000);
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
        let frequency = Frequency::from_hz(487_500_000);

        let read = Frequency::from_json(&frequency.to_json()).expect("a frequency");
        assert_eq!(read, frequency);
    }

    #[test]
    fn reads_a_whole_number_of_hz_written_as_a_float() {
        let read = |value| Frequency::from_json(&value).ok();

        assert_eq!(read(json!(400_000_000.0)), Some(Frequency::from_mhz(400.0)));
        assert_eq!(read(json!(4e8)), Some(Frequency::from_mhz(400.0)));
        assert_eq!(read(json!(400_000_000.5)), None);
        assert_eq!(read(json!(-1.0)), None);
        assert_eq!(read(json!("fast")), None);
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
            Frequency::from_json(&json!(2e19)),
            Err(ValueError::Rejected(_))
        ));
    }
}
