//! The YAML form of a configuration file.
//!
//! A document mirrors the tree. Each mapping key is a path segment,
//! and each scalar is the value of the setting at the path its keys
//! spell out. A key may contain `*`, which stands for any name, so one
//! entry can reach the same setting on all boards of a model.
//!
//! ```yaml
//! boards:
//!   bitaxe-gamma-e2f56f9b:
//!     regulators:
//!       core:
//!         target_max_voltage_v: 1.2
//!   emberone-00-*:
//!     threads:
//!       "*":
//!         target_power_fraction: 0.8
//! ```

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

use crate::systree::{Path, Selector, leaves};
use crate::tracing::prelude::*;

use super::layers::Entry;

/// Parses a YAML configuration document into entries.
pub fn read(text: &str) -> Result<Vec<Entry>> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
    };
    let document: Value = serde_saphyr::from_str_with_options(text, options)
        .context("failed to parse the configuration document")?;

    match document {
        Value::Null => Ok(Vec::new()),
        Value::Object(_) => Ok(leaves(&document, &Path::root())
            .into_iter()
            .map(|(path, value)| Entry::new(Selector::from(&path), value))
            .collect()),
        _ => bail!("the top level of a configuration document has to be a mapping"),
    }
}

/// Serializes entries into a YAML configuration document.
pub fn write(entries: &[Entry]) -> Result<String> {
    serde_saphyr::to_string(&nest(entries)).context("failed to write the configuration document")
}

/// Nests entries back into one document.
///
/// A mapping key is either a value or a branch, so a document cannot
/// represent an entry whose path runs through another entry's value.
/// The entry placed first stays, and the other is left out with a
/// warning.
fn nest(entries: &[Entry]) -> Value {
    let mut document = Map::new();

    for entry in entries {
        let segments: Vec<&str> = entry.selector().segments().collect();
        if !place(&mut document, &segments, entry.value()) {
            warn!(
                selector = %entry.selector(),
                "leaving out an entry whose path crosses another entry"
            );
        }
    }

    Value::Object(document)
}

/// Sets a value at the path its names spell, creating branches on
/// the way down.
///
/// Returns false when a value occupies a name where a branch is
/// needed, or a branch occupies the name the value would take.
fn place(members: &mut Map<String, Value>, names: &[&str], value: &Value) -> bool {
    let Some((&name, rest)) = names.split_first() else {
        return false;
    };

    if rest.is_empty() {
        if matches!(members.get(name), Some(Value::Object(_))) {
            return false;
        }
        members.insert(name.to_string(), value.clone());
        return true;
    }

    let branch = members
        .entry(name)
        .or_insert_with(|| Value::Object(Map::new()));
    match branch {
        Value::Object(branch) => place(branch, rest, value),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_nested_mapping_names_a_path_per_scalar() {
        let entries = read(
            "\
boards:
  bitaxe-gamma-e2f5:
    regulators:
      core:
        target_voltage_v: 1.2
    fans:
      \"0\":
        target_duty_percent: 60
",
        )
        .expect("a valid document");

        let named: Vec<_> = entries
            .iter()
            .map(|entry| (entry.selector().to_string(), entry.value().clone()))
            .collect();
        assert_eq!(
            named,
            vec![
                (
                    "/boards/bitaxe-gamma-e2f5/fans/0/target_duty_percent".to_string(),
                    json!(60)
                ),
                (
                    "/boards/bitaxe-gamma-e2f5/regulators/core/target_voltage_v".to_string(),
                    json!(1.2)
                ),
            ]
        );
    }

    #[test]
    fn a_wildcard_key_names_each_member() {
        let entries = read(
            "\
boards:
  \"*\":
    threads:
      \"*\":
        target_duty_percent: 40
",
        )
        .expect("a valid document");

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].selector().to_string(),
            "/boards/*/threads/*/target_duty_percent"
        );
        assert!(!entries[0].selector().is_exact());
    }

    #[test]
    fn null_is_a_value_of_its_own() {
        let entries =
            read("boards:\n  x:\n    target_voltage_v: null\n").expect("a valid document");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].value(), &Value::Null);
    }

    #[test]
    fn yaml_1_1_boolean_words_remain_strings() {
        let entries = read("boards:\n  x:\n    mode: off\n").expect("a valid document");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].value(), &json!("off"));
    }

    #[test]
    fn a_document_that_is_not_a_mapping_is_refused() {
        assert!(read("5").is_err());
        assert!(read("- boards\n- sources\n").is_err());
        assert!(read("boards: [unclosed").is_err());
    }

    #[test]
    fn an_empty_document_holds_no_entries() {
        assert!(read("").expect("a valid document").is_empty());
        assert!(
            read("# only a comment\n")
                .expect("a valid document")
                .is_empty()
        );
    }

    /// Returns an entry setting a selector to a value.
    fn entry(selector: &str, value: Value) -> Entry {
        Entry::new(selector.parse().expect("a valid selector"), value)
    }

    #[test]
    fn an_entry_under_another_entrys_value_is_left_out() {
        let value = entry("/boards/*", json!(5));
        let beneath = entry("/boards/*/threads/*/target_duty_percent", json!(40));

        let written = write(&[value.clone(), beneath]).expect("a document");

        assert_eq!(read(&written).expect("a valid document"), vec![value]);
    }

    #[test]
    fn an_entry_over_another_entrys_branch_is_left_out() {
        let beneath = entry("/boards/*/threads/*/target_duty_percent", json!(40));
        let value = entry("/boards/*", json!(5));

        let written = write(&[beneath.clone(), value]).expect("a document");

        assert_eq!(read(&written).expect("a valid document"), vec![beneath]);
    }

    #[test]
    fn entries_survive_a_round_trip() {
        let text = "\
boards:
  cpu-miner-0:
    threads:
      \"*\":
        target_duty_percent: 40
";
        let entries = read(text).expect("a valid document");

        let written = write(&entries).expect("a document");

        assert_eq!(read(&written).expect("a valid document"), entries);
    }
}
