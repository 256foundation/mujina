//! Tests for the tree, its cursors, and its guards.

use std::fmt;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_stream::StreamExt;

use super::*;
use crate::testing::limits::{attach_limits, in_order};

/// Returns a cursor on the root of an empty tree.
fn root() -> Cursor {
    Tree::new(Arc::new(Unconfigured)).root()
}

/// A test type with a unit, simulating quantity types a board
/// reports.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
struct Volts(f64);

impl AttributeValue for Volts {
    const UNIT: Option<&'static str> = Some("v");

    fn to_json(&self) -> Value {
        json!(self.0)
    }
}

impl SettingValue for Volts {
    fn from_json(value: &Value) -> Result<Self, ValueError> {
        match value.as_f64() {
            Some(volts) => Ok(Self(volts)),
            None => Err(ValueError::WrongType("a voltage in volts")),
        }
    }
}

impl fmt::Display for Volts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3} V", self.0)
    }
}

#[test]
fn an_attribute_starts_at_the_value_it_was_given() {
    let temperature = root().report("asic", Some(61.5));

    assert_eq!(temperature.get(), Some(61.5));
}

#[test]
fn a_write_replaces_the_value() {
    let root = root();
    let temperature = root.report("asic", None);

    root.write().set(&temperature, Some(61.5));

    assert_eq!(temperature.get(), Some(61.5));
}

#[test]
fn a_guard_reads_back_what_it_wrote() {
    let root = root();
    let rpm = root.report("rpm", 0u32);

    let mut fans = root.write();
    fans.set(&rpm, 4200);

    assert_eq!(fans.get(&rpm), 4200);
}

#[test]
fn subscribers_wait_for_the_whole_group() {
    let root = root();
    let voltage = root.report("voltage_uv", 0u64);
    let current = root.report("current_ma", 0u64);
    let mut on_voltage = voltage.subscribe();

    let mut rail = root.write();
    rail.set(&voltage, 1_150_000);
    rail.set(&current, 15_000);
    assert!(
        !on_voltage.has_changed().unwrap(),
        "woke before the group was finished"
    );
    drop(rail);

    assert!(on_voltage.has_changed().unwrap());
    assert_eq!(*on_voltage.borrow_and_update(), 1_150_000);
    assert_eq!(current.get(), 15_000);
    assert!(
        !on_voltage.has_changed().unwrap(),
        "woke twice for one group"
    );
}

#[test]
fn writing_the_value_that_is_already_there_wakes_nobody() {
    let root = root();
    let temperature = root.report("asic", Some(61.5));
    let watcher = temperature.subscribe();

    root.write().set(&temperature, Some(61.5));

    assert!(!watcher.has_changed().unwrap());
}

#[test]
fn subscribers_outlive_the_handle() {
    let root = root();
    let temperature = root.report("asic", Some(61.5));
    let watcher = temperature.subscribe();

    drop(temperature);

    assert_eq!(*watcher.borrow(), Some(61.5));
    assert!(
        watcher.has_changed().is_ok(),
        "the tree let go of the attribute with its handle"
    );
}

#[tokio::test]
async fn following_an_attribute_starts_at_its_current_value() {
    let root = root();
    let hashes = root.report("hashes_per_s", 0u64);
    let mut published = hashes.follow();

    assert_eq!(published.next().await, Some(0));

    root.write().set(&hashes, 1_200_000_000_000);

    assert_eq!(published.next().await, Some(1_200_000_000_000));
}

#[test]
fn a_document_nests_values_by_path() {
    let root = root();
    let board = root.child("boards").child("bitaxe-e2f56f9b");
    board.report("model", "Bitaxe Gamma".to_string());
    board.report("asic_temperature_c", Some(61.5));
    board
        .child("threads")
        .child("0")
        .report("hashes_per_s", 1_200u64);

    assert_eq!(
        root.render_json(),
        Some(json!({
            "boards": {
                "bitaxe-e2f56f9b": {
                    "model": "Bitaxe Gamma",
                    "asic_temperature_c": 61.5,
                    "threads": {"0": {"hashes_per_s": 1200}},
                }
            }
        }))
    );
}

#[test]
fn a_unit_joins_the_name_of_the_leaf() {
    let root = root();
    let regulator = root.child("regulators").child("core");
    regulator.report("voltage", Some(Volts(1.15)));
    regulator.report("target_voltage", None::<Volts>);

    assert_eq!(
        root.render_json(),
        Some(json!({
            "regulators": {
                "core": {"voltage_v": 1.15, "target_voltage_v": null}
            }
        }))
    );
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "supplies its unit")]
fn a_name_that_repeats_the_unit_of_its_type_is_caught() {
    root().report("voltage_v", Some(Volts(1.15)));
}

#[test]
fn a_cursor_on_an_attribute_renders_the_value_alone() {
    let root = root();
    let regulator = root.child("regulators").child("core");
    regulator.report("voltage", Some(Volts(1.15)));

    assert_eq!(
        regulator.child("voltage_v").render_json(),
        Some(json!(1.15))
    );
}

#[test]
fn a_missing_node_and_a_null_value_stay_apart() {
    let root = root();
    let board = root.child("boards").child("x");
    board.report("temperature_c", None::<f64>);

    assert_eq!(
        board.child("temperature_c").render_json(),
        Some(Value::Null)
    );
    assert_eq!(root.child("boards").child("gone").render_json(), None);
    assert_eq!(
        Tree::new(Arc::new(Unconfigured)).root().render_json(),
        None,
        "empty tree returns None"
    );
}

#[test]
fn a_float_with_no_json_form_renders_as_null() {
    let root = root();
    root.report("efficiency", f64::NAN);

    assert_eq!(root.render_json(), Some(json!({"efficiency": null})));
}

#[test]
fn a_single_precision_float_renders_as_the_decimal_it_holds() {
    let root = root();
    root.report("power_fraction", 0.7f32);
    root.report("ceiling", f32::INFINITY);

    assert_eq!(
        root.render_json(),
        Some(json!({"power_fraction": 0.7, "ceiling": null}))
    );
}

