//! `AttributeValue` and `SettingValue` implementations for primitives.
//!
//! Quantity types state their own unit and JSON form at the point
//! of definition. The types below need no unit and render as
//! themselves.

use serde_json::Value;

use super::attribute::{AttributeValue, SettingValue, ValueError};

/// Implements the attribute traits for types that serde_json renders
/// natively.
///
/// A float that is not finite has no JSON form, and renders as
/// null.
macro_rules! renders_as_itself {
    ($($type:ty),* $(,)?) => {
        $(
            impl AttributeValue for $type {
                fn to_json(&self) -> Value {
                    Value::from(self.clone())
                }
            }

            impl SettingValue for $type {
                fn from_json(value: &Value) -> Result<Self, ValueError> {
                    serde_json::from_value(value.clone())
                        .map_err(|_| ValueError::WrongType(stringify!($type)))
                }
            }
        )*
    };
}

renders_as_itself!(bool, u8, u16, u32, u64, i8, i16, i32, i64, f64, String);

/// Renders as the shortest decimal that reads back as the same
/// `f32`.
///
/// JSON stores numbers as `f64`. An `f32` widened to `f64` keeps its
/// binary value, which prints with digits the `f32` never had, so
/// 1.15 would render as 1.149999976158142.
impl AttributeValue for f32 {
    fn to_json(&self) -> Value {
        self.to_string()
            .parse::<f64>()
            .map_or(Value::Null, Value::from)
    }
}

impl SettingValue for f32 {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        let Some(n) = value.as_f64() else {
            return Err(ValueError::WrongType("f32"));
        };
        let narrowed = n as f32;
        if !narrowed.is_finite() {
            return Err(ValueError::Rejected(format!("{n} is out of range for f32")));
        }
        Ok(narrowed)
    }
}

/// An unmeasured value or unset setting renders as null.
///
/// It inherits the unit from the wrapped type, so a missing
/// voltage still attaches at `voltage_v`.
impl<T: AttributeValue> AttributeValue for Option<T> {
    const UNIT: Option<&'static str> = T::UNIT;

    fn to_json(&self) -> Value {
        match self {
            Some(value) => value.to_json(),
            None => Value::Null,
        }
    }
}

/// Null is a value, not an absence.
///
/// An unset setting lets the daemon decide, which a client can
/// request explicitly. A layer that omits the path is a different
/// case and never reaches this method.
impl<T: SettingValue> SettingValue for Option<T> {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        match value {
            Value::Null => Ok(None),
            value => T::from_json(value).map(Some),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn f32_rejects_overflowing_json_numbers() {
        assert_eq!(f32::from_json(&json!(1.25)).unwrap(), 1.25);
        assert!(matches!(
            f32::from_json(&json!(1e40)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            f32::from_json(&json!(-1e40)),
            Err(ValueError::Rejected(_))
        ));
        assert!(matches!(
            f32::from_json(&json!("nope")),
            Err(ValueError::WrongType("f32"))
        ));
    }
}
