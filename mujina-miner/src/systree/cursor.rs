//! Cursors for creating attributes under a path in the tree.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::watch;

use super::attribute::{Attribute, AttributeValue, Report, SettingValue};
use super::fault::{self, Fault};
use super::guard::{ReadGuard, WriteGuard};
use super::member::{Claim, Marker, MemberStatus};
use super::path::Path;
use super::setting::{Check, Setting, SettingCell};
use super::tree::Tree;

/// Handle to a path inside a tree.
///
/// A component receives a cursor, creates its values under it, and
/// retains the handles. Cloning copies the path and increments a
/// reference count, so passing cursors is cheap.
#[derive(Clone)]
pub struct Cursor {
    tree: Arc<Tree>,
    path: Path,
}

impl Cursor {
    /// Returns the path of this cursor.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a cursor on the named child.
    pub fn child(&self, name: &str) -> Self {
        Self {
            tree: Arc::clone(&self.tree),
            path: self.path.child(name),
        }
    }

    /// Returns a cursor on a named collection, and marks it as one.
    ///
    /// The collection then renders as an empty object while it has
    /// no member, where a child with nothing under it does not
    /// render at all.
    pub fn collection(&self, name: &str) -> Self {
        let collection = self.child(name);
        self.tree
            .attach(collection.path.clone(), Arc::new(Marker::Collection));
        collection
    }

    /// Claims a member's place in the collection under this cursor.
    ///
    /// Returns a cursor on the member and the claim. The member's
    /// status attaches with the claim and reads present. The member
    /// lives until the claim drops. Whatever an earlier claim left
    /// under the name leaves the tree first.
    pub fn member(&self, name: &str) -> (Self, Claim) {
        let member = self.child(name);
        let marker: Arc<dyn Attribute> = Arc::new(Marker::Member);

        let (sender, _) = watch::channel(MemberStatus::Present);
        let sender = Arc::new(sender);
        self.tree.claim(
            &member.path,
            marker.clone(),
            member.path.child("status"),
            sender.clone(),
        );

        let claim = Claim::new(
            Arc::clone(&self.tree),
            member.clone(),
            marker,
            Report::new(sender),
        );
        (member, claim)
    }

    /// Attaches an attribute for the caller to report and returns its
    /// handle.
    ///
    /// The unit joins the attribute's name, so `voltage` becomes
    /// `voltage_v`. Pass the name without the unit suffix and the
    /// two stay in sync.
    pub fn report<T: AttributeValue>(&self, name: &str, initial: T) -> Report<T> {
        let (sender, _) = watch::channel(initial);
        let sender = Arc::new(sender);

        let attribute: Arc<dyn Attribute> = sender.clone();
        self.tree
            .attach(self.path.child(&with_unit(name, T::UNIT)), attribute);

        Report::new(sender)
    }

    /// Attaches an attribute a client sets and returns its handle.
    ///
    /// The setting resolves from the layers as it is created, so the
    /// component's first read already sees the configured value and
    /// nothing has to wait for a second pass. A value no layer
    /// supplies keeps the default given here.
    pub fn setting<T: SettingValue>(&self, name: &str, default: T) -> Setting<T> {
        self.attach_setting(name, default, None)
    }

    /// Attaches a setting that rejects the values a validator refuses.
    ///
    /// The validator runs on each value that tries to enter, whatever
    /// layer it came from, which is what MIP-0001 UR6 asks for.
    pub fn setting_checked<T: SettingValue>(
        &self,
        name: &str,
        default: T,
        check: impl Fn(&T) -> Result<(), String> + Send + Sync + 'static,
    ) -> Setting<T> {
        self.attach_setting(name, default, Some(SettingCell::checking(check)))
    }

