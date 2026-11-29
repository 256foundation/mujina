//! Configuration layers that supply setting values.
//!
//! Configuration layers store what was set, and the systree stores
//! what is in effect. A setting attribute asks this component for its
//! value as it is created, and again whenever a layer changes, so no
//! component reads a layer and no layer keeps a handle.
//!
//! MIP-0001 UR3 fixes the layers and their order. This module
//! implements the admin files, the saved config, and the environment.
//! The package and runtime file layers and the command line wait for
//! the flags that select them.

mod document;
mod environment;
mod layers;
pub mod legacy;
mod location;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::Value;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::systree::{AttributeKind, Origin, Path, Resolver, Selector, Tree, WriteError};
use crate::tracing::prelude::*;

use layers::{Entry, Layers};
use parking_lot::{Mutex, RwLock};

pub use location::Location;

/// All configuration layers, and the file that keeps what a client
/// writes.
///
/// Requests change the layers one at a time. A store, a forget, and
/// a reload each check what they change against the layers and the
/// tree and then record it, and a second request that came between
/// the two would be checked against layers about to change.
pub struct Configuration {
    /// Entries of each layer.
    ///
    /// The tree reads these entries while locking its own contents, so
    /// nothing here locks the tree while this lock is active.
    layers: RwLock<Layers>,

    /// Mutex acquired for the duration of each layer change.
    ///
    /// Acquired before the tree lock and the layers lock; nothing
    /// acquires it while either of those locks is active.
    changing: Mutex<()>,
    location: Location,
    saved_file: Option<PathBuf>,
    save_requested: Notify,
}

/// An entry no setting takes.
#[derive(Debug)]
pub struct Unused {
    /// The paths the entry applies to.
    pub selector: Selector,

    /// The layer the entry is in.
    pub origin: Origin,

    /// Whether the entry targets a reported value or fault.
    ///
    /// Such an entry is a mistake; other unused entries may be waiting
    /// for a board to attach.
    pub reported: bool,
}

/// How long a burst of writes collects before the file is written.
const DEBOUNCE: Duration = Duration::from_millis(500);

/// The layers this component fills, lowest to highest.
///
/// A client's write goes into two of them. The saved layer keeps it
/// across restarts, and the API layer keeps it above all other
/// layers for as long as the daemon runs, so a reload cannot take
/// back what a client just asked for.
const LAYERS: &[Origin] = &[
    Origin::Admin,
    Origin::Saved,
    Origin::Environment,
    Origin::Api,
];

impl Configuration {
    /// Reads all layers and returns the configuration.
    ///
    /// Loading happens before any transport starts, so the first
    /// board to attach resolves against a full stack.
    ///
    /// A file that cannot be read or does not parse is an error, and
    /// the daemon does not start on it. Going on without the file
    /// would run the miner on defaults where an administrator or a
    /// client had set something else, and a saved file read as empty
    /// would be overwritten by the next write.
    pub fn load(location: Location) -> Result<Arc<Self>> {
        location.announce();

        let configuration = Self {
            layers: RwLock::new(Layers::new(LAYERS)),
            changing: Mutex::new(()),
            saved_file: location.saved(),
            location,
            save_requested: Notify::new(),
        };

        {
            let files = read_files(&configuration.location)?;
            let saved = read_saved(configuration.saved_file.as_deref())?;

            let mut layers = configuration.layers.write();
            layers.layer(Origin::Admin).replace(files);
            layers.layer(Origin::Saved).replace(saved);
            layers
                .layer(Origin::Environment)
                .replace(environment::read());
        }

        Ok(Arc::new(configuration))
    }

