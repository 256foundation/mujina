use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::systree::{
    Cursor, Fault, Origin, Path, Resolver, Selector, Setting, Tree, WriteError, within,
};

use super::persistence::DEBOUNCE;
use super::{Configuration, Location};

/// A directory of its own for each test that writes files.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "mujina-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        Self(directory)
    }

    /// Writes the main configuration file.
    fn config(&self, text: &str) {
        std::fs::write(self.0.join("config.yaml"), text).expect("a written file");
    }

    /// Writes the file the daemon saves a client's writes into.
    fn saved(&self, text: &str) {
        std::fs::write(self.0.join("saved-config.yaml"), text).expect("a written file");
    }

    /// Writes a drop-in file beside the main one.
    fn drop_in(&self, name: &str, text: &str) {
        let directory = self.0.join("config.d");
        std::fs::create_dir_all(&directory).expect("a drop-in directory");
        std::fs::write(directory.join(name), text).expect("a written file");
    }

    fn location(&self) -> Location {
        Location::Directory(self.0.clone())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Loads the configuration from a scratch directory.
fn load(scratch: &Scratch) -> Arc<Configuration> {
    Configuration::load(scratch.location()).expect("files the daemon can use")
}

/// Returns a config document setting core voltage for all boards.
///
/// Compiled-in environment variables do not target this path, so
/// variables left behind by other tests cannot affect it.
fn a_rule_for_every_board(volts: f64) -> String {
    format!(
        "boards:\n  \"*\":\n    regulators:\n      \
         core:\n        target_voltage_v: {volts}\n"
    )
}

/// Attaches the test core voltage setting for the default board.
fn attach(sys: &Cursor) -> Setting<Option<f64>> {
    attach_board(sys, BOARD)
}

/// Attaches a core voltage setting for a named board.
fn attach_board(sys: &Cursor, board: &str) -> Setting<Option<f64>> {
    sys.child("boards")
        .child(board)
        .child("regulators")
        .child("core")
        .setting_checked("target_voltage_v", None, within(1.0..=1.3))
}

/// Stores one write, as a client's PUT does.
fn write(
    configuration: &Configuration,
    tree: &Tree,
    selector: Selector,
    value: Value,
) -> Result<(), WriteError> {
    configuration
        .store(tree, vec![(selector, value)])
        .map_err(|mut refusals| refusals.remove(0))
}

/// The path that setting lives at.
fn selector() -> Selector {
    "/boards/bitaxe-gamma-e2f5/regulators/core/target_voltage_v"
        .parse()
        .expect("a valid selector")
}

#[test]
fn a_file_reaches_a_setting_created_afterwards() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration);

    let target = attach(&tree.root());

    assert_eq!(target.get(), Some(1.1));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn a_drop_in_file_overrides_the_main_file() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    scratch.drop_in("10-site.yaml", &a_rule_for_every_board(1.2));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration);

    let target = attach(&tree.root());

    assert_eq!(target.get(), Some(1.2));
}

#[test]
fn a_file_that_does_not_parse_stops_the_load() {
    let scratch = Scratch::new();
    scratch.config("boards: [unclosed");

    let refused = Configuration::load(scratch.location());

    let reason = format!("{:#}", refused.err().expect("an error"));
    assert!(reason.contains("config.yaml"), "{reason}");
}

#[test]
fn a_file_that_is_not_there_stops_the_load() {
    let scratch = Scratch::new();

    let refused = Configuration::load(Location::File(scratch.0.join("absent.yaml")));

    assert!(refused.is_err());
}

#[test]
fn a_saved_file_that_does_not_parse_stops_the_load_and_stays_as_it_is() {
    let scratch = Scratch::new();
    let damaged = "target_power_fraction: 0.5\nboards: [unclosed\n";
    scratch.saved(damaged);

    let refused = Configuration::load(scratch.location());

    let reason = format!("{:#}", refused.err().expect("an error"));
    assert!(reason.contains("saved-config.yaml"), "{reason}");
    let kept = std::fs::read_to_string(scratch.0.join("saved-config.yaml"));
    assert_eq!(kept.expect("the file is there"), damaged);
}

