//! The map of all attributes, and the lock that groups writes.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use serde_json::Value;
use thiserror::Error;

use crate::tracing::prelude::*;

use super::attribute::{Attribute, AttributeKind, ValueError};
use super::cursor::Cursor;
use super::guard::ReadGuard;
use super::member::{Claim, MemberStatus};
use super::path::Path;
use super::render::{render_json, render_origins};
use super::resolver::Resolver;
use super::selector::Selector;

/// The tree of all named values in the miner.
pub struct Tree {
    contents: RwLock<Contents>,
    resolver: Arc<dyn Resolver>,
}

/// Internal tree state guarded by the read-write lock.
pub(super) struct Contents {
    pub(super) attributes: AttributeMap,

    /// The members that stay only because an entry includes their
    /// key.
    kept: BTreeSet<Path>,
}

/// Error returned when a value cannot be written to a path.
#[derive(Debug, Error)]
pub enum WriteError {
    #[error("no attribute at {0}")]
    NoSuchAttribute(Path),

    #[error("{0} is a branch of the tree, not a value")]
    Branch(Path),

    #[error("{0} refuses the value: {1}")]
    Refused(Path, #[source] ValueError),

    #[error(
        "the path crosses the saved entry {0}: a name is a value in one and a branch in the other"
    )]
    Crosses(Selector),
}

/// All attributes, in path order, so a subtree occupies a
/// contiguous range.
pub(super) type AttributeMap = BTreeMap<Path, Arc<dyn Attribute>>;

impl Tree {
    /// Creates an empty tree whose settings resolve through a resolver.
    ///
    /// Pass [`Unconfigured`](super::Unconfigured) when no layers are
    /// present, so each setting keeps its compiled default.
    pub fn new(resolver: Arc<dyn Resolver>) -> Arc<Self> {
        Arc::new(Self {
            contents: RwLock::new(Contents {
                attributes: AttributeMap::new(),
                kept: BTreeSet::new(),
            }),
            resolver,
        })
    }

    /// Returns a cursor on the root.
    pub fn root(self: &Arc<Self>) -> Cursor {
        Cursor::new(Arc::clone(self), Path::root())
    }

    /// Returns the subtree at a path as one JSON document.
    ///
    /// Returns `None` when no attribute lies at or under the path.
    pub fn render(&self, path: &Path) -> Option<Value> {
        let attributes = ReadGuard::open(self);
        render_json(attributes.attributes(), path)
    }

    /// Returns the subtree at a path, with the layer each of its
    /// settings came from.
    ///
    /// Reported values have no origin, so the second document contains
    /// only the settings, keyed by their full paths. The two documents
    /// come from one instant, where a render and a separate call for
    /// the origins could have a write between them.
    pub fn render_with_origins(&self, path: &Path) -> Option<(Value, Value)> {
        let attributes = ReadGuard::open(self);
        let values = render_json(attributes.attributes(), path)?;
        Some((values, render_origins(attributes.attributes(), path)))
    }

    /// Checks a value against each attribute matched by `selector`
    /// without storing it.
    ///
    /// A selector naming one path has to name an attribute. A rule
    /// can name attributes that do not exist yet, so passing
    /// promises nothing about them. It does keep out a value that an
    /// attribute here now refuses, and a rule for a value the daemon
    /// reports. Either kind of selector is refused where it matches a
    /// branch that attributes lie under.
    pub fn check(&self, selector: &Selector, value: &Value) -> Result<(), WriteError> {
        let contents = self.hold_for_reading();
        let attributes = &contents.attributes;

        let exact = selector.as_path();
        if let Some(path) = &exact
            && let Some(attribute) = attributes.get(path)
        {
            return attribute
                .check_json(value)
                .map_err(|e| WriteError::Refused(path.clone(), e));
        }

        if let Some(branch) = attributes.keys().find_map(|path| selector.branch_of(path)) {
            return Err(WriteError::Branch(branch));
        }
        if let Some(path) = exact {
            return Err(WriteError::NoSuchAttribute(path));
        }

        attributes
            .iter()
            .filter(|(path, _)| selector.matches(path))
            .try_for_each(|(path, attribute)| {
                attribute
                    .check_json(value)
                    .map_err(|e| WriteError::Refused(path.clone(), e))
            })
    }

    /// Reports whether a selector matches an attribute of `kind`.
    pub fn names(&self, selector: &Selector, kind: AttributeKind) -> bool {
        self.hold_for_reading()
            .attributes
            .iter()
            .any(|(path, attribute)| attribute.kind() == kind && selector.matches(path))
    }