    /// Stores what a client wrote, and keeps it across restarts.
    ///
    /// The writes of one request are taken together or not at all.
    /// Each is checked first, and one refusal refuses them all, so a
    /// rejected value never reaches a layer. The settings they name
    /// then change as one group.
    ///
    /// An exact selector must match an existing attribute. A selector
    /// with a wildcard is a standing rule that applies to all matching
    /// paths, including paths created later. It is checked against any
    /// attributes it currently matches, and may match none yet.
    ///
    /// A selector that crosses a saved entry is refused, because the
    /// saved YAML document cannot represent both.
    ///
    /// A check over a pair of settings runs last, on the values
    /// both would take with all the writes in. One request
    /// can therefore move two settings that limit each other to a
    /// new pair that neither could reach alone.
    ///
    /// A write of null to a fault clears it. The clear is checked
    /// with the other writes of its request and refused with them,
    /// but it is not configuration. It goes to the tree and to no
    /// layer, so it is never saved.
    pub fn store(
        &self,
        tree: &Tree,
        writes: Vec<(Selector, Value)>,
    ) -> Result<(), Vec<WriteError>> {
        let _changing = self.changing.lock();

        let refusals: Vec<_> = writes
            .iter()
            .filter_map(|(selector, value)| self.check(tree, selector, value).err())
            .collect();
        if !refusals.is_empty() {
            return Err(refusals);
        }

        let (clears, writes): (Vec<_>, Vec<_>) = writes
            .into_iter()
            .partition(|(selector, _)| tree.is_fault(selector));
        let faults: Vec<_> = clears.into_iter().map(|(fault, _)| fault).collect();

        let selectors: Vec<_> = writes
            .iter()
            .map(|(selector, _)| selector.clone())
            .collect();

        // A copy answers for the layers as they would be, so the
        // tree is asked with the layers released.
        let mut after = self.layers.read().clone();
        record(&mut after, &writes);
        tree.check_pairs(&selectors, |path| after.resolve(path))?;

        // A request that only clears faults changes no layer, and
        // so leaves the saved file alone.
        if !writes.is_empty() {
            self.remember(&writes);
            tree.resolve_matching(&selectors);
        }
        tree.clear_faults(&faults);
        Ok(())
    }

    /// Forgets what a client wrote at or under a selector, so the
    /// layer beneath takes over.
    ///
    /// An entry is under the selector when its own selector begins with
    /// it, segment for segment. A wildcard rule for all boards
    /// therefore outlives deleting one board's entries, and is removed
    /// only by its own selector. The settings that lose an entry update
    /// together.
    ///
    /// Reports whether either of a client's layers held an entry.
    pub fn forget(&self, tree: &Tree, selector: &Selector) -> bool {
        let _changing = self.changing.lock();

        let removed = {
            let mut layers = self.layers.write();
            let mut removed = layers.layer(Origin::Saved).remove_under(selector);
            removed.extend(layers.layer(Origin::Api).remove_under(selector));
            removed
        };

        if removed.is_empty() {
            return false;
        }
        self.save_requested.notify_one();
        tree.resolve_matching(&removed);
        true
    }

    /// Re-reads the configuration files and applies what changed.
    ///
    /// Only the file layers are re-read. The environment is captured
    /// once at startup, and saved config is always current, since a
    /// client's writes go straight into it.
    ///
    /// A file that cannot be read or does not parse is an error, and
    /// the layer stays as it was. Dropping the file's entries would
    /// return its settings to their defaults on running hardware.
    pub fn reload(&self, tree: &Tree) -> Result<()> {
        let _changing = self.changing.lock();

        let entries = read_files(&self.location)?;
        info!(entries = entries.len(), "Reloading configuration files.");
        self.layers.write().layer(Origin::Admin).replace(entries);
        tree.resolve_all();
        self.report_unused(tree);
        Ok(())
    }

    /// Logs each entry of a file or of saved config that no setting
    /// takes.
    ///
    /// An entry may match nothing because its board is not plugged
    /// in, which is what lets a setting wait for a board. A mistyped
    /// name looks the same, so say which entries are idle and leave
    /// the judgment to whoever reads the log. Call it once the
    /// boards present at startup have attached. Before that, each
    /// entry for a board would be reported.
    pub fn report_unused(&self, tree: &Tree) {
        for entry in self.unused(tree) {
            let Unused {
                selector, origin, ..
            } = &entry;
            if entry.reported {
                warn!(
                    entry = %selector,
                    layer = %origin,
                    "Configuration entry is for a value the daemon reports, which cannot be set."
                );
            } else {
                info!(
                    entry = %selector,
                    layer = %origin,
                    "No setting matches this configuration entry."
                );
            }
        }
    }

    /// Returns each entry of a file or of saved config that no
    /// setting takes.
    ///
    /// Environment variables are omitted because they routinely apply
    /// to boards that are not currently attached.
    fn unused(&self, tree: &Tree) -> Vec<Unused> {
        let entries: Vec<(Origin, Selector)> = {
            let layers = self.layers.read();
            [Origin::Admin, Origin::Saved]
                .into_iter()
                .flat_map(|origin| {
                    layers
                        .entries(origin)
                        .iter()
                        .map(move |entry| (origin, entry.selector().clone()))
                })
                .collect()
        };

        entries
            .into_iter()
            .filter(|(_, selector)| !tree.names(selector, AttributeKind::Setting))
            .map(|(origin, selector)| Unused {
                reported: [AttributeKind::Reported, AttributeKind::Fault]
                    .into_iter()
                    .any(|kind| tree.names(&selector, kind)),
                selector,
                origin,
            })
            .collect()
    }