#[test]
fn a_reload_of_a_file_that_does_not_parse_changes_nothing() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());

    scratch.config("boards: [unclosed");
    let refused = configuration.reload(&tree);

    assert!(refused.is_err());
    assert_eq!(target.get(), Some(1.1));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn a_reload_with_an_invalid_value_fails_and_keeps_the_previous_admin_layer() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());

    scratch.config(&a_rule_for_every_board(2.0));
    let refused = configuration.reload(&tree);

    assert!(refused.is_err());
    assert_eq!(target.get(), Some(1.1));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn an_invalid_saved_value_falls_through_to_a_valid_admin_value() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    scratch.saved(&a_rule_for_every_board(2.0));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration);

    let target = attach(&tree.root());

    assert_eq!(target.get(), Some(1.1));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn an_entry_no_setting_takes_is_found_once_the_boards_are_in() {
    let scratch = Scratch::new();
    scratch.config(
        "boards:\n  \"*\":\n    regulators:\n      core:\n        \
         target_voltage_v: 1.1\n        target_voltage: 1.2\n        voltage_v: 1.3\n",
    );
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let core = tree
        .root()
        .child("boards")
        .child("bitaxe-gamma-e2f5")
        .child("regulators")
        .child("core");
    core.report("voltage_v", Some(1.15));
    let unused_before = configuration.unused(&tree).len();
    attach(&tree.root());

    let unused: Vec<_> = configuration
        .unused(&tree)
        .into_iter()
        .map(|entry| (entry.selector.to_string(), entry.origin, entry.reported))
        .collect();

    assert_eq!(
        unused_before, 3,
        "nothing is a setting before a board attaches"
    );
    assert_eq!(
        unused,
        vec![
            (
                "/boards/*/regulators/core/target_voltage".to_string(),
                Origin::Admin,
                false
            ),
            (
                "/boards/*/regulators/core/voltage_v".to_string(),
                Origin::Admin,
                true
            ),
        ]
    );
}

#[test]
fn what_a_client_wrote_outlives_a_reload() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());
    write(&configuration, &tree, selector(), json!(1.2)).expect("the attribute takes the value");

    scratch.config(&a_rule_for_every_board(1.25));
    configuration
        .reload(&tree)
        .expect("files the daemon can use");

    assert_eq!(target.get(), Some(1.2));
    assert_eq!(target.origin(), Origin::Api);
}

#[test]
fn forgetting_what_a_client_wrote_uncovers_the_file() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());
    write(&configuration, &tree, selector(), json!(1.2)).expect("the attribute takes the value");

    assert!(
        configuration
            .forget(&tree, &selector())
            .expect("no conflict")
    );

    assert_eq!(target.get(), Some(1.1));
    assert_eq!(target.origin(), Origin::Admin);
}

#[test]
fn a_value_the_attribute_refuses_never_reaches_a_layer() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());

    let refused = write(&configuration, &tree, selector(), json!(2.0));

    assert!(refused.is_err());
    assert_eq!(target.get(), None);
    assert_eq!(configuration.resolve(&selector().as_path().unwrap()), None);
}

#[tokio::test(start_paused = true)]
async fn what_a_client_writes_comes_back_after_a_restart() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    attach(&tree.root());
    let saver = tokio::spawn(
        configuration
            .clone()
            .save_until(CancellationToken::new().child_token()),
    );

    write(&configuration, &tree, selector(), json!(1.2)).expect("the attribute takes the value");
    tokio::time::sleep(DEBOUNCE * 3).await;
    saver.abort();

    let restarted = load(&scratch);
    let tree = Tree::new(restarted);
    let target = attach(&tree.root());
    assert_eq!(target.get(), Some(1.2));
    assert_eq!(target.origin(), Origin::Saved);
}