    /// Registers a check over two settings.
    ///
    /// A setting's validator sees one value. This check sees the
    /// values the two settings would take once a change is in, so a
    /// write or a reload that moves both is judged on the new pair.
    /// A write the check refuses is refused whole. Values from the
    /// layers that it refuses get a warning, and both settings take
    /// their defaults. The check also runs once now, on the values
    /// the settings resolved to as they attached.
    ///
    /// The check lives until one of the two settings leaves the
    /// tree. It runs while the tree is locked, so it must not
    /// attach an attribute or open a guard.
    pub fn check_pair<A: SettingValue, B: SettingValue>(
        &self,
        first: &Setting<A>,
        second: &Setting<B>,
        check: impl Fn(&A, &B) -> Result<(), String> + Send + Sync + 'static,
    ) {
        self.tree.attach_pair(first, second, check);
    }

    /// Attaches a fault value under this cursor, tied to the
    /// member's status.
    ///
    /// The fault starts null. Pass the status of the member that
    /// can fail, from its [`Claim`]. The tree then writes that
    /// status with each raise and each clear.
    pub fn fault<T: AttributeValue>(&self, name: &str, status: &Report<MemberStatus>) -> Fault<T> {
        self.attach_fault(name, status, None)
    }

    /// Attaches a fault with a check that runs when a client clears
    /// it.
    ///
    /// A clear the check refuses is refused with the check's
    /// reason, and the fault stays.
    ///
    /// The check runs while the tree is locked, so it must not
    /// attach an attribute or open a guard.
    pub fn fault_checked<T: AttributeValue>(
        &self,
        name: &str,
        status: &Report<MemberStatus>,
        check: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Fault<T> {
        self.attach_fault(name, status, Some(Box::new(check)))
    }

    /// Returns the subtree under this cursor as JSON.
    ///
    /// Returns `None` when no attribute lies at or under this path,
    /// keeping a missing node distinct from an attribute storing null.
    ///
    /// Acquires the tree's read lock, so a render never returns a
    /// torn document.
    pub fn render_json(&self) -> Option<Value> {
        self.tree.render(&self.path)
    }

    /// Opens the tree for reading.
    ///
    /// Values read through the guard come from the same instant.
    /// Reading a single value needs no guard. Release the guard
    /// before attaching an attribute or opening a write guard.
    ///
    /// Keep at most one read guard active on a thread, and do not
    /// render while a guard is active. A second read lock waits behind
    /// a writer that is already waiting, and that writer waits for the
    /// first guard, so the thread deadlocks.
    pub fn read(&self) -> ReadGuard<'_> {
        ReadGuard::open(&self.tree)
    }

    /// Opens the tree for writing.
    ///
    /// The guard covers the whole tree, not the subtree under this
    /// cursor. Keep the guard open only while writing. Attaching an
    /// attribute while a guard is open deadlocks.
    pub fn write(&self) -> WriteGuard<'_> {
        WriteGuard::open(&self.tree)
    }

    pub(super) fn new(tree: Arc<Tree>, path: Path) -> Self {
        Self { tree, path }
    }

    fn attach_setting<T: SettingValue>(
        &self,
        name: &str,
        default: T,
        check: Option<Check<T>>,
    ) -> Setting<T> {
        let path = self.path.child(&with_unit(name, T::UNIT));
        let cell = Arc::new(SettingCell::new(default, check));

        self.tree.attach_setting(path.clone(), cell.clone());
        Setting::new(cell, path)
    }

    fn attach_fault<T: AttributeValue>(
        &self,
        name: &str,
        status: &Report<MemberStatus>,
        check: Option<fault::Check>,
    ) -> Fault<T> {
        let fault = Fault::new(status.clone(), check);
        self.tree
            .attach(self.path.child(&with_unit(name, T::UNIT)), fault.erased());
        fault
    }
}

/// Appends a unit to an attribute's name.
fn with_unit(name: &str, unit: Option<&str>) -> String {
    match unit {
        Some(unit) => {
            debug_assert!(
                !name.ends_with(&format!("_{unit}")),
                "the type of {name} supplies its unit; pass the name without it"
            );
            format!("{name}_{unit}")
        }
        None => name.to_string(),
    }
}