#[test]
fn a_sibling_sharing_a_prefix_stays_out_of_the_document() {
    let root = root();
    let boards = root.child("boards");
    boards.child("x").report("hashes_per_s", 1u64);
    boards.child("x-2").report("hashes_per_s", 2u64);

    assert_eq!(
        boards.child("x").render_json(),
        Some(json!({"hashes_per_s": 1}))
    );
}

#[test]
fn a_value_where_a_branch_belongs_stays_out_of_the_document() {
    let root = root();
    root.report("boards", 1u32);
    root.child("boards").report("count", 2u32);

    assert_eq!(root.render_json(), Some(json!({"boards": 1})));
}

#[test]
fn an_attach_sees_a_path_that_crosses_another() {
    let root = root();
    root.child("boards").child("x").report("count", 1u32);
    root.report("model", 2u32);
    let crossing = |pointer: &str| {
        let attributes = root.read();
        tree::crosses(
            attributes.attributes(),
            &pointer.parse().expect("valid pointer"),
        )
    };

    assert!(crossing("/boards"), "a value over a branch");
    assert!(crossing("/boards/x"), "a value over a branch");
    assert!(crossing("/model/year"), "a value under a value");
    assert!(!crossing("/boards/x/count"), "the same path");
    assert!(!crossing("/boards/x-2/count"), "a sibling sharing a prefix");
    assert!(!crossing("/boards/y"), "a sibling");
}

#[test]
fn several_readers_hold_the_tree_at_once() {
    let root = root();
    let hashes = root.report("hashes_per_s", 1_200u64);
    let first = root.read();
    let (read, has_read) = mpsc::channel();

    let second = thread::spawn({
        let (root, hashes) = (root.clone(), hashes.clone());
        move || {
            let value = root.read().get(&hashes);
            read.send(value).expect("the test is waiting");
        }
    });

    assert_eq!(
        has_read.recv_timeout(Duration::from_secs(5)),
        Ok(first.get(&hashes)),
        "a second reader waited for the first"
    );
    second.join().expect("the second reader finished");
}

#[test]
fn a_group_of_writes_waits_for_a_reader() {
    let root = root();
    let voltage = root.report("voltage_uv", 0u64);
    let current = root.report("current_ma", 0u64);
    let reading = root.read();
    let (started, has_started) = mpsc::channel();
    let (finished, has_finished) = mpsc::channel();

    let rail = thread::spawn({
        let (root, voltage, current) = (root.clone(), voltage.clone(), current.clone());
        move || {
            started.send(()).expect("the test is waiting");
            let mut group = root.write();
            group.set(&voltage, 1_150_000);
            group.set(&current, 15_000);
            drop(group);
            finished.send(()).expect("the test is waiting");
        }
    });

    // Long enough for the writer to finish if the reader did not
    // block it.
    has_started.recv().expect("the writer started");
    assert!(
        has_finished
            .recv_timeout(Duration::from_millis(50))
            .is_err(),
        "writes proceeded while a reader held the tree"
    );
    assert_eq!((reading.get(&voltage), reading.get(&current)), (0, 0));
    drop(reading);

    rail.join().expect("the writer finished");
    assert_eq!((voltage.get(), current.get()), (1_150_000, 15_000));
}

/// A resolver answering from a list of entries a test can change.
struct Layers {
    entries: Mutex<Vec<(Selector, Value)>>,

    /// Runs once, inside the next resolve.
    interruption: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Layers {
    /// Returns layers containing one entry.
    fn holding(selector: &str, value: Value) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(vec![(rule(selector), value)]),
            interruption: Mutex::new(None),
        })
    }

    /// Returns empty layers.
    fn holding_nothing() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            interruption: Mutex::new(None),
        })
    }

    /// Returns layers with an entry for each selector given.
    fn supplying(entries: &[(&str, Value)]) -> Arc<Self> {
        let layers = Self::holding_nothing();
        layers.supply(entries);
        layers
    }

    /// Replaces all entries with one.
    fn hold(&self, selector: &str, value: Value) {
        *self.entries.lock() = vec![(rule(selector), value)];
    }

    /// Replaces the entries with the ones given.
    fn supply(&self, entries: &[(&str, Value)]) {
        *self.entries.lock() = entries
            .iter()
            .map(|(selector, value)| (rule(selector), value.clone()))
            .collect();
    }

    /// Drops all entries.
    fn clear(&self) {
        self.entries.lock().clear();
    }

    /// Runs a closure inside the next resolve, after its answer is
    /// taken and before it returns.
    fn interrupt_next_resolve(&self, interruption: impl FnOnce() + Send + 'static) {
        *self.interruption.lock() = Some(Box::new(interruption));
    }
}

impl Resolver for Layers {
    fn resolve(&self, path: &Path) -> Option<(Value, Origin)> {
        let answer = self
            .entries
            .lock()
            .iter()
            .find(|(selector, _)| selector.matches(path))
            .map(|(_, value)| (value.clone(), Origin::Admin));

        let interruption = self.interruption.lock().take();
        if let Some(interruption) = interruption {
            interruption();
        }

        answer
    }

    fn keeps_member(&self, member: &Path) -> bool {
        let opening = Selector::exactly(member);
        self.entries
            .lock()
            .iter()
            .any(|(selector, _)| selector.starts_with(&opening))
    }
}

/// Returns a tree over the given layers.
fn tree_over(resolver: Arc<dyn Resolver>) -> Arc<Tree> {
    Tree::new(resolver)
}

/// Parses a path that must be valid.
fn path(pointer: &str) -> Path {
    pointer.parse().expect("valid pointer")
}

/// Parses a selector that must be valid.
fn rule(pointer: &str) -> Selector {
    pointer.parse().expect("valid pointer")
}

#[test]
fn a_setting_no_layer_supplies_keeps_its_default() {
    let target = root().setting("target_voltage", Some(Volts(1.15)));

    assert_eq!(target.get(), Some(Volts(1.15)));
    assert_eq!(target.origin(), Origin::Builtin);
}