#[tokio::test(start_paused = true)]
async fn exact_saved_entry_and_runtime_wildcard_stay_consistent_across_restart() {
    let scratch = Scratch::new();
    scratch.saved(&format!(
        "boards:\n  {BOARD}:\n    regulators:\n      core:\n        target_voltage_v: 1.25\n"
    ));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let exact_board = attach_board(&tree.root(), BOARD);
    let other_board = attach_board(&tree.root(), "bitaxe-gamma-0a1b");
    let shutdown = CancellationToken::new();
    let saver = tokio::spawn(configuration.clone().save_until(shutdown.clone()));

    let wildcard: Selector = "/boards/*/regulators/core/target_voltage_v"
        .parse()
        .expect("a valid selector");
    write(&configuration, &tree, wildcard, json!(1.1)).expect("wildcard write accepted");

    // Before restart, the persisted exact entry still beats the
    // runtime wildcard.
    assert_eq!(exact_board.get(), Some(1.25));
    assert_eq!(exact_board.origin(), Origin::Saved);
    assert_eq!(other_board.get(), Some(1.1));
    assert_eq!(other_board.origin(), Origin::Api);

    shutdown.cancel();
    saver.await.expect("saver exits cleanly");

    // After restart, both boards keep the same values.
    let restarted = load(&scratch);
    let tree = Tree::new(restarted);
    let exact_after = attach_board(&tree.root(), BOARD);
    let other_after = attach_board(&tree.root(), "bitaxe-gamma-0a1b");
    assert_eq!(exact_after.get(), Some(1.25));
    assert_eq!(exact_after.origin(), Origin::Saved);
    assert_eq!(other_after.get(), Some(1.1));
    assert_eq!(other_after.origin(), Origin::Saved);
}

#[tokio::test(start_paused = true)]
async fn shutdown_without_writes_does_not_create_saved_config() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let shutdown = CancellationToken::new();
    let saver = tokio::spawn(configuration.save_until(shutdown.clone()));

    shutdown.cancel();
    saver.await.expect("saver exits cleanly");

    assert!(!scratch.0.join("saved-config.yaml").exists());
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_debounce_wakes_immediately_and_writes_saved_config() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    attach(&tree.root());
    let shutdown = CancellationToken::new();
    let saver = tokio::spawn(configuration.clone().save_until(shutdown.clone()));

    // Let the saver task park on save_requested.
    tokio::task::yield_now().await;
    write(&configuration, &tree, selector(), json!(1.2)).expect("accepted write");
    tokio::task::yield_now().await;

    let before = tokio::time::Instant::now();
    shutdown.cancel();
    saver.await.expect("saver exits cleanly");

    assert!(
        before.elapsed() < DEBOUNCE,
        "shutdown waited out the debounce timer"
    );
    let restarted = load(&scratch);
    let target = attach(&Tree::new(restarted).root());
    assert_eq!(target.get(), Some(1.2));
}

#[tokio::test(start_paused = true)]
async fn saving_into_a_missing_directory_creates_parent_directories() {
    let scratch = Scratch::new();
    let nested = scratch.0.join("nested/config");
    let location = Location::Directory(nested.clone());
    let configuration = Configuration::load(location.clone()).expect("missing dir loads empty");
    let tree = Tree::new(configuration.clone());
    attach(&tree.root());
    let shutdown = CancellationToken::new();
    let saver = tokio::spawn(configuration.clone().save_until(shutdown.clone()));

    write(&configuration, &tree, selector(), json!(1.2)).expect("accepted write");
    shutdown.cancel();
    saver.await.expect("saver exits cleanly");

    assert!(nested.join("saved-config.yaml").exists());
    let restarted = Configuration::load(location).expect("reloads created file");
    let target = attach(&Tree::new(restarted).root());
    assert_eq!(target.get(), Some(1.2));
}

#[tokio::test(start_paused = true)]
async fn the_saver_outlives_a_directory_it_cannot_write_and_saves_once_it_can() {
    let scratch = Scratch::new();
    let directory = scratch.0.join("blocked");
    let location = Location::Directory(directory.clone());
    let configuration = Configuration::load(location.clone()).expect("an empty directory");
    // Place a regular file at the directory path after load so
    // create_dir_all fails when the saver tries to persist.
    std::fs::write(&directory, "not a directory").expect("blocker file");
    let tree = Tree::new(configuration.clone());
    attach(&tree.root());
    let shutdown = CancellationToken::new();
    let saver = tokio::spawn(configuration.clone().save_until(shutdown.clone()));

    write(&configuration, &tree, selector(), json!(1.2)).expect("the attribute takes the value");
    tokio::time::sleep(DEBOUNCE * 3).await;
    let saved_while_blocked = directory.join("saved-config.yaml").exists();
    assert!(
        configuration.is_dirty(),
        "dirty flag stays set after a failed save"
    );

    // Unblock the path and verify shutdown retries the dirty save
    // without needing another write.
    std::fs::remove_file(&directory).expect("remove blocker");
    let running = !saver.is_finished();
    shutdown.cancel();
    saver.await.expect("saver exits cleanly");

    assert!(!saved_while_blocked);
    assert!(running, "the saver stopped at the write it could not make");
    assert!(!configuration.is_dirty());
    let restarted = Configuration::load(location).expect("the saved file");
    let target = attach(&Tree::new(restarted).root());
    assert_eq!(target.get(), Some(1.2));
    assert_eq!(target.origin(), Origin::Saved);
}