    /// Returns the value of each attribute matched by `selector`,
    /// keyed by full path.
    ///
    /// Matched attributes do not share a single subtree, so the
    /// document is flat. It is empty when the selector matches
    /// nothing.
    pub fn render_matching(&self, selector: &Selector) -> Value {
        self.render_matching_with_origins(selector).0
    }

    /// Returns the value of each attribute a selector matches, and
    /// the layer each setting among them came from, both keyed by
    /// full path.
    ///
    /// The two documents come from one instant, as those of
    /// [`render_with_origins`](Self::render_with_origins) do.
    pub fn render_matching_with_origins(&self, selector: &Selector) -> (Value, Value) {
        let contents = self.hold_for_reading();
        let mut values = serde_json::Map::new();
        let mut origins = serde_json::Map::new();

        let matching = contents.attributes.iter();
        for (path, attribute) in matching.filter(|(path, _)| selector.matches(path)) {
            values.insert(path.to_string(), attribute.to_json());
            if let Some(origin) = attribute.origin() {
                origins.insert(path.to_string(), origin.as_str().into());
            }
        }

        (values.into(), origins.into())
    }

    /// Rewrites from the layers each setting matched by `selectors`.
    ///
    /// Call this when a layer changes. The settings update together,
    /// so a subscriber following two settings sees both new values on
    /// waking. A setting that no layer supplies returns to its
    /// compiled default, so deleting a saved entry exposes the layer
    /// beneath it. A setting that rejects what the layers supply also
    /// falls back to its default, as when it is created.
    pub fn resolve_matching(&self, selectors: &[Selector]) {
        self.resolve(|path| selectors.iter().any(|selector| selector.matches(path)));
    }

    /// Rewrites all settings in the tree from the layers.
    ///
    /// A reload replaces a whole layer and keeps no record of the
    /// paths it touched, so all settings resolve again.
    pub fn resolve_all(&self) {
        self.resolve(|_| true);
    }

    /// Rewrites the settings whose paths satisfy `names`.
    fn resolve(&self, names: impl Fn(&Path) -> bool) {
        let settings: Vec<_> = {
            let contents = self.hold_for_reading();
            contents
                .attributes
                .iter()
                .filter(|(path, attribute)| {
                    attribute.kind() == AttributeKind::Setting && names(path)
                })
                .map(|(path, attribute)| (path.clone(), attribute.clone()))
                .collect()
        };

        let mut changed = Vec::new();
        let mut contents = self.hold_for_writing();
        for (path, attribute) in settings {
            let stored = match self.resolver.resolve(&path) {
                Some((value, origin)) => attribute.store_json(&value, origin),
                None => Ok(attribute.reset()),
            };
            let stored = stored.unwrap_or_else(|e| {
                warn!(%path, error = %e, "rejecting a configured value");
                attribute.reset()
            });
            if stored {
                changed.push(attribute);
            }
        }

        let removed = self.prune(&mut contents);

        // Release the tree before waking subscribers, so one that
        // reads on wake does not block on this write.
        drop(contents);
        for attribute in changed {
            attribute.notify();
        }
        drop(removed);
    }

    /// Removes each kept member that no entry includes any longer.
    ///
    /// Returns what it removed, for the caller to drop once it
    /// releases the map.
    fn prune(&self, contents: &mut Contents) -> Vec<Arc<dyn Attribute>> {
        let gone: Vec<Path> = contents
            .kept
            .iter()
            .filter(|member| !self.resolver.keeps_member(member))
            .cloned()
            .collect();

        gone.iter()
            .flat_map(|member| {
                contents.kept.remove(member);
                drain(&mut contents.attributes, member, |_| false)
            })
            .collect()
    }

    /// Claims a member's place, clearing what an earlier claim left.
    ///
    /// Inserts the claim's marker and the member's status. The
    /// attributes removed drop after the map is released, so none of
    /// their destructors run under the lock.
    pub(super) fn claim(
        &self,
        member: &Path,
        marker: Arc<dyn Attribute>,
        status_path: Path,
        status: Arc<dyn Attribute>,
    ) {
        let removed = {
            let mut contents = self.contents.write();
            contents.kept.remove(member);
            let attributes = &mut contents.attributes;
            let removed = drain(attributes, member, |_| false);
            insert(attributes, member.clone(), marker);
            insert(attributes, status_path, status);
            removed
        };
        drop(removed);
    }