#[test]
fn a_setting_resolves_as_it_is_created() {
    let tree = tree_over(Layers::holding("/boards/*/target_voltage_v", json!(1.25)));

    let target = tree
        .root()
        .child("boards")
        .child("x")
        .setting("target_voltage", None::<Volts>);

    assert_eq!(target.get(), Some(Volts(1.25)));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn a_configured_value_the_attribute_rejects_leaves_the_default() {
    let tree = tree_over(Layers::holding("/target_voltage_v", json!(9.0)));

    let target = tree.root().setting_checked(
        "target_voltage",
        Some(Volts(1.15)),
        within(Volts(0.0)..=Volts(2.0)),
    );

    assert_eq!(target.get(), Some(Volts(1.15)));
    assert_eq!(target.origin(), Origin::Builtin);
}

#[test]
fn a_layer_change_during_an_attach_still_reaches_the_setting() {
    let layers = Layers::holding("/target_voltage_v", json!(1.2));
    let tree = tree_over(layers.clone());
    let reload = Arc::new(Mutex::new(None));
    layers.interrupt_next_resolve({
        let (layers, tree, reload) = (layers.clone(), tree.clone(), reload.clone());
        move || {
            layers.hold("/target_voltage_v", json!(1.3));
            *reload.lock() = Some(thread::spawn(move || tree.resolve_all()));
            // Long enough for the reload to finish if the attach did
            // not block it.
            thread::sleep(Duration::from_millis(50));
        }
    });

    let target = tree.root().setting("target_voltage", None::<Volts>);
    let reload = reload.lock().take().expect("the attach resolved");
    reload.join().expect("the reload finished");

    assert_eq!(target.get(), Some(Volts(1.3)));
}

#[test]
fn a_layer_change_reaches_the_setting_and_wakes_its_subscriber() {
    let layers = Layers::holding_nothing();
    let tree = tree_over(layers.clone());
    let target = tree.root().setting("target_voltage", None::<Volts>);
    let watcher = target.subscribe();

    layers.hold("/target_voltage_v", json!(1.3));
    tree.resolve_matching(&[rule("/target_voltage_v")]);

    assert_eq!(target.get(), Some(Volts(1.3)));
    assert_eq!(target.origin(), Origin::Admin);
    assert!(watcher.has_changed().expect("the attribute is alive"));
}

#[test]
fn a_layer_change_leaves_alone_what_its_selectors_do_not_name() {
    let layers = Layers::holding_nothing();
    let tree = tree_over(layers.clone());
    let boards = tree.root().child("boards");
    let named = boards.child("x").setting("target_voltage", None::<Volts>);
    let other = boards.child("y").setting("target_voltage", None::<Volts>);

    layers.hold("/boards/*/target_voltage_v", json!(1.3));
    tree.resolve_matching(&[rule("/boards/x/target_voltage_v"), rule("/fans/*/rpm")]);

    assert_eq!(named.get(), Some(Volts(1.3)));
    assert_eq!(other.get(), None);
}

#[test]
fn a_client_cannot_write_a_value_the_daemon_reports() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root().report("asic_temperature", Some(61.5));

    let refused = tree.check(&rule("/asic_temperature"), &json!(20.0));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::Reported))
    ));
}

#[test]
fn a_write_to_no_attribute_is_an_error_rather_than_a_new_attribute() {
    let tree = Tree::new(Arc::new(Unconfigured));

    let refused = tree.check(&rule("/boards/x/target_voltage_v"), &json!(1.2));

    assert!(matches!(refused, Err(WriteError::NoSuchAttribute(_))));
    assert_eq!(tree.render(&Path::root()), None);
}

#[test]
fn a_write_to_a_branch_is_refused_as_a_branch() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root()
        .child("boards")
        .child("x")
        .setting("target_voltage", None::<Volts>);

    let branch = tree.check(&rule("/boards/x"), &json!(5));
    let nothing = tree.check(&rule("/boards/y"), &json!(5));

    assert!(
        matches!(&branch, Err(WriteError::Branch(at)) if *at == path("/boards/x")),
        "{branch:?}"
    );
    assert!(
        matches!(nothing, Err(WriteError::NoSuchAttribute(_))),
        "{nothing:?}"
    );
}

#[test]
fn a_rule_that_matches_a_branch_is_refused_and_one_that_matches_nothing_waits() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root()
        .child("boards")
        .child("x")
        .child("regulators")
        .child("core")
        .setting("target_voltage", None::<Volts>);

    let branch = tree.check(&rule("/boards/*/regulators"), &json!(5));
    let waiting = tree.check(&rule("/racks/*/regulators"), &json!(5));

    assert!(
        matches!(&branch, Err(WriteError::Branch(at)) if *at == path("/boards/x/regulators")),
        "{branch:?}"
    );
    assert!(waiting.is_ok(), "{waiting:?}");
}

#[test]
fn an_attribute_rejects_a_value_outside_its_range() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root().setting_checked(
        "target_voltage",
        Some(Volts(1.15)),
        within(Volts(1.0)..=Volts(1.4)),
    );

    let refused = tree.check(&rule("/target_voltage_v"), &json!(2.0));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::Rejected(_)))
    ));
}

#[test]
fn a_setting_that_cannot_be_unset_rejects_a_value_outside_its_range() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root().setting_checked(
        "target_voltage",
        Volts(1.15),
        in_range(Volts(1.0)..=Volts(1.4)),
    );

    let refused = tree.check(&rule("/target_voltage_v"), &json!(2.0));
    let taken = tree.check(&rule("/target_voltage_v"), &json!(1.2));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::Rejected(_)))
    ));
    assert!(taken.is_ok(), "{taken:?}");
}

#[test]
fn an_attribute_rejects_a_value_of_the_wrong_type() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root().setting("target_voltage", Some(Volts(1.15)));

    let refused = tree.check(&rule("/target_voltage_v"), &json!("high"));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::WrongType(_)))
    ));
}