#[test]
fn one_refused_write_refuses_the_writes_made_with_it() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());
    let rule = |pointer: &str| pointer.parse::<Selector>().expect("a valid selector");
    let duty = tree.root().child("fans").child("0").setting_checked(
        "target_duty_percent",
        None,
        within(0.0..=100.0),
    );

    let refused = configuration.store(
        &tree,
        vec![
            (rule("/fans/0/target_duty_percent"), json!(60)),
            (selector(), json!(2.0)),
            (rule("/fans/1/target_duty_percent"), json!(60)),
        ],
    );

    let refusals = refused.expect_err("two of the writes are refused");
    assert!(matches!(
        refusals.as_slice(),
        [WriteError::Refused(..), WriteError::NoSuchAttribute(_)]
    ));
    assert_eq!(duty.get(), None);
    assert_eq!(target.get(), None);
    assert_eq!(
        configuration.resolve(&rule("/fans/0/target_duty_percent").as_path().unwrap()),
        None
    );
}

#[test]
fn a_rule_an_attribute_refuses_never_reaches_a_layer() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let target = attach(&tree.root());
    let rule: Selector = "/boards/*/regulators/core/target_voltage_v"
        .parse()
        .expect("a valid selector");

    let refused = write(&configuration, &tree, rule, json!(2.0));

    assert!(matches!(refused, Err(WriteError::Refused(..))));
    assert_eq!(target.get(), None);
    assert_eq!(configuration.resolve(&selector().as_path().unwrap()), None);
}

#[test]
fn a_rule_that_names_nothing_yet_waits_for_what_it_names() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let rule: Selector = "/boards/*/regulators/core/target_voltage_v"
        .parse()
        .expect("a valid selector");

    write(&configuration, &tree, rule, json!(1.2)).expect("a rule waits for what it names");
    let target = attach(&tree.root());

    assert_eq!(target.get(), Some(1.2));
}

#[test]
fn a_write_that_crosses_a_saved_entry_is_refused() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let rule = |pointer: &str| pointer.parse::<Selector>().expect("a valid selector");
    write(&configuration, &tree, rule("/boards/*"), json!(5))
        .expect("a rule waits for what it names");
    let target = attach(&tree.root());

    let refused = write(
        &configuration,
        &tree,
        rule("/boards/*/regulators/core/target_voltage_v"),
        json!(1.2),
    );

    assert!(matches!(refused, Err(WriteError::Crosses(crossed)) if crossed == rule("/boards/*")));
    assert_eq!(target.get(), None);
}

#[test]
fn a_write_waits_for_the_write_before_it_to_finish() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (checking, has_checked) = std::sync::mpsc::channel();
    tree.root()
        .child("boards")
        .child("bitaxe-gamma-e2f5")
        .child("regulators")
        .child("core")
        .setting_checked("target_voltage_v", None::<f64>, move |_| {
            let _ = checking.send(());
            // Long enough for a second write to finish if it were not
            // blocked while this one is checked.
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        });
    let rule = |pointer: &str| pointer.parse::<Selector>().expect("a valid selector");

    let first = std::thread::spawn({
        let (configuration, tree) = (configuration.clone(), tree.clone());
        move || {
            let rule = rule("/boards/*/regulators/core/target_voltage_v");
            write(&configuration, &tree, rule, json!(1.2))
        }
    });
    has_checked.recv().expect("the first write is checked");
    let second = write(
        &configuration,
        &tree,
        rule("/boards/*/regulators/core/target_voltage_v/*"),
        json!(1),
    );
    let first = first.join().expect("the first write finishes");

    assert!(first.is_ok(), "{first:?}");
    assert!(
        matches!(second, Err(WriteError::Crosses(_))),
        "the second write is checked against the layers before the first changes them: {second:?}"
    );
}

