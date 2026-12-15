//! The map of all attributes, and the lock that groups writes.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use serde_json::Value;
use thiserror::Error;

use crate::tracing::prelude::*;

use super::attribute::{Attribute, AttributeKind, Candidate, SettingValue, ValueError};
use super::cursor::Cursor;
use super::guard::ReadGuard;
use super::member::{Claim, MemberStatus};
use super::pair::{self, Candidates, Pair};
use super::path::Path;
use super::render::{render_json, render_origins};
use super::resolver::{Origin, Resolver};
use super::selector::Selector;
use super::setting::Setting;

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

    /// The checks over pairs of settings.
    pairs: Vec<Pair>,
}

/// Error returned when a value cannot be written to a path.
#[derive(Debug, Error)]
pub enum WriteError {
    #[error("no attribute at {0}")]
    NoSuchAttribute(Path),

    #[error("{0} is a branch of the tree, not a value")]
    Branch(Path),

    #[error("{0} is a value, not a branch")]
    NotABranch(Path),

    #[error("{0} refuses the value: {1}")]
    Refused(Path, #[source] ValueError),

    #[error("{0} and {1} refuse their values together: {2}")]
    RefusedTogether(Path, Path, String),

    #[error(
        "the path crosses the saved entry {0}: a name is a value in one and a branch in the other"
    )]
    Crosses(Selector),
}

/// Write-locked transaction across validation, layer update, setting
/// resolution, and fault clearing.
///
/// Subscribers are notified and removed attributes are dropped only
/// after the transaction releases the lock.
pub struct Transaction<'a> {
    tree: &'a Tree,
    contents: RwLockWriteGuard<'a, Contents>,
    changed: Vec<Arc<dyn Attribute>>,
    removed: Vec<Removed>,
}

/// Candidate setting values computed inside a [`Transaction`].
pub struct Plan {
    candidates: Candidates,
    rejected: Vec<(Path, Origin, ValueError)>,
}

/// All attributes, in path order, so a subtree occupies a
/// contiguous range.
pub(super) type AttributeMap = BTreeMap<Path, Arc<dyn Attribute>>;