#[test]
fn a_document_splits_into_the_values_it_was_rendered_from() {
    let root = root();
    let board = root.child("boards").child("x");
    board.report("model", "Bitaxe Gamma".to_string());
    board.report("asic_temperature", None::<f64>);
    board.child("threads").child("0").report("hashes", 1_200u64);
    let document = board.render_json().expect("a board");

    assert_eq!(
        leaves(&document, board.path()),
        vec![
            (path("/boards/x/asic_temperature"), Value::Null),
            (path("/boards/x/model"), json!("Bitaxe Gamma")),
            (path("/boards/x/threads/0/hashes"), json!(1_200)),
        ]
    );
}

#[test]
fn an_empty_mapping_in_a_document_names_nothing() {
    let document = json!({"threads": {}, "fans": {"0": {}}});

    assert_eq!(leaves(&document, &path("/boards/x")), vec![]);
    assert_eq!(leaves(&json!({}), &Path::root()), vec![]);
}

#[test]
fn an_unset_setting_is_a_value_a_client_can_ask_for() {
    let layers = Layers::holding_nothing();
    let tree = tree_over(layers.clone());
    let target = tree.root().setting_checked(
        "target_voltage",
        Some(Volts(1.15)),
        within(Volts(1.0)..=Volts(1.4)),
    );

    tree.check(&rule("/target_voltage_v"), &Value::Null)
        .expect("null means the daemon decides");
    layers.hold("/target_voltage_v", Value::Null);
    tree.resolve_all();

    assert_eq!(target.get(), None);
}

#[test]
fn a_setting_no_layer_supplies_any_longer_returns_to_its_default() {
    let layers = Layers::holding("/target_voltage_v", json!(1.3));
    let tree = tree_over(layers.clone());
    let target = tree.root().setting("target_voltage", Some(Volts(1.15)));

    layers.clear();
    tree.resolve_all();

    assert_eq!(target.get(), Some(Volts(1.15)));
    assert_eq!(target.origin(), Origin::Builtin);
}

#[test]
fn a_layer_value_the_attribute_rejects_returns_it_to_its_default() {
    let layers = Layers::holding("/target_voltage_v", json!(1.3));
    let tree = tree_over(layers.clone());
    let target = tree.root().setting_checked(
        "target_voltage",
        Some(Volts(1.15)),
        within(Volts(1.0)..=Volts(1.4)),
    );
    let watcher = target.subscribe();

    layers.hold("/target_voltage_v", json!(9.0));
    tree.resolve_all();

    assert_eq!(target.get(), Some(Volts(1.15)));
    assert_eq!(target.origin(), Origin::Builtin);
    assert!(watcher.has_changed().expect("the attribute is alive"));
}

#[test]
fn only_settings_report_where_their_value_came_from() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.25)));
    let board = tree.root().child("boards").child("x");
    board.report("asic_temperature", Some(61.5));
    board.setting("target_voltage", None::<Volts>);

    assert_eq!(
        tree.render_with_origins(&path("/boards/x")),
        Some((
            json!({"asic_temperature": 61.5, "target_voltage_v": 1.25}),
            json!({"/boards/x/target_voltage_v": "admin"})
        ))
    );
    assert_eq!(tree.render_with_origins(&path("/boards/gone")), None);
}

#[test]
fn a_rule_reads_each_value_it_matches_with_the_origin_of_each_setting() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.25)));
    let boards = tree.root().child("boards");
    boards.child("x").setting("target_voltage", None::<Volts>);
    boards
        .child("y")
        .report("target_voltage", Some(Volts(1.15)));

    assert_eq!(
        tree.render_matching_with_origins(&rule("/boards/*/target_voltage_v")),
        (
            json!({"/boards/x/target_voltage_v": 1.25, "/boards/y/target_voltage_v": 1.15}),
            json!({"/boards/x/target_voltage_v": "admin"})
        )
    );
}

#[test]
fn a_rule_is_checked_against_each_attribute_it_names() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().child("boards");
    let narrow = within(Volts(1.0)..=Volts(1.2));
    let wide = within(Volts(1.0)..=Volts(1.4));
    boards
        .child("x")
        .setting_checked("target_voltage", None, narrow);
    boards
        .child("y")
        .setting_checked("target_voltage", None, wide);
    boards.child("y").report("voltage", Some(Volts(1.15)));

    let taken = tree.check(&rule("/boards/*/target_voltage_v"), &json!(1.1));
    let refused = tree.check(&rule("/boards/*/target_voltage_v"), &json!(1.3));
    let reported = tree.check(&rule("/boards/*/voltage_v"), &json!(1.1));
    let waiting = tree.check(&rule("/boards/*/fans/*/target_duty_percent"), &json!(40));

    assert!(taken.is_ok());
    assert!(
        matches!(refused, Err(WriteError::Refused(at, ValueError::Rejected(_))) if at == path("/boards/x/target_voltage_v"))
    );
    assert!(matches!(
        reported,
        Err(WriteError::Refused(_, ValueError::Reported))
    ));
    assert!(waiting.is_ok(), "a rule may wait for what it names");
    assert_eq!(
        tree.render_matching(&rule("/boards/*/target_voltage_v")),
        json!({"/boards/x/target_voltage_v": null, "/boards/y/target_voltage_v": null}),
        "a check stores nothing"
    );
}

#[test]
fn a_collection_renders_while_it_has_no_member() {
    let root = root();
    let boards = root.collection("boards");

    assert_eq!(root.render_json(), Some(json!({"boards": {}})));
    assert_eq!(boards.render_json(), Some(json!({})));
    assert_eq!(boards.child("gone").render_json(), None);

    boards
        .child("x")
        .report("model", "Bitaxe Gamma".to_string());

    assert_eq!(
        root.render_json(),
        Some(json!({"boards": {"x": {"model": "Bitaxe Gamma"}}}))
    );
    assert_eq!(
        boards.render_json(),
        Some(json!({"x": {"model": "Bitaxe Gamma"}}))
    );
}

#[test]
fn a_collection_is_not_a_value_a_client_can_write() {
    let tree = Tree::new(Arc::new(Unconfigured));
    tree.root().collection("boards");

    let refused = tree.check(&rule("/boards"), &json!(5));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::Collection))
    ));
}