/// Claims the default test board with its core voltage setting and
/// returns the claim.
fn claim_board(tree: &Arc<Tree>) -> crate::systree::Claim {
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member("bitaxe-gamma-e2f5");
    board.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None,
        within(1.0..=1.3),
    );
    claim
}

#[test]
fn a_board_a_client_tuned_goes_when_the_client_forgets_it() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let claim = claim_board(&tree);
    write(&configuration, &tree, selector(), json!(1.2)).expect("an accepted write");
    drop(claim);
    assert!(
        tree.render(&"/boards/bitaxe-gamma-e2f5".parse().unwrap())
            .is_some(),
        "the saved entry keeps the board"
    );

    configuration
        .forget(&tree, &"/boards/bitaxe-gamma-e2f5".parse().unwrap())
        .expect("no conflict");

    assert_eq!(tree.render(&Path::root()), Some(json!({"boards": {}})));
}

#[test]
fn a_board_a_file_tuned_goes_when_a_reload_drops_the_entry() {
    let scratch = Scratch::new();
    scratch.config(
        "boards:\n  bitaxe-gamma-e2f5:\n    regulators:\n      \
         core:\n        target_voltage_v: 1.2\n",
    );
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    drop(claim_board(&tree));
    assert!(
        tree.render(&"/boards/bitaxe-gamma-e2f5".parse().unwrap())
            .is_some(),
        "the file's entry keeps the board"
    );

    scratch.config(&a_rule_for_every_board(1.1));
    configuration.reload(&tree).expect("a file that parses");

    assert_eq!(tree.render(&Path::root()), Some(json!({"boards": {}})));
}

/// The board most of the tests of a pair attach.
const BOARD: &str = "bitaxe-gamma-e2f5";

/// Attaches a minimum and a maximum voltage to a board's core
/// regulator, with a check that refuses a minimum above the
/// maximum.
fn attach_limits(sys: &Cursor, board: &str) -> (Setting<Option<f64>>, Setting<Option<f64>>) {
    crate::testing::limits::attach_limits(
        &sys.child("boards")
            .child(board)
            .child("regulators")
            .child("core"),
    )
}

/// Returns the selector of a board's minimum or maximum.
fn limit(board: &str, which: &str) -> Selector {
    format!("/boards/{board}/regulators/core/target_{which}_voltage_v")
        .parse()
        .expect("a valid selector")
}

/// Returns one request that writes a board's minimum and
/// maximum.
fn limits(board: &str, minimum: f64, maximum: f64) -> Vec<(Selector, Value)> {
    vec![
        (limit(board, "min"), json!(minimum)),
        (limit(board, "max"), json!(maximum)),
    ]
}

/// A file setting the minimum and the maximum of each board.
fn a_file_of_limits(minimum: f64, maximum: f64) -> String {
    format!(
        "boards:\n  \"*\":\n    regulators:\n      core:\n        \
         target_min_voltage_v: {minimum}\n        \
         target_max_voltage_v: {maximum}\n"
    )
}

/// Returns what the layers supply for a board's minimum and
/// maximum.
fn supplied(configuration: &Configuration, board: &str) -> [Option<Value>; 2] {
    ["min", "max"].map(|which| {
        let path = limit(board, which).as_path().expect("an exact selector");
        configuration.resolve(&path).map(|(value, _)| value)
    })
}

#[test]
fn a_pair_out_of_order_never_reaches_a_layer() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);

    let refused = configuration.store(&tree, limits(BOARD, 1.25, 1.1));

    let refusals = refused.expect_err("the minimum is above the maximum");
    assert!(matches!(
        refusals.as_slice(),
        [WriteError::RefusedTogether(..)]
    ));
    let reason = refusals[0].to_string();
    assert!(reason.contains("above"), "{reason}");
    assert!(
        reason.contains(&limit(BOARD, "min").to_string()),
        "{reason}"
    );
    assert!(
        reason.contains(&limit(BOARD, "max").to_string()),
        "{reason}"
    );
    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(supplied(&configuration, BOARD), [None, None]);
}