    /// Ends a claim on a member's place.
    ///
    /// A claim that a later one replaced owns nothing, and changes
    /// nothing. Otherwise the member's attributes leave the tree,
    /// unless an entry includes the member's key. Then the member
    /// keeps its kept reports, its settings, and its markers, and its
    /// status reads absent.
    pub(super) fn release(&self, claim: &Claim) {
        let member = claim.member().path();
        let mut absent = None;

        let removed = {
            let mut contents = self.contents.write();
            let owned = contents
                .attributes
                .get(member)
                .is_some_and(|marker| same(marker, claim.marker()));
            if !owned {
                return;
            }

            if self.resolver.keeps_member(member) {
                contents.kept.insert(member.clone());
                absent = claim.status().store(MemberStatus::Absent);
                drain(&mut contents.attributes, member, |attribute| {
                    attribute.kind() != AttributeKind::Reported
                        || claim.kept().iter().any(|kept| same(kept, attribute))
                })
            } else {
                drain(&mut contents.attributes, member, |_| false)
            }
        };

        if let Some(status) = absent {
            status.notify();
        }
        drop(removed);
    }

    /// Inserts an attribute at a path, replacing any existing
    /// attribute.
    pub(super) fn attach(&self, path: Path, attribute: Arc<dyn Attribute>) {
        insert(&mut self.contents.write().attributes, path, attribute);
    }

    /// Inserts a setting at a path, filled from the layers.
    ///
    /// The setting resolves under the write lock. A layer change
    /// then either comes before the resolve or finds the setting in
    /// the tree, so the setting cannot keep a value the layers no
    /// longer supply.
    pub(super) fn attach_setting(&self, path: Path, setting: Arc<dyn Attribute>) {
        let mut contents = self.contents.write();
        if let Some((value, origin)) = self.resolver.resolve(&path)
            && let Err(e) = setting.store_json(&value, origin)
        {
            warn!(%path, error = %e, "rejecting a configured value");
        }
        insert(&mut contents.attributes, path, setting);
    }

    /// Acquires the read lock on the tree.
    pub(super) fn hold_for_reading(&self) -> RwLockReadGuard<'_, Contents> {
        self.contents.read()
    }

    /// Acquires the write lock on the entire tree.
    pub(super) fn hold_for_writing(&self) -> RwLockWriteGuard<'_, Contents> {
        self.contents.write()
    }
}

/// Inserts an attribute into a locked attribute map.
fn insert(attributes: &mut AttributeMap, path: Path, attribute: Arc<dyn Attribute>) {
    if !attribute.kind().is_branch() && crosses(attributes, &path) {
        warn!(%path, "attaching an attribute whose path crosses another's");
    }
    if attributes.insert(path.clone(), attribute).is_some() {
        warn!(%path, "attaching an attribute where one already exists");
    }
}

/// Reports whether a path runs through another attribute, or
/// another attribute's path runs through it.
///
/// A name in a document is a value or a branch and never both, so
/// a render leaves out the deeper of two such attributes. The
/// marker of a collection or of a member is a branch, so a path
/// under one crosses nothing.
pub(super) fn crosses(attributes: &AttributeMap, path: &Path) -> bool {
    let beneath = attributes
        .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
        .next()
        .is_some_and(|(next, _)| next.starts_with(path));

    let mut ancestor = Path::root();
    let above = path.segments().split_last().is_some_and(|(_, branches)| {
        branches.iter().any(|name| {
            ancestor = ancestor.child(name);
            attributes
                .get(&ancestor)
                .is_some_and(|above| !above.kind().is_branch())
        })
    });

    beneath || above
}

/// Removes the attributes at or under a path that a test does not
/// keep, from the map the caller holds open.
///
/// Returns them, so the caller drops them once it releases the map.
fn drain(
    attributes: &mut AttributeMap,
    prefix: &Path,
    keep: impl Fn(&Arc<dyn Attribute>) -> bool,
) -> Vec<Arc<dyn Attribute>> {
    let paths: Vec<Path> = attributes
        .range(prefix..)
        .take_while(|(path, _)| path.starts_with(prefix))
        .filter(|(_, attribute)| !keep(attribute))
        .map(|(path, _)| path.clone())
        .collect();

    paths
        .iter()
        .filter_map(|path| attributes.remove(path))
        .collect()
}

/// Reports whether two handles reach the same attribute.
fn same(one: &Arc<dyn Attribute>, other: &Arc<dyn Attribute>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(one), Arc::as_ptr(other))
}