#[test]
fn a_member_of_a_collection_crosses_nothing() {
    let root = root();
    let boards = root.collection("boards");
    boards
        .child("x")
        .report("model", "Bitaxe Gamma".to_string());
    let attributes = root.read();

    assert!(!tree::crosses(
        attributes.attributes(),
        &path("/boards/y/model")
    ));
}

#[test]
fn a_selector_names_attributes_of_one_kind_at_a_time() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let core = tree.root().child("regulators").child("core");
    core.report("voltage", Some(Volts(1.15)));
    core.setting("target_voltage", None::<Volts>);

    let names = |pointer: &str, kind| tree.names(&rule(pointer), kind);

    assert!(names(
        "/regulators/*/target_voltage_v",
        AttributeKind::Setting
    ));
    assert!(!names("/regulators/*/voltage_v", AttributeKind::Setting));
    assert!(names("/regulators/*/voltage_v", AttributeKind::Reported));
    assert!(!names("/regulators/*/current_a", AttributeKind::Reported));
}

/// Claims a board under a collection with a model, a voltage report,
/// a setting, and a thread hashrate report.
fn claim_board(boards: &Cursor, key: &str) -> Claim {
    let (board, mut claim) = boards.member(key);
    let model = board.report("model", "Bitaxe Gamma".to_string());
    claim.keep(&model);
    board.report("voltage", Some(Volts(1.15)));
    board.setting("target_voltage", None::<Volts>);
    board
        .child("threads")
        .child("0")
        .report("hashes_per_s", 1_000u64);
    claim
}

#[test]
fn a_member_released_with_no_entry_leaves_nothing() {
    let tree = tree_over(Layers::holding_nothing());
    let boards = tree.root().collection("boards");
    let claim = claim_board(&boards, "x");

    drop(claim);

    assert_eq!(boards.render_json(), Some(json!({})));
}

#[test]
fn a_member_an_entry_includes_stays_with_its_settings_and_status() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.2)));
    let boards = tree.root().collection("boards");
    let claim = claim_board(&boards, "x");

    drop(claim);

    assert_eq!(
        boards.render_json(),
        Some(json!({
            "x": {"model": "Bitaxe Gamma", "status": "absent", "target_voltage_v": 1.2}
        }))
    );
}

#[test]
fn a_rule_for_each_member_keeps_none() {
    let tree = tree_over(Layers::holding("/boards/*/target_voltage_v", json!(1.2)));
    let boards = tree.root().collection("boards");
    let claim = claim_board(&boards, "x");

    drop(claim);

    assert_eq!(boards.render_json(), Some(json!({})));
}

#[test]
fn a_kept_member_goes_when_its_last_entry_does() {
    let layers = Layers::holding("/boards/x/target_voltage_v", json!(1.2));
    let tree = tree_over(layers.clone());
    let boards = tree.root().collection("boards");
    drop(claim_board(&boards, "x"));

    layers.clear();
    tree.resolve_all();

    assert_eq!(boards.render_json(), Some(json!({})));
}

#[test]
fn a_kept_member_stays_while_an_entry_still_includes_it() {
    let layers = Layers::holding("/boards/x/target_voltage_v", json!(1.2));
    let tree = tree_over(layers.clone());
    let boards = tree.root().collection("boards");
    drop(claim_board(&boards, "x"));

    layers.hold("/boards/x/target_voltage_v", json!(1.3));
    tree.resolve_all();

    assert_eq!(
        boards.child("x").child("target_voltage_v").render_json(),
        Some(json!(1.3))
    );
}

#[test]
fn a_stale_claim_leaves_the_new_member_alone() {
    let tree = tree_over(Layers::holding_nothing());
    let boards = tree.root().collection("boards");
    let old = claim_board(&boards, "x");
    let new = claim_board(&boards, "x");

    drop(old);

    assert_eq!(
        boards.child("x").child("status").render_json(),
        Some(json!("present"))
    );
    assert_eq!(
        boards.child("x").child("voltage_v").render_json(),
        Some(json!(1.15))
    );
    drop(new);
    assert_eq!(boards.render_json(), Some(json!({})));
}

#[test]
fn a_new_claim_clears_what_a_kept_member_left() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.2)));
    let boards = tree.root().collection("boards");
    drop(claim_board(&boards, "x"));

    let (board, _claim) = boards.member("x");
    let target = board.setting("target_voltage", None::<Volts>);

    assert_eq!(target.get(), Some(Volts(1.2)));
    assert_eq!(
        boards.render_json(),
        Some(json!({"x": {"status": "present", "target_voltage_v": 1.2}}))
    );
}

#[test]
fn a_released_member_drops_its_attributes() {
    let tree = tree_over(Layers::holding_nothing());
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    let voltage = board.report("voltage", Some(Volts(1.15)));
    let watcher = voltage.subscribe();
    drop(voltage);

    drop(claim);

    assert!(
        watcher.has_changed().is_err(),
        "the tree kept an attribute of a member it removed"
    );
}

#[test]
fn a_member_is_not_a_value_a_client_can_write() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let (_board, _claim) = tree.root().collection("boards").member("x");

    let refused = tree.check(&rule("/boards/x"), &json!(5));

    assert!(matches!(
        refused,
        Err(WriteError::Refused(_, ValueError::Member))
    ));
}

/// Returns entries for the minimum and the maximum under a branch.
fn limits(branch: &str, minimum: f64, maximum: f64) -> [(String, Value); 2] {
    [
        (format!("{branch}/target_min_voltage_v"), json!(minimum)),
        (format!("{branch}/target_max_voltage_v"), json!(maximum)),
    ]
}

/// Borrows the selectors of a list of entries, for the layers.
fn borrowed(entries: &[(String, Value)]) -> Vec<(&str, Value)> {
    entries
        .iter()
        .map(|(selector, value)| (selector.as_str(), value.clone()))
        .collect()
}