#[test]
fn one_request_moves_a_pair_past_its_old_values_in_either_direction() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);
    configuration
        .store(&tree, limits(BOARD, 1.0, 1.1))
        .expect("a pair in order");

    // The new minimum is above the old maximum.
    let raised = configuration.store(&tree, limits(BOARD, 1.2, 1.3));
    let after_raising = (minimum.get(), maximum.get());

    // The new maximum is below the old minimum.
    let lowered = configuration.store(&tree, limits(BOARD, 1.0, 1.1));
    let after_lowering = (minimum.get(), maximum.get());

    assert!(raised.is_ok(), "{raised:?}");
    assert_eq!(after_raising, (Some(1.2), Some(1.3)));
    assert!(lowered.is_ok(), "{lowered:?}");
    assert_eq!(after_lowering, (Some(1.0), Some(1.1)));
}

#[test]
fn a_write_to_one_member_that_would_put_the_pair_out_of_order_is_refused() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);
    write(&configuration, &tree, limit(BOARD, "max"), json!(1.1)).expect("a maximum alone");

    let refused = write(&configuration, &tree, limit(BOARD, "min"), json!(1.2));

    assert!(matches!(refused, Err(WriteError::RefusedTogether(..))));
    assert_eq!((minimum.get(), maximum.get()), (None, Some(1.1)));
    assert_eq!(supplied(&configuration, BOARD), [None, Some(json!(1.1))]);
}

#[test]
fn a_write_to_one_member_waits_for_a_write_to_the_other_before_it_is_checked() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let core = tree
        .root()
        .child("boards")
        .child(BOARD)
        .child("regulators")
        .child("core");
    let minimum = core.setting("target_min_voltage_v", None::<f64>);
    let maximum = core.setting("target_max_voltage_v", None::<f64>);
    let armed = Arc::new(AtomicBool::new(false));
    let (checking, has_checked) = std::sync::mpsc::channel();
    core.check_pair(&minimum, &maximum, {
        let armed = armed.clone();
        move |minimum, maximum| {
            if armed.load(Ordering::SeqCst) {
                let _ = checking.send(());
                // Long enough for a second write to finish if it were
                // not blocked while this one is checked.
                std::thread::sleep(Duration::from_millis(100));
            }
            match (minimum, maximum) {
                (Some(minimum), Some(maximum)) if minimum > maximum => {
                    Err("the minimum is above the maximum".to_string())
                }
                _ => Ok(()),
            }
        }
    });
    armed.store(true, Ordering::SeqCst);

    let first = std::thread::spawn({
        let (configuration, tree) = (configuration.clone(), tree.clone());
        move || write(&configuration, &tree, limit(BOARD, "min"), json!(1.2))
    });
    has_checked.recv().expect("the first write is checked");
    let second = write(&configuration, &tree, limit(BOARD, "max"), json!(1.1));
    let first = first.join().expect("the first write finishes");

    assert!(first.is_ok(), "{first:?}");
    assert!(
        matches!(second, Err(WriteError::RefusedTogether(..))),
        "the second write is checked against the minimum before the first changes it: {second:?}"
    );
    assert_eq!((minimum.get(), maximum.get()), (Some(1.2), None));
}

#[test]
fn a_rule_that_would_put_the_pair_of_one_board_out_of_order_is_refused() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (capped, _) = attach_limits(&tree.root(), BOARD);
    let (free, _) = attach_limits(&tree.root(), "bitaxe-gamma-0a1b");
    write(&configuration, &tree, limit(BOARD, "max"), json!(1.1)).expect("a maximum alone");

    let refused = write(&configuration, &tree, limit("*", "min"), json!(1.2));

    assert!(matches!(
        refused,
        Err(WriteError::RefusedTogether(first, ..))
            if Selector::from(&first) == limit(BOARD, "min")
    ));
    assert_eq!((capped.get(), free.get()), (None, None));
    assert_eq!(
        supplied(&configuration, "bitaxe-gamma-0a1b"),
        [None, None],
        "the rule reached no layer"
    );
}

