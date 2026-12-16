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
mod location;
mod persistence;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Result, bail};
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use tokio::sync::Notify;

use crate::systree::{AttributeKind, Origin, Path, Resolver, Selector, Tree, WriteError};
use crate::tracing::prelude::*;

use layers::{Entry, Layers};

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
    dirty: AtomicBool,
    generation: AtomicU64,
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

/// The layers this component fills, lowest to highest.
///
/// Client writes enter `Origin::Saved` with their per-entry session
/// flag set, so selector specificity stays identical before and
/// after a restart while session writes still outrank
/// `Origin::Environment` during the current run.
const LAYERS: &[Origin] = &[Origin::Admin, Origin::Saved, Origin::Environment];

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
            dirty: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        };

        {
            let files = persistence::read_files(&configuration.location)?;
            let saved = persistence::read_saved(configuration.saved_file.as_deref())?;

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
    /// The writes of one request are validated, committed to the
    /// layers, resolved into the tree, and applied to any cleared
    /// faults inside one tree write transaction. One refusal rejects
    /// the entire request so a rejected value never reaches a layer.
    ///
    /// An exact selector must match an existing attribute. A selector
    /// with a wildcard is a standing rule that applies to all matching
    /// paths, including paths created later. It is checked against any
    /// attributes it currently matches, and may match none yet.
    ///
    /// A selector that crosses a saved entry is refused, because the
    /// saved YAML document cannot represent both.
    ///
    /// A check over a pair of settings runs on the values both would
    /// take with all the writes in. One request can therefore move
    /// two settings that limit each other to a new pair that neither
    /// could reach alone.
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

        tree.transact(|tx| {
            let refusals: Vec<_> = {
                let saved = self.layers.read();
                let saved_entries = saved.entries(Origin::Saved);
                writes
                    .iter()
                    .filter_map(|(selector, value)| {
                        if let Some(crossed) = saved_entries
                            .iter()
                            .map(Entry::selector)
                            .find(|saved| saved.crosses(selector))
                        {
                            return Some(WriteError::Crosses(crossed.clone()));
                        }
                        tx.check(selector, value).err()
                    })
                    .collect()
            };
            if !refusals.is_empty() {
                return Err(refusals);
            }

            let (clears, writes): (Vec<_>, Vec<_>) = writes
                .into_iter()
                .partition(|(selector, _)| tx.is_fault(selector));
            let faults: Vec<_> = clears.into_iter().map(|(fault, _)| fault).collect();

            // A request that only clears faults changes no layer, and
            // so leaves the saved file alone.
            if !writes.is_empty() {
                let selectors: Vec<_> = writes
                    .iter()
                    .map(|(selector, _)| selector.clone())
                    .collect();

                let mut after = self.layers.read().clone();
                record(&mut after, &writes);

                let plan = tx.plan_matching(&selectors, |path| after.candidates(path));
                tx.check_pairs(&plan)?;

                self.commit_saved(after);
                tx.commit_checked(plan);
            }

            tx.clear_faults(&faults);
            Ok(())
        })
    }

    /// Forgets client writes at or under `selector`.
    ///
    /// Returns `Err` if removing the entry would leave a remaining
    /// saved entry in conflict with a pair constraint.
    ///
    /// An entry is under the selector when its own selector begins with
    /// it, segment for segment. A wildcard rule for all boards
    /// therefore outlives deleting one board's entries, and is removed
    /// only by its own selector. The settings that lose an entry update
    /// together.
    pub fn forget(&self, tree: &Tree, selector: &Selector) -> Result<bool, Vec<WriteError>> {
        let _changing = self.changing.lock();

        tree.transact(|tx| {
            let mut after = self.layers.read().clone();
            let removed = after.layer(Origin::Saved).remove_under(selector);
            if removed.is_empty() {
                return Ok(false);
            }

            let plan = tx.plan_matching(&removed, |path| after.candidates(path));
            tx.check_pairs_if(&plan, |origin| {
                matches!(origin, Origin::Saved | Origin::Api)
            })?;

            self.commit_saved(after);
            tx.commit_settling(plan);
            Ok(true)
        })
    }

    /// Re-reads the configuration files and applies what changed.
    ///
    /// Only the file layers are re-read. The environment is captured
    /// once at startup, and saved config is always current, since a
    /// client's writes go straight into it.
    ///
    /// File I/O happens before acquiring the change lock. A file
    /// that cannot be read, does not parse, or contains values
    /// rejected by attached setting validators returns an error and
    /// leaves the admin layer and tree unchanged. Dynamic pair
    /// conflicts settle to defaults with a warning.
    pub fn reload(&self, tree: &Tree) -> Result<()> {
        let entries = persistence::read_files(&self.location)?;
        let _changing = self.changing.lock();

        let result: Result<(), Vec<WriteError>> = tree.transact(|tx| {
            let mut after = self.layers.read().clone();
            after.layer(Origin::Admin).replace(entries);

            tx.check_layer(|path| after.best_match_in(Origin::Admin, path))?;

            let plan = tx.plan_all(|path| after.candidates(path));
            info!(
                entries = after.entries(Origin::Admin).len(),
                "Reloading configuration files."
            );
            *self.layers.write() = after;
            tx.commit_settling(plan);
            Ok(())
        });

        drop(_changing);

        if let Err(refusals) = result {
            let reasons: Vec<_> = refusals.iter().map(ToString::to_string).collect();
            bail!(
                "reloaded configuration rejected by active settings:\n{}",
                reasons.join("\n")
            );
        }

        self.report_unused(tree);
        Ok(())
    }

    /// Logs each entry of a file or of saved config that no setting
    /// takes.
    ///
    /// An entry may match nothing because its board is not plugged in,
    /// letting a setting wait for a board. A mistyped name looks the
    /// same, so this logs a warning on idle entries and leaves the
    /// judgment to the operator. Call this once boards present at
    /// startup have attached; before that, each entry for a board would
    /// be logged.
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
                warn!(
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

    /// Reports whether saved configuration has changes not yet written
    /// to disk.
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Replaces the layers after a saved-layer mutation, marks saved
    /// configuration dirty, and wakes the saver task.
    fn commit_saved(&self, updated: Layers) {
        {
            let mut layers = self.layers.write();
            *layers = updated;
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.dirty.store(true, Ordering::Release);
        }
        self.save_requested.notify_one();
    }
}

impl Resolver for Configuration {
    fn resolve(&self, path: &Path) -> Option<(Value, Origin)> {
        self.layers.read().resolve(path)
    }

    fn resolve_candidates(&self, path: &Path) -> Vec<(Value, Origin)> {
        self.layers.read().candidates(path)
    }

    fn keeps_member(&self, member: &Path) -> bool {
        self.layers.read().includes(member)
    }
}

/// Records client writes in the saved layer as session entries.
fn record(layers: &mut Layers, writes: &[(Selector, Value)]) {
    let saved = layers.layer(Origin::Saved);
    for (selector, value) in writes {
        saved.set_session(selector.clone(), value.clone());
    }
}