#[test]
fn a_pair_already_out_of_order_returns_to_its_defaults_when_its_check_is_registered() {
    let tree = tree_over(Layers::supplying(&borrowed(&limits("", 1.3, 1.2))));
    let root = tree.root();
    let minimum = root.setting("target_min_voltage_v", None::<f64>);
    let maximum = root.setting("target_max_voltage_v", None::<f64>);
    let watcher = minimum.subscribe();
    assert_eq!(minimum.get(), Some(1.3), "no check sees it yet");

    root.check_pair(&minimum, &maximum, in_order);

    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(
        (minimum.origin(), maximum.origin()),
        (Origin::Builtin, Origin::Builtin)
    );
    assert!(watcher.has_changed().expect("the attribute is alive"));
}

#[test]
fn a_pair_in_order_keeps_its_values_when_its_check_is_registered() {
    let tree = tree_over(Layers::supplying(&borrowed(&limits("", 1.1, 1.2))));

    let (minimum, maximum) = attach_limits(&tree.root());

    assert_eq!((minimum.get(), maximum.get()), (Some(1.1), Some(1.2)));
    assert_eq!(
        (minimum.origin(), maximum.origin()),
        (Origin::Admin, Origin::Admin)
    );
}

#[test]
fn a_layer_change_to_a_pair_out_of_order_returns_both_members_to_their_defaults() {
    let layers = Layers::supplying(&borrowed(&limits("", 1.0, 1.2)));
    let tree = tree_over(layers.clone());
    let (minimum, maximum) = attach_limits(&tree.root());
    let watchers = (minimum.subscribe(), maximum.subscribe());

    layers.supply(&borrowed(&limits("", 1.3, 1.2)));
    tree.resolve_all();

    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(
        (minimum.origin(), maximum.origin()),
        (Origin::Builtin, Origin::Builtin)
    );
    assert!(watchers.0.has_changed().expect("the attribute is alive"));
    assert!(watchers.1.has_changed().expect("the attribute is alive"));
}

#[test]
fn a_layer_change_moves_a_pair_past_its_old_values_in_either_direction() {
    let layers = Layers::supplying(&borrowed(&limits("", 1.0, 1.1)));
    let tree = tree_over(layers.clone());
    let (minimum, maximum) = attach_limits(&tree.root());

    // The new minimum is above the old maximum.
    layers.supply(&borrowed(&limits("", 1.2, 1.3)));
    tree.resolve_all();
    let raised = (minimum.get(), maximum.get());

    // The new maximum is below the old minimum.
    layers.supply(&borrowed(&limits("", 1.0, 1.1)));
    tree.resolve_all();
    let lowered = (minimum.get(), maximum.get());

    assert_eq!(raised, (Some(1.2), Some(1.3)));
    assert_eq!(lowered, (Some(1.0), Some(1.1)));
}

#[test]
fn a_layer_change_to_one_member_is_checked_against_the_value_the_other_has() {
    let layers = Layers::supplying(&borrowed(&limits("", 1.0, 1.2)));
    let tree = tree_over(layers.clone());
    let (minimum, maximum) = attach_limits(&tree.root());
    let on_maximum = maximum.subscribe();

    layers.supply(&borrowed(&limits("", 1.3, 1.2)));
    tree.resolve_matching(&[rule("/target_min_voltage_v")]);

    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(maximum.origin(), Origin::Builtin);
    assert!(on_maximum.has_changed().expect("the attribute is alive"));
}

#[test]
fn a_pair_check_sees_the_default_of_a_member_that_rejects_its_value() {
    let layers = Layers::holding_nothing();
    let tree = tree_over(layers.clone());
    let root = tree.root();
    let minimum = root.setting_checked("target_min_voltage_v", None, within(1.0..=1.4));
    let maximum = root.setting("target_max_voltage_v", None::<f64>);
    root.check_pair(&minimum, &maximum, in_order);

    layers.supply(&borrowed(&limits("", 9.0, 1.2)));
    tree.resolve_all();

    assert_eq!((minimum.get(), maximum.get()), (None, Some(1.2)));
    assert_eq!(maximum.origin(), Origin::Admin);
}

#[test]
fn a_change_is_checked_on_the_values_it_would_give_a_pair_and_stores_nothing() {
    let tree = tree_over(Layers::supplying(&borrowed(&limits("", 1.0, 1.2))));
    let (minimum, maximum) = attach_limits(&tree.root());
    let both = [rule("/target_min_voltage_v"), rule("/target_max_voltage_v")];
    let after = |entries: [(String, Value); 2]| {
        move |at: &Path| {
            entries
                .iter()
                .find(|(selector, _)| rule(selector).matches(at))
                .map(|(_, value)| (value.clone(), Origin::Api))
        }
    };

    let one_alone = tree.check_pairs(&both[..1], after(limits("", 1.3, 1.5)));
    let both_together = tree.check_pairs(&both, after(limits("", 1.3, 1.5)));

    let refusals = one_alone.expect_err("the new minimum is above the old maximum");
    assert!(matches!(
        refusals.as_slice(),
        [WriteError::RefusedTogether(first, second, reason)]
            if *first == path("/target_min_voltage_v")
                && *second == path("/target_max_voltage_v")
                && reason.contains("above")
    ));
    assert!(both_together.is_ok());
    assert_eq!((minimum.get(), maximum.get()), (Some(1.0), Some(1.2)));
}

#[test]
fn a_released_member_drops_the_check_over_its_settings() {
    let tree = tree_over(Layers::holding_nothing());
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    let (minimum, maximum) = attach_limits(&board);
    let watcher = minimum.subscribe();
    drop((minimum, maximum));

    drop(claim);

    assert!(
        watcher.has_changed().is_err(),
        "the tree kept a check over the settings of a member it removed"
    );
}

#[test]
fn a_member_claimed_again_starts_without_the_check_of_the_claim_before() {
    let layers = Layers::holding_nothing();
    let tree = tree_over(layers.clone());
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    attach_limits(&board);
    drop(claim);

    let (board, _claim) = boards.member("x");
    let minimum = board.setting("target_min_voltage_v", None::<f64>);
    let maximum = board.setting("target_max_voltage_v", None::<f64>);
    layers.supply(&borrowed(&limits("/boards/x", 1.3, 1.2)));
    tree.resolve_all();

    assert_eq!((minimum.get(), maximum.get()), (Some(1.3), Some(1.2)));
}