#[test]
fn a_pair_is_checked_on_the_entry_that_wins_over_a_rule() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (own, _) = attach_limits(&tree.root(), BOARD);
    let (ruled, _) = attach_limits(&tree.root(), "bitaxe-gamma-0a1b");
    configuration
        .store(&tree, limits(BOARD, 1.0, 1.1))
        .expect("a pair in order");

    // The rule's minimum is above the first board's maximum,
    // and that board's own minimum wins over the rule.
    let taken = write(&configuration, &tree, limit("*", "min"), json!(1.2));

    assert!(taken.is_ok(), "{taken:?}");
    assert_eq!((own.get(), ruled.get()), (Some(1.0), Some(1.2)));
}

#[test]
fn a_reload_to_a_pair_out_of_order_returns_both_members_to_their_defaults() {
    let scratch = Scratch::new();
    scratch.config(&a_file_of_limits(1.0, 1.2));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);
    assert_eq!((minimum.get(), maximum.get()), (Some(1.0), Some(1.2)));

    scratch.config(&a_file_of_limits(1.25, 1.1));
    configuration.reload(&tree).expect("a file that parses");

    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(
        (minimum.origin(), maximum.origin()),
        (Origin::Builtin, Origin::Builtin)
    );
}

#[test]
fn a_reload_moves_a_pair_past_its_old_values_in_either_direction() {
    let scratch = Scratch::new();
    scratch.config(&a_file_of_limits(1.0, 1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);

    // The new minimum is above the old maximum.
    scratch.config(&a_file_of_limits(1.2, 1.3));
    configuration.reload(&tree).expect("a file that parses");
    let raised = (minimum.get(), maximum.get());

    // The new maximum is below the old minimum.
    scratch.config(&a_file_of_limits(1.0, 1.1));
    configuration.reload(&tree).expect("a file that parses");
    let lowered = (minimum.get(), maximum.get());

    assert_eq!(raised, (Some(1.2), Some(1.3)));
    assert_eq!(lowered, (Some(1.0), Some(1.1)));
}

#[test]
fn forgetting_what_covers_a_pair_out_of_order_returns_both_members_to_their_defaults() {
    let scratch = Scratch::new();
    scratch.config(&a_file_of_limits(1.25, 1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);
    configuration
        .store(&tree, limits(BOARD, 1.0, 1.2))
        .expect("a pair in order");
    assert_eq!((minimum.get(), maximum.get()), (Some(1.0), Some(1.2)));
    let core: Selector = format!("/boards/{BOARD}/regulators/core")
        .parse()
        .expect("a valid selector");

    assert!(
        configuration
            .forget(&tree, &core)
            .expect("both saved halves removed")
    );

    assert_eq!((minimum.get(), maximum.get()), (None, None));
    assert_eq!(
        (minimum.origin(), maximum.origin()),
        (Origin::Builtin, Origin::Builtin)
    );
}

#[test]
fn forgetting_one_half_of_a_pair_that_uncovers_a_conflict_is_refused() {
    let scratch = Scratch::new();
    scratch.config(&a_file_of_limits(1.25, 1.3));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (minimum, maximum) = attach_limits(&tree.root(), BOARD);
    configuration
        .store(&tree, limits(BOARD, 1.0, 1.15))
        .expect("a pair in order");

    // Deleting only min uncovers 1.25 from admin while saved max stays
    // 1.15.
    let refused = configuration.forget(&tree, &limit(BOARD, "min"));

    assert!(matches!(
        refused.as_ref().map_err(Vec::as_slice),
        Err([WriteError::RefusedTogether(..)])
    ));
    assert_eq!((minimum.get(), maximum.get()), (Some(1.0), Some(1.15)));
    assert_eq!(
        supplied(&configuration, BOARD),
        [Some(json!(1.0)), Some(json!(1.15))]
    );
}

/// Claims the default test board with its core voltage setting and
/// raises a fault.
fn claim_faulted_board(tree: &Arc<Tree>) -> (crate::systree::Claim, Fault<String>) {
    let boards = tree.root().collection("boards");
    let (board, claim) = boards.member(BOARD);
    board.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None,
        within(1.0..=1.3),
    );
    let fault = board.fault("fault", claim.status());
    board.write().raise(&fault, "over_temperature".to_string());
    (claim, fault)
}

/// The path that board's fault lives at.
fn fault() -> Selector {
    format!("/boards/{BOARD}/fault")
        .parse()
        .expect("a valid selector")
}

#[tokio::test(start_paused = true)]
async fn a_clear_of_a_fault_reaches_no_layer_and_is_not_saved() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (_claim, raised) = claim_faulted_board(&tree);
    let saver = tokio::spawn(
        configuration
            .clone()
            .save_until(CancellationToken::new().child_token()),
    );

    configuration
        .store(
            &tree,
            vec![(selector(), json!(1.2)), (fault(), Value::Null)],
        )
        .expect("a setting and a clear the board takes");
    tokio::time::sleep(DEBOUNCE * 3).await;
    saver.abort();

    assert_eq!(raised.get(), None);
    assert_eq!(configuration.resolve(&fault().as_path().unwrap()), None);
    let saved = std::fs::read_to_string(scratch.0.join("saved-config.yaml"))
        .expect("the setting was saved");
    assert!(saved.contains("target_voltage_v"), "{saved}");
    assert!(!saved.contains("fault"), "{saved}");
}

