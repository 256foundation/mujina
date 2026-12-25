//! Environment variables that map to systree paths.
//!
//! MIP-0001 UR3 makes the environment a layer of the cascade and
//! leaves the mapping from a variable's name to a path open. Until a
//! convention settles, the table below maps each variable to the
//! paths it sets.

use serde_json::Value;

use crate::systree::Selector;
use crate::tracing::prelude::*;

use super::layers::Entry;

/// Each variable and the paths it sets.
///
/// Only CPU threads have a duty, so a selector over all boards'
/// threads reaches exactly the threads the variable means.
const VARIABLES: &[(&str, &str)] = &[(
    "MUJINA_CPUMINER_DUTY",
    "/boards/*/threads/*/target_duty_percent",
)];

/// Reads the environment into entries.
pub fn read() -> Vec<Entry> {
    VARIABLES
        .iter()
        .filter_map(|(variable, selector)| {
            let text = std::env::var(variable).ok()?;
            let selector: Selector = selector.parse().expect("a selector written here is valid");
            match scalar(&text) {
                Ok(value) => Some(Entry::new(selector, value)),
                Err(e) => {
                    warn!(%variable, error = %e, "ignoring an unreadable environment variable");
                    None
                }
            }
        })
        .collect()
}

/// Parses one variable's text as a JSON value.
///
/// YAML's scalar rules parse `40` as a number, `true` as a boolean,
/// `null` as null, and anything else as a string without requiring
/// quotes.
fn scalar(text: &str) -> Result<Value, serde_saphyr::Error> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
    };
    serde_saphyr::from_str_with_options(text, options)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_variable_reads_as_the_kind_of_value_it_looks_like() {
        assert_eq!(scalar("40").unwrap(), json!(40));
        assert_eq!(scalar("1.15").unwrap(), json!(1.15));
        assert_eq!(scalar("true").unwrap(), json!(true));
        assert_eq!(scalar("null").unwrap(), json!(null));
        assert_eq!(scalar("off").unwrap(), json!("off"));
        assert_eq!(
            scalar("stratum+tcp://pool:3333").unwrap(),
            json!("stratum+tcp://pool:3333")
        );
    }
}