#[test]
fn a_kept_member_keeps_the_check_over_its_settings() {
    let layers = Layers::supplying(&borrowed(&limits("/boards/x", 1.0, 1.2)));
    let tree = tree_over(layers.clone());
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    let (minimum, maximum) = attach_limits(&board);
    drop(claim);
    assert_eq!(
        boards.child("x").child("status").render_json(),
        Some(json!("absent"))
    );

    layers.supply(&borrowed(&limits("/boards/x", 1.3, 1.2)));
    tree.resolve_all();

    assert_eq!((minimum.get(), maximum.get()), (None, None));
}

/// The reason the tests raise a fault for.
const OVER_TEMPERATURE: &str = "over_temperature";

/// Claims a member that can fail, and returns its claim and its
/// fault.
fn claim_with_fault(boards: &Cursor, key: &str) -> (Claim, Fault<String>) {
    let (board, claim) = boards.member(key);
    let fault = board.fault("fault", claim.status());
    (claim, fault)
}

/// Raises a fault as a component does.
fn raise(root: &Cursor, fault: &Fault<String>) {
    root.write().raise(fault, OVER_TEMPERATURE.to_string());
}

#[test]
fn a_raise_marks_the_member_faulted_in_the_same_write() {
    let root = root();
    let boards = root.collection("boards");
    let (claim, fault) = claim_with_fault(&boards, "x");
    let before = boards.render_json();

    let mut group = root.write();
    group.raise(&fault, OVER_TEMPERATURE.to_string());
    let status_in_the_group = group.get(claim.status());
    drop(group);

    assert_eq!(
        before,
        Some(json!({"x": {"fault": null, "status": "present"}}))
    );
    assert_eq!(status_in_the_group, MemberStatus::Faulted);
    assert_eq!(fault.get(), Some(OVER_TEMPERATURE.to_string()));
    assert_eq!(
        boards.render_json(),
        Some(json!({"x": {"fault": OVER_TEMPERATURE, "status": "faulted"}}))
    );
}

#[test]
fn a_write_of_null_by_a_client_clears_a_fault() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().collection("boards");
    let (_claim, fault) = claim_with_fault(&boards, "x");
    raise(&tree.root(), &fault);

    let checked = tree.check(&rule("/boards/x/fault"), &Value::Null);
    tree.clear_faults(&[rule("/boards/x/fault")]);

    assert!(checked.is_ok(), "{checked:?}");
    assert_eq!(fault.get(), None);
    assert_eq!(
        boards.render_json(),
        Some(json!({"x": {"fault": null, "status": "present"}}))
    );
}

#[test]
fn a_fault_refuses_a_value_other_than_null() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().collection("boards");
    let (_claim, _fault) = claim_with_fault(&boards, "x");

    for value in [json!(OVER_TEMPERATURE), json!(0), json!(false)] {
        let refused = tree.check(&rule("/boards/x/fault"), &value);

        assert!(
            matches!(refused, Err(WriteError::Refused(_, ValueError::ClearOnly))),
            "{value} gave {refused:?}"
        );
    }
}

#[test]
fn a_check_that_refuses_a_clear_gives_its_reason() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let (board, claim) = tree.root().collection("boards").member("x");
    let fault: Fault<String> = board.fault_checked("fault", claim.status(), || {
        Err("the chip is still hot".to_string())
    });
    raise(&tree.root(), &fault);

    let refused = tree.check(&rule("/boards/x/fault"), &Value::Null);

    assert!(
        matches!(
            &refused,
            Err(WriteError::Refused(_, ValueError::Rejected(reason)))
                if reason == "the chip is still hot"
        ),
        "{refused:?}"
    );
}

#[test]
fn a_clear_of_a_fault_that_is_not_set_skips_its_check_and_changes_nothing() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let (board, claim) = tree.root().collection("boards").member("x");
    let fault: Fault<String> = board.fault_checked("fault", claim.status(), || {
        Err("the chip is still hot".to_string())
    });
    let on_fault = fault.subscribe();
    let on_status = claim.status().subscribe();

    let checked = tree.check(&rule("/boards/x/fault"), &Value::Null);
    tree.clear_faults(&[rule("/boards/x/fault")]);

    assert!(checked.is_ok(), "{checked:?}");
    assert!(!on_fault.has_changed().expect("the attribute is alive"));
    assert!(!on_status.has_changed().expect("the attribute is alive"));
    assert_eq!(
        (fault.get(), claim.status().get()),
        (None, MemberStatus::Present)
    );
}

#[test]
fn a_rule_that_reaches_a_fault_is_refused() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().collection("boards");
    let (_claim, _fault) = claim_with_fault(&boards, "x");

    let refused = tree.check(&rule("/boards/*/fault"), &Value::Null);

    assert!(
        matches!(
            &refused,
            Err(WriteError::Refused(at, ValueError::ClearOnly))
                if *at == path("/boards/x/fault")
        ),
        "{refused:?}"
    );
}

#[test]
fn a_raise_and_a_clear_by_a_client_each_wake_the_subscribers_of_the_fault_and_of_the_status() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().collection("boards");
    let (claim, fault) = claim_with_fault(&boards, "x");
    let mut on_fault = fault.subscribe();
    let mut on_status = claim.status().subscribe();

    raise(&tree.root(), &fault);
    let raised = (
        on_fault.has_changed().expect("the attribute is alive"),
        on_status.has_changed().expect("the attribute is alive"),
    );
    on_fault.mark_unchanged();
    on_status.mark_unchanged();
    tree.clear_faults(&[rule("/boards/x/fault")]);

    assert_eq!(raised, (true, true));
    assert!(on_fault.has_changed().expect("the attribute is alive"));
    assert!(on_status.has_changed().expect("the attribute is alive"));
    assert_eq!(*on_fault.borrow(), None);
}