/// Attributes and pair checks removed from the tree.
///
/// The caller drops them after releasing the map, so their
/// destructors do not run under the lock.
type Removed = (Vec<Arc<dyn Attribute>>, Vec<Pair>);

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
                pairs: Vec::new(),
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
    /// An exact selector must match an existing attribute. A wildcard
    /// rule can match attributes that do not exist yet, so passing
    /// checks nothing about future attributes. The check rejects
    /// values refused by any matching attribute, rules targeting
    /// reported attributes or faults, and rules descending below an
    /// existing leaf attribute. Both exact and wildcard selectors fail
    /// when they match a branch that contains attributes.
    pub fn check(&self, selector: &Selector, value: &Value) -> Result<(), WriteError> {
        let contents = self.hold_for_reading();
        check_in(&contents.attributes, selector, value)
    }

    /// Runs an atomic configuration transaction under one write lock.
    ///
    /// Validation, layer updates, setting resolution, and fault
    /// clearing all observe one consistent snapshot of the tree.
    /// Subscribers are notified and removed attributes are dropped
    /// only after the lock is released.
    pub fn transact<T, E>(
        &self,
        f: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut tx = Transaction {
            tree: self,
            contents: self.hold_for_writing(),
            changed: Vec::new(),
            removed: Vec::new(),
        };
        let result = f(&mut tx);
        let Transaction {
            contents,
            changed,
            removed,
            ..
        } = tx;
        drop(contents);
        for attribute in changed {
            attribute.notify();
        }
        drop(removed);
        result
    }

    /// Reports whether an exact path exists as a branch in the tree.
    pub fn has_branch(&self, path: &Path) -> bool {
        let contents = self.hold_for_reading();
        let attributes = &contents.attributes;
        if attributes
            .get(path)
            .is_some_and(|attribute| attribute.kind().is_branch())
        {
            return true;
        }
        attributes
            .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
            .next()
            .is_some_and(|(next, _)| next.starts_with(path))
    }

    /// Reports whether a selector matches at least one branch in the
    /// tree.
    pub fn has_branch_matching(&self, selector: &Selector) -> bool {
        let contents = self.hold_for_reading();
        contents.attributes.iter().any(|(path, attribute)| {
            selector.branch_of(path).is_some()
                || (attribute.kind().is_branch() && selector.matches(path))
        })
    }

    /// Checks the pairs of settings a change to the layers would
    /// reach, and stores nothing.
    ///
    /// The selectors are the entries the change writes, and `after`
    /// answers as the layers would with the change in. Each setting
    /// a selector matches is checked at the value it would then
    /// take, which is its default where the setting rejects what
    /// the layers would supply. A setting the change leaves alone
    /// is checked at the value it has.
    pub fn check_pairs(
        &self,
        selectors: &[Selector],
        after: impl Fn(&Path) -> Option<(Value, Origin)>,
    ) -> Result<(), Vec<WriteError>> {
        let contents = self.hold_for_reading();
        let attributes = &contents.attributes;
        let pairs = &contents.pairs;

        let candidates = pairs
            .iter()
            .flat_map(Pair::members)
            .filter(|member| selectors.iter().any(|selector| selector.matches(member)))
            .filter_map(|member| {
                let candidate = Candidate::of(attributes.get(member)?.as_ref(), after(member));
                Some((member.clone(), candidate.unwrap_or(Candidate::Default)))
            })
            .collect();

        let refusals: Vec<_> = pair::refusals(pairs, &candidates)
            .into_iter()
            .map(|(pair, reason)| {
                let [first, second] = pair.members().clone();
                WriteError::RefusedTogether(first, second, reason)
            })
            .collect();
        if refusals.is_empty() {
            Ok(())
        } else {
            Err(refusals)
        }
    }

    /// Reports whether a selector matches an attribute of `kind`.
    pub fn names(&self, selector: &Selector, kind: AttributeKind) -> bool {
        self.hold_for_reading()
            .attributes
            .iter()
            .any(|(path, attribute)| attribute.kind() == kind && selector.matches(path))
    }

    /// Reports whether a selector is the path of a fault.
    ///
    /// A write there is a client's clear. It is not configuration,
    /// so the caller keeps it out of the layers.
    pub fn is_fault(&self, selector: &Selector) -> bool {
        selector.as_path().is_some_and(|path| {
            self.hold_for_reading()
                .attributes
                .get(&path)
                .is_some_and(|attribute| attribute.kind() == AttributeKind::Fault)
        })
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

    /// Returns the value or subtree of each node a selector matches,
    /// and the layer each setting among them came from, both keyed by
    /// full path.
    ///
    /// When a selector matches a branch or marker, that entry contains
    /// the nested subtree below it while `origins` maps each setting
    /// under it by full path. The two documents come from one instant,
    /// as those of [`render_with_origins`](Self::render_with_origins)
    /// do.
    pub fn render_matching_with_origins(&self, selector: &Selector) -> (Value, Value) {
        let contents = self.hold_for_reading();
        let mut matched = BTreeSet::new();
        for path in contents.attributes.keys() {
            if selector.matches(path) {
                matched.insert(path.clone());
            } else if let Some(branch) = selector.branch_of(path) {
                matched.insert(branch);
            }
        }

        let mut values = serde_json::Map::new();
        let mut origins = serde_json::Map::new();
        for path in matched {
            if let Some(rendered) = render_json(&contents.attributes, &path) {
                values.insert(path.to_string(), rendered);
            }
            for (attr_path, attribute) in contents
                .attributes
                .range(&path..)
                .take_while(|(attr_path, _)| attr_path.starts_with(&path))
            {
                if let Some(origin) = attribute.origin() {
                    origins.insert(attr_path.to_string(), origin.as_str().into());
                }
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

    /// Clears the fault at each selector, as a client's write of
    /// null asks.
    ///
    /// Call it once [`check`](Self::check) has passed each write.
    /// The status of the fault's member changes in the same write,
    /// so a render shows both changed or neither.
    pub fn clear_faults(&self, faults: &[Selector]) {
        let changed: Vec<_> = {
            let contents = self.hold_for_writing();
            faults
                .iter()
                .filter_map(Selector::as_path)
                .filter_map(|path| contents.attributes.get(&path).cloned())
                .flat_map(|fault| fault.clear())
                .collect()
        };

        // Release the tree before waking subscribers, so one that
        // reads on wake does not block on this write.
        for attribute in changed {
            attribute.notify();
        }
    }

    /// Rewrites the settings whose paths satisfy `names`.
    ///
    /// Each setting's value is worked out before any is stored, so
    /// a check over a pair of them sees the new values together,
    /// whatever order they come in.
    fn resolve(&self, names: impl Fn(&Path) -> bool) {
        let mut contents = self.hold_for_writing();
        let candidates = contents
            .attributes
            .iter()
            .filter(|(path, attribute)| attribute.kind() == AttributeKind::Setting && names(path))
            .map(|(path, setting)| (path.clone(), self.candidate(path, setting.as_ref())))
            .collect();
        let changed = self.settle(&contents, candidates);

        let removed = self.prune(&mut contents);

        // Release the tree before waking subscribers, so one that
        // reads on wake does not block on this write.
        drop(contents);
        for attribute in changed {
            attribute.notify();
        }
        drop(removed);
    }

    /// Returns the value a setting would take from the layers.
    ///
    /// Walks matching layers from highest to lowest. A value the
    /// setting rejects gets a warning and falls through to the next
    /// lower layer, reaching the default only if no layer supplies an
    /// accepted value.
    fn candidate(&self, path: &Path, setting: &dyn Attribute) -> Candidate {
        for (value, origin) in self.resolver.resolve_candidates(path) {
            match setting.admit_json(&value) {
                Ok(admitted) => return Candidate::Supplied(admitted, origin),
                Err(e) => {
                    warn!(%path, layer = %origin, error = %e, "rejecting a configured value");
                }
            }
        }
        Candidate::Default
    }

    /// Stores the candidates of a change, once the pairs it reaches
    /// have checked them.
    ///
    /// A pair that refuses its values gets a warning, and both of
    /// its settings take their defaults instead. Returns the attributes
    /// whose values changed, for the caller to notify once it
    /// releases the map.
    fn settle(&self, contents: &Contents, mut candidates: Candidates) -> Vec<Arc<dyn Attribute>> {
        for (pair, reason) in pair::refusals(&contents.pairs, &candidates) {
            let [first, second] = pair.members().clone();
            warn!(%first, %second, %reason, "rejecting configured values that conflict");
            candidates.extend([(first, Candidate::Default), (second, Candidate::Default)]);
        }

        candidates
            .into_iter()
            .filter_map(|(path, candidate)| {
                let attribute = contents.attributes.get(&path)?;
                attribute.store(candidate).then(|| attribute.clone())
            })
            .collect()
    }

    /// Removes each kept member that no entry includes any longer.
    ///
    /// Returns what it removed, for the caller to drop once it
    /// releases the map.
    fn prune(&self, contents: &mut Contents) -> Vec<Removed> {
        let gone: Vec<Path> = contents
            .kept
            .iter()
            .filter(|member| !self.resolver.keeps_member(member))
            .cloned()
            .collect();

        gone.iter()
            .map(|member| {
                contents.kept.remove(member);
                self.drain(contents, member, |_| false)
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
            let removed = self.drain(&mut contents, member, |_| false);
            insert(&mut contents.attributes, member.clone(), marker);
            insert(&mut contents.attributes, status_path, status);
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
    /// status reads absent. Its fault leaves with its reports.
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
                self.drain(&mut contents, member, |attribute| {
                    let reported = matches!(
                        attribute.kind(),
                        AttributeKind::Reported | AttributeKind::Fault
                    );
                    !reported || claim.kept().iter().any(|kept| same(kept, attribute))
                })
            } else {
                self.drain(&mut contents, member, |_| false)
            }
        };

        if let Some(status) = absent {
            status.notify();
        }
        drop(removed);
    }

    /// Removes the attributes at or under a path that a test does
    /// not keep, from the tree the caller has open.
    ///
    /// A pair that loses a setting goes with it. Returns what it
    /// removed, so the caller drops it once it releases the map.
    fn drain(
        &self,
        contents: &mut Contents,
        prefix: &Path,
        keep: impl Fn(&Arc<dyn Attribute>) -> bool,
    ) -> Removed {
        let Contents {
            attributes, pairs, ..
        } = contents;
        let paths: Vec<Path> = attributes
            .range(prefix..)
            .take_while(|(path, _)| path.starts_with(prefix))
            .filter(|(_, attribute)| !keep(attribute))
            .map(|(path, _)| path.clone())
            .collect();

        let removed = paths
            .iter()
            .filter_map(|path| attributes.remove(path))
            .collect();

        let orphaned = pairs
            .extract_if(.., |pair| {
                let gone = |member| !attributes.contains_key(member);
                pair.members().iter().any(gone)
            })
            .collect();

        (removed, orphaned)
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
        let changed = {
            let mut contents = self.contents.write();
            let candidate = self.candidate(&path, setting.as_ref());
            insert(&mut contents.attributes, path.clone(), setting);
            self.settle(&contents, Candidates::from([(path, candidate)]))
        };
        for attribute in changed {
            attribute.notify();
        }
    }

    /// Registers a check over two settings, and runs it on the
    /// values they have.
    ///
    /// The settings resolved as they attached, before any check saw
    /// the two together, so a pair the check refuses gets a warning
    /// and both settings take their defaults. The pair lives as
    /// long as its settings. It goes with the first of them to
    /// leave the tree.
    pub(super) fn attach_pair<A: SettingValue, B: SettingValue>(
        &self,
        first: &Setting<A>,
        second: &Setting<B>,
        check: impl Fn(&A, &B) -> Result<(), String> + Send + Sync + 'static,
    ) {
        let changed: Vec<_> = {
            let mut contents = self.contents.write();
            let pair = Pair::new(first.clone(), second.clone(), check);
            let refused = pair.check(&Candidates::new());
            contents.pairs.push(pair);

            match refused {
                Ok(()) => Vec::new(),
                Err(reason) => {
                    let (first_at, second_at) = (first.path(), second.path());
                    warn!(%first_at, %second_at, %reason, "rejecting configured values that conflict");
                    [first.erased(), second.erased()]
                        .into_iter()
                        .filter(|setting| setting.store(Candidate::Default))
                        .collect()
                }
            }
        };
        for attribute in changed {
            attribute.notify();
        }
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

impl Transaction<'_> {
    /// Checks a value against each attribute matched by `selector`.
    pub fn check(&self, selector: &Selector, value: &Value) -> Result<(), WriteError> {
        check_in(&self.contents.attributes, selector, value)
    }

    /// Reports whether a selector matches a fault attribute.
    pub fn is_fault(&self, selector: &Selector) -> bool {
        selector.as_path().is_some_and(|path| {
            self.contents
                .attributes
                .get(&path)
                .is_some_and(|attribute| attribute.kind() == AttributeKind::Fault)
        })
    }

    /// Validates all attached settings against a candidate layer
    /// lookup.
    ///
    /// Returns each setting that rejects the value supplied for its
    /// path.
    pub fn check_layer<'a>(
        &self,
        lookup: impl Fn(&Path) -> Option<&'a Value>,
    ) -> Result<(), Vec<WriteError>> {
        let refusals: Vec<_> = self
            .contents
            .attributes
            .iter()
            .filter(|(_, attribute)| attribute.kind() == AttributeKind::Setting)
            .filter_map(|(path, setting)| {
                let value = lookup(path)?;
                setting
                    .admit_json(value)
                    .err()
                    .map(|e| WriteError::Refused(path.clone(), e))
            })
            .collect();
        if refusals.is_empty() {
            Ok(())
        } else {
            Err(refusals)
        }
    }

    /// Computes candidate values for settings matching any of
    /// `selectors`.
    pub fn plan_matching(
        &self,
        selectors: &[Selector],
        resolve: impl Fn(&Path) -> Vec<(Value, Origin)>,
    ) -> Plan {
        self.plan(
            |path| selectors.iter().any(|selector| selector.matches(path)),
            resolve,
        )
    }

    /// Computes candidate values for each setting in the tree.
    pub fn plan_all(&self, resolve: impl Fn(&Path) -> Vec<(Value, Origin)>) -> Plan {
        self.plan(|_| true, resolve)
    }

    /// Checks all pairs reached by a plan, returning any refusals.
    pub fn check_pairs(&self, plan: &Plan) -> Result<(), Vec<WriteError>> {
        self.check_pairs_if(plan, |_| true)
    }

    /// Checks pairs reached by a plan where at least one member's
    /// resulting origin satisfies `include_origin`.
    pub fn check_pairs_if(
        &self,
        plan: &Plan,
        include_origin: impl Fn(Origin) -> bool,
    ) -> Result<(), Vec<WriteError>> {
        let origin_of = |member: &Path| match plan.candidates.get(member) {
            Some(Candidate::Supplied(_, origin)) => Some(*origin),
            Some(Candidate::Default) => Some(Origin::Builtin),
            None => self
                .contents
                .attributes
                .get(member)
                .and_then(|attribute| attribute.origin()),
        };

        let refusals: Vec<_> = pair::refusals(&self.contents.pairs, &plan.candidates)
            .into_iter()
            .filter(|(pair, _)| {
                pair.members()
                    .iter()
                    .any(|member| origin_of(member).is_some_and(&include_origin))
            })
            .map(|(pair, reason)| {
                let [first, second] = pair.members().clone();
                WriteError::RefusedTogether(first, second, reason)
            })
            .collect();
        if refusals.is_empty() {
            Ok(())
        } else {
            Err(refusals)
        }
    }

    /// Stores a plan whose pairs have already passed validation and
    /// prunes any kept members no longer referenced by configuration.
    pub fn commit_checked(&mut self, plan: Plan) {
        log_rejected(&plan.rejected);
        for (path, candidate) in plan.candidates {
            if let Some(attribute) = self.contents.attributes.get(&path)
                && attribute.store(candidate)
            {
                self.mark_changed(attribute.clone());
            }
        }
        let pruned = self.tree.prune(&mut self.contents);
        self.removed.extend(pruned);
    }

    /// Stores a plan through `settle`, falling back conflicting
    /// lower-layer pairs to their defaults, and prunes unreferenced
    /// kept members.
    pub fn commit_settling(&mut self, plan: Plan) {
        log_rejected(&plan.rejected);
        let changed = self.tree.settle(&self.contents, plan.candidates);
        for attribute in changed {
            self.mark_changed(attribute);
        }
        let pruned = self.tree.prune(&mut self.contents);
        self.removed.extend(pruned);
    }

    /// Clears each fault at `faults` within this transaction.
    pub fn clear_faults(&mut self, faults: &[Selector]) {
        let cleared: Vec<_> = faults
            .iter()
            .filter_map(Selector::as_path)
            .filter_map(|path| self.contents.attributes.get(&path).cloned())
            .flat_map(|fault| fault.clear())
            .collect();
        for attribute in cleared {
            self.mark_changed(attribute);
        }
    }

    fn plan(
        &self,
        names: impl Fn(&Path) -> bool,
        resolve: impl Fn(&Path) -> Vec<(Value, Origin)>,
    ) -> Plan {
        let mut candidates = Candidates::new();
        let mut rejected = Vec::new();
        for (path, setting) in &self.contents.attributes {
            if setting.kind() != AttributeKind::Setting || !names(path) {
                continue;
            }
            let mut chosen = Candidate::Default;
            for (value, origin) in resolve(path) {
                match setting.admit_json(&value) {
                    Ok(admitted) => {
                        chosen = Candidate::Supplied(admitted, origin);
                        break;
                    }
                    Err(e) => rejected.push((path.clone(), origin, e)),
                }
            }
            candidates.insert(path.clone(), chosen);
        }
        Plan {
            candidates,
            rejected,
        }
    }

    fn mark_changed(&mut self, attribute: Arc<dyn Attribute>) {
        if !self
            .changed
            .iter()
            .any(|existing| same(existing, &attribute))
        {
            self.changed.push(attribute);
        }
    }
}

/// Logs configured values rejected during candidate planning.
fn log_rejected(rejected: &[(Path, Origin, ValueError)]) {
    for (path, origin, error) in rejected {
        warn!(%path, layer = %origin, %error, "rejecting a configured value");
    }
}

/// Checks a value against each attribute matched by `selector` in
/// `attributes`.
fn check_in(
    attributes: &AttributeMap,
    selector: &Selector,
    value: &Value,
) -> Result<(), WriteError> {
    let exact = selector.as_path();
    if let Some(path) = &exact
        && let Some(attribute) = attributes.get(path)
    {
        return attribute
            .admit_json(value)
            .map(drop)
            .map_err(|e| WriteError::Refused(path.clone(), e));
    }

    if let Some(branch) = attributes.keys().find_map(|path| selector.branch_of(path)) {
        return Err(WriteError::Branch(branch));
    }
    if let Some(path) = exact {
        return Err(WriteError::NoSuchAttribute(path));
    }
    if let Some(leaf) = attributes
        .iter()
        .filter(|(_, attribute)| !attribute.kind().is_branch())
        .find_map(|(path, _)| selector.descends_below(path).then_some(path))
    {
        return Err(WriteError::NotABranch(leaf.clone()));
    }

    attributes
        .iter()
        .filter(|(path, _)| selector.matches(path))
        .try_for_each(|(path, attribute)| {
            // A rule stands for attributes yet to come, and a
            // clear is for one fault as it is now.
            let admitted = match attribute.kind() {
                AttributeKind::Fault => Err(ValueError::ClearOnly),
                _ => attribute.admit_json(value).map(drop),
            };
            admitted.map_err(|e| WriteError::Refused(path.clone(), e))
        })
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

/// Reports whether two handles reach the same attribute.
fn same(one: &Arc<dyn Attribute>, other: &Arc<dyn Attribute>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(one), Arc::as_ptr(other))
}