#[tokio::test(start_paused = true)]
async fn a_clear_alone_asks_for_no_save() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (_claim, raised) = claim_faulted_board(&tree);

    write(&configuration, &tree, fault(), Value::Null).expect("a clear the board takes");

    let asked = tokio::time::timeout(DEBOUNCE, configuration.save_requested.notified()).await;
    assert_eq!(raised.get(), None);
    assert!(asked.is_err(), "the clear asked for a save");
}

#[test]
fn a_file_entry_for_a_fault_is_not_applied_and_is_found_as_a_mistake() {
    let scratch = Scratch::new();
    scratch.config(&format!(
        "boards:\n  {BOARD}:\n    fault: over_temperature\n"
    ));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (board, claim) = tree.root().collection("boards").member(BOARD);
    let attached: Fault<String> = board.fault("fault", claim.status());
    configuration.reload(&tree).expect("a file that parses");

    let unused: Vec<_> = configuration
        .unused(&tree)
        .into_iter()
        .map(|entry| (entry.selector, entry.origin, entry.reported))
        .collect();

    assert_eq!(attached.get(), None);
    assert_eq!(unused, vec![(fault(), Origin::Admin, true)]);
}

#[test]
fn a_fault_raised_during_a_mixed_write_is_not_silently_cleared() {
    let scratch = Scratch::new();
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());
    let (board, claim) = tree.root().collection("boards").member(BOARD);
    let (checking, has_checked) = std::sync::mpsc::channel();
    board.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None::<f64>,
        move |_| {
            let _ = checking.send(());
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        },
    );
    let fault_attr: Fault<String> =
        board.fault_checked("fault", claim.status(), || Err("still hot".to_string()));

    let raiser = std::thread::spawn({
        let board = board.clone();
        let fault_attr = fault_attr.clone();
        move || {
            has_checked.recv().expect("setting check started");
            board
                .write()
                .raise(&fault_attr, "over_temperature".to_string());
        }
    });

    // Test a mixed write combining a setting and a clear of an unset
    // fault. Because validation, resolution, and fault clearing share
    // one write transaction, the concurrent raise cannot slip in
    // between check and clear_faults and be silently wiped.
    configuration
        .store(
            &tree,
            vec![(selector(), json!(1.2)), (fault(), Value::Null)],
        )
        .expect("mixed write succeeds");
    raiser.join().expect("raiser finishes");

    assert_eq!(fault_attr.get(), Some("over_temperature".to_string()));
}

#[test]
fn a_search_for_unused_entries_releases_the_layers_before_it_waits_for_the_tree() {
    let scratch = Scratch::new();
    scratch.config(&a_rule_for_every_board(1.1));
    let configuration = load(&scratch);
    let tree = Tree::new(configuration.clone());

    // A resolve locks the tree and then reads the layers, so a search
    // that kept the layers locked while waiting for the tree would
    // deadlock behind a queued writer.
    let root = tree.root();
    let resolving = root.write();
    let search = std::thread::spawn({
        let configuration = configuration.clone();
        let tree = tree.clone();
        move || configuration.unused(&tree).len()
    });
    std::thread::sleep(Duration::from_millis(100));
    let writable = configuration
        .layers
        .try_write_for(Duration::from_millis(500))
        .is_some();
    drop(resolving);

    assert!(writable, "the search held the layers while it waited");
    assert_eq!(search.join().expect("the search finishes"), 1);
}