    /// Writes saved config to its file until shutdown.
    ///
    /// A burst of writes waits out one debounce and costs one file
    /// write. Shutdown writes whatever is still pending.
    pub async fn save_until(self: Arc<Self>, shutdown: CancellationToken) {
        if self.saved_file.is_none() {
            debug!("Saved configuration is transient; nothing will be written.");
            return;
        }

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = self.save_requested.notified() => {}
            }

            tokio::time::sleep(DEBOUNCE).await;
            self.save().await;
        }

        // A write that arrived inside the last debounce still has to
        // reach the file.
        self.save().await;
    }

    /// Checks one write, storing nothing.
    fn check(&self, tree: &Tree, selector: &Selector, value: &Value) -> Result<(), WriteError> {
        let crossed = self
            .layers
            .read()
            .entries(Origin::Saved)
            .iter()
            .map(Entry::selector)
            .find(|saved| saved.crosses(selector))
            .cloned();

        match crossed {
            Some(crossed) => Err(WriteError::Crosses(crossed)),
            None => tree.check(selector, value),
        }
    }

    /// Records what a client wrote, and asks for it to be saved.
    fn remember(&self, writes: &[(Selector, Value)]) {
        record(&mut self.layers.write(), writes);
        self.save_requested.notify_one();
    }

    /// Writes saved config to its file.
    async fn save(&self) {
        let Some(file) = &self.saved_file else {
            return;
        };

        let text = {
            let layers = self.layers.read();
            match document::write(layers.entries(Origin::Saved)) {
                Ok(text) => text,
                Err(e) => {
                    error!(error = %e, "cannot write the saved configuration");
                    return;
                }
            }
        };

        // Write beside the file and rename, so a crash mid-write
        // leaves the old file whole.
        let staged = file.with_extension("yaml.new");
        if let Err(e) = write_synced(&staged, &text).await {
            error!(file = %staged.display(), error = %e, "cannot write the saved configuration");
            return;
        }
        match tokio::fs::rename(&staged, file).await {
            Ok(()) => debug!(file = %file.display(), "Saved configuration written."),
            Err(e) => {
                error!(file = %file.display(), error = %e, "cannot replace the saved configuration")
            }
        }
    }
}

impl Resolver for Configuration {
    fn resolve(&self, path: &Path) -> Option<(Value, Origin)> {
        self.layers.read().resolve(path)
    }

    fn keeps_member(&self, member: &Path) -> bool {
        self.layers.read().includes(member)
    }
}

/// Records entries in both of a client's layers.
///
/// The saved layer keeps a value across restarts. The API layer
/// keeps it in effect for this run whatever a file reload or an
/// environment variable says.
fn record(layers: &mut Layers, writes: &[(Selector, Value)]) {
    for (selector, value) in writes {
        layers
            .layer(Origin::Api)
            .set(selector.clone(), value.clone());
        layers
            .layer(Origin::Saved)
            .set(selector.clone(), value.clone());
    }
}

/// Writes a file and waits for its data to reach the disk.
///
/// A rename can reach the disk before the data of the file it
/// names, and a power loss between the two would leave an empty
/// file where the old one was.
async fn write_synced(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut staged = tokio::fs::File::create(file).await?;
    staged.write_all(text.as_bytes()).await?;
    staged.sync_all().await
}

/// Reads each configuration file the location names.
fn read_files(location: &Location) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();

    for file in location.files() {
        let read = read_file(&file)
            .with_context(|| format!("cannot use the configuration file {}", file.display()))?;
        info!(file = %file.display(), entries = read.len(), "Read a configuration file.");
        entries.extend(read);
    }

    Ok(entries)
}

/// Reads saved config, treating a missing file as an empty layer.
fn read_saved(file: Option<&std::path::Path>) -> Result<Vec<Entry>> {
    let Some(file) = file else {
        return Ok(Vec::new());
    };
    if !file.exists() {
        return Ok(Vec::new());
    }

    let entries = read_file(file).with_context(|| {
        format!(
            "cannot use the saved configuration {}; correct the file or move it aside",
            file.display()
        )
    })?;
    info!(file = %file.display(), entries = entries.len(), "Read the saved configuration.");
    Ok(entries)
}