#[test]
fn a_clear_by_a_client_waits_for_a_reader_and_changes_the_fault_with_the_status() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let root = tree.root();
    let (claim, fault) = claim_with_fault(&root.collection("boards"), "x");
    raise(&root, &fault);
    let reading = root.read();

    let clear = thread::spawn({
        let tree = tree.clone();
        move || tree.clear_faults(&[rule("/boards/x/fault")])
    });

    // Long enough for the clear to finish, if the reader did not
    // block it.
    thread::sleep(Duration::from_millis(50));
    let during = (fault.get(), reading.get(claim.status()));
    drop(reading);
    clear.join().expect("the clear finished");

    assert_eq!(
        during,
        (Some(OVER_TEMPERATURE.to_string()), MemberStatus::Faulted)
    );
    assert_eq!(
        (fault.get(), claim.status().get()),
        (None, MemberStatus::Present)
    );
}

#[test]
fn a_kept_member_loses_its_fault() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.2)));
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    board.setting("target_voltage", None::<Volts>);
    let fault: Fault<String> = board.fault("fault", claim.status());
    raise(&tree.root(), &fault);

    drop(claim);

    assert_eq!(
        boards.render_json(),
        Some(json!({"x": {"status": "absent", "target_voltage_v": 1.2}}))
    );
}

#[test]
fn render_matching_renders_subtrees_for_wildcard_branches_and_markers() {
    let tree = tree_over(Layers::holding(
        "/boards/emberone-00-a/threads/0/target_power_fraction",
        json!(0.75),
    ));
    let boards = tree.root().collection("boards");
    let (board, _claim) = boards.member("emberone-00-a");
    board.report("model", "EmberOne00".to_string());
    let thread = board.child("threads").child("0");
    thread.report("hashes_per_s", 1_000u64);
    thread.setting("target_power_fraction", Some(1.0f64));

    let (board_vals, board_origins) = tree.render_matching_with_origins(&rule("/boards/*"));
    assert_eq!(
        board_vals,
        json!({
            "/boards/emberone-00-a": {
                "model": "EmberOne00",
                "status": "present",
                "threads": {
                    "0": {
                        "hashes_per_s": 1000,
                        "target_power_fraction": 0.75,
                    }
                }
            }
        })
    );
    assert_eq!(
        board_origins,
        json!({
            "/boards/emberone-00-a/threads/0/target_power_fraction": "admin"
        })
    );

    let (thread_vals, thread_origins) =
        tree.render_matching_with_origins(&rule("/boards/emberone-00-*/threads/*"));
    assert_eq!(
        thread_vals,
        json!({
            "/boards/emberone-00-a/threads/0": {
                "hashes_per_s": 1000,
                "target_power_fraction": 0.75,
            }
        })
    );
    assert_eq!(
        thread_origins,
        json!({
            "/boards/emberone-00-a/threads/0/target_power_fraction": "admin"
        })
    );
}

#[test]
fn a_wildcard_descending_below_a_leaf_attribute_is_refused() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let (board, _claim) = tree.root().collection("boards").member("x");
    board.setting("target_voltage", None::<Volts>);

    let refused = tree.check(&rule("/boards/*/target_voltage_v/bogus"), &json!(1.2));

    assert!(
        matches!(&refused, Err(WriteError::NotABranch(at)) if *at == path("/boards/x/target_voltage_v")),
        "{refused:?}"
    );
}

#[test]
fn a_rejected_higher_layer_value_falls_through_to_a_valid_lower_layer() {
    struct Stacked;
    impl Resolver for Stacked {
        fn resolve(&self, _path: &Path) -> Option<(Value, Origin)> {
            Some((json!(9.0), Origin::Environment))
        }
        fn resolve_candidates(&self, _path: &Path) -> Vec<(Value, Origin)> {
            vec![
                (json!(9.0), Origin::Environment),
                (json!(1.2), Origin::Admin),
            ]
        }
        fn keeps_member(&self, _member: &Path) -> bool {
            false
        }
    }

    let tree = Tree::new(Arc::new(Stacked));
    let target = tree.root().setting_checked(
        "target_voltage",
        Some(Volts(1.15)),
        within(Volts(1.0)..=Volts(1.4)),
    );

    assert_eq!(target.get(), Some(Volts(1.2)));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn read_guard_reads_report_setting_and_fault_together() {
    let tree = tree_over(Layers::holding("/boards/x/target_voltage_v", json!(1.25)));
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("x");
    let voltage = board.report("voltage", Some(Volts(1.15)));
    let target = board.setting("target_voltage", None::<Volts>);
    let fault: Fault<String> = board.fault("fault", claim.status());
    raise(&tree.root(), &fault);

    let root = tree.root();
    let guard = root.read();
    assert_eq!(guard.get(&voltage), Some(Volts(1.15)));
    assert_eq!(guard.get(&target), Some(Volts(1.25)));
    assert_eq!(guard.get(&fault), Some(OVER_TEMPERATURE.to_string()));
}

#[tokio::test]
async fn following_a_fault_streams_initial_raise_and_clear() {
    let tree = Tree::new(Arc::new(Unconfigured));
    let boards = tree.root().collection("boards");
    let (_claim, fault) = claim_with_fault(&boards, "x");
    let mut stream = fault.follow();

    assert_eq!(stream.next().await, Some(None));

    raise(&tree.root(), &fault);
    assert_eq!(
        stream.next().await,
        Some(Some(OVER_TEMPERATURE.to_string()))
    );

    tree.clear_faults(&[rule("/boards/x/fault")]);
    assert_eq!(stream.next().await, Some(None));
}

#[test]
fn writing_a_report_twice_in_one_guard_notifies_once() {
    let root = root();
    let rpm = root.report("rpm", 0u32);
    let mut watcher = rpm.subscribe();

    {
        let mut guard = root.write();
        guard.set(&rpm, 1000);
        guard.set(&rpm, 2000);
    }

    assert!(watcher.has_changed().unwrap());
    assert_eq!(*watcher.borrow_and_update(), 2000);
    assert!(!watcher.has_changed().unwrap());
}