/// Reads one file into the entries it holds.
fn read_file(file: &std::path::Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(file).context("failed to read the file")?;
    document::read(&text)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use crate::systree::{Cursor, Fault, Origin, Setting, Tree, within};

    use super::*;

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

    /// Loads the configuration a scratch directory holds.
    fn load(scratch: &Scratch) -> Arc<Configuration> {
        Configuration::load(scratch.location()).expect("files the daemon can use")
    }

    /// A file setting the core voltage of all boards.
    ///
    /// No compiled-in environment variable names this path, so an
    /// environment a test elsewhere leaves behind cannot reach it.
    fn a_rule_for_every_board(volts: f64) -> String {
        format!(
            "boards:\n  \"*\":\n    regulators:\n      \
             core:\n        target_voltage_v: {volts}\n"
        )
    }

    /// Attaches the setting the test files name.
    fn attach(sys: &Cursor) -> Setting<Option<f64>> {
        sys.child("boards")
            .child("bitaxe-gamma-e2f5")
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
        write(&configuration, &tree, selector(), json!(1.2))
            .expect("the attribute takes the value");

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
        write(&configuration, &tree, selector(), json!(1.2))
            .expect("the attribute takes the value");

        assert!(configuration.forget(&tree, &selector()));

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

        write(&configuration, &tree, selector(), json!(1.2))
            .expect("the attribute takes the value");
        tokio::time::sleep(DEBOUNCE * 3).await;
        saver.abort();

        let restarted = load(&scratch);
        let tree = Tree::new(restarted);
        let target = attach(&tree.root());
        assert_eq!(target.get(), Some(1.2));
        assert_eq!(target.origin(), Origin::Saved);
    }

    #[tokio::test(start_paused = true)]
    async fn the_saver_outlives_a_directory_it_cannot_write_and_saves_once_it_can() {
        let scratch = Scratch::new();
        let directory = scratch.0.join("removed");
        let location = Location::Directory(directory.clone());
        let configuration = Configuration::load(location.clone()).expect("an empty directory");
        let tree = Tree::new(configuration.clone());
        attach(&tree.root());
        let saver = tokio::spawn(
            configuration
                .clone()
                .save_until(CancellationToken::new().child_token()),
        );

        write(&configuration, &tree, selector(), json!(1.2))
            .expect("the attribute takes the value");
        tokio::time::sleep(DEBOUNCE * 3).await;
        let saved_into_nothing = directory.join("saved-config.yaml").exists();
        std::fs::create_dir_all(&directory).expect("a directory");
        write(&configuration, &tree, selector(), json!(1.25))
            .expect("the attribute takes the value");
        tokio::time::sleep(DEBOUNCE * 3).await;
        let running = !saver.is_finished();
        saver.abort();

        assert!(!saved_into_nothing);
        assert!(running, "the saver stopped at the write it could not make");
        let restarted = Configuration::load(location).expect("the saved file");
        let target = attach(&Tree::new(restarted).root());
        assert_eq!(target.get(), Some(1.25));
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

        assert!(
            matches!(refused, Err(WriteError::Crosses(crossed)) if crossed == rule("/boards/*"))
        );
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
                // Long enough for a second write to finish, were it
                // not held back while this one is checked.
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

    /// Claims the board the test files name, with the setting they
    /// name, and returns the claim.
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

        configuration.forget(&tree, &"/boards/bitaxe-gamma-e2f5".parse().unwrap());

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
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (checking, has_checked) = std::sync::mpsc::channel();
        core.check_pair(&minimum, &maximum, {
            let armed = armed.clone();
            move |minimum, maximum| {
                if armed.load(Ordering::SeqCst) {
                    let _ = checking.send(());
                    // Long enough for a second write to finish, were
                    // it not held back while this one is checked.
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

        assert!(configuration.forget(&tree, &core));

        assert_eq!((minimum.get(), maximum.get()), (None, None));
        assert_eq!(
            (minimum.origin(), maximum.origin()),
            (Origin::Builtin, Origin::Builtin)
        );
    }

    /// Claims the board the test files name, with the setting they
    /// name, and raises its fault.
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
    fn a_search_for_unused_entries_releases_the_layers_before_it_waits_for_the_tree() {
        let scratch = Scratch::new();
        scratch.config(&a_rule_for_every_board(1.1));
        let configuration = load(&scratch);
        let tree = Tree::new(configuration.clone());

        // A resolve holds the tree and then reads the layers, so a
        // search that held the layers while it waited for the tree
        // would deadlock with it behind a queued writer.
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
}
