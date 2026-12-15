//! Read and write guards for consistent snapshots of the tree.

use std::sync::Arc;

use parking_lot::{RwLockReadGuard, RwLockWriteGuard};

use super::attribute::{Attribute, AttributeValue, Report, SettingValue};
use super::fault::Fault;
use super::setting::Setting;
use super::tree::{AttributeMap, Contents, Tree};

/// An attribute handle whose current value can be read under a guard.
pub trait Readable {
    /// Value stored in the attribute.
    type Value;

    /// Returns the current value of the attribute.
    fn read_value(&self) -> Self::Value;
}

impl<T: AttributeValue> Readable for Report<T> {
    type Value = T;

    fn read_value(&self) -> T {
        self.get()
    }
}

impl<T: SettingValue> Readable for Setting<T> {
    type Value = T;

    fn read_value(&self) -> T {
        self.get()
    }
}

impl<T: AttributeValue> Readable for Fault<T> {
    type Value = Option<T>;

    fn read_value(&self) -> Option<T> {
        self.get()
    }
}

/// Guard that keeps the tree locked for writing.
///
/// All values written through one guard become visible together.
/// Subscribers are notified after the guard releases the tree.
pub struct WriteGuard<'a> {
    tree: Option<RwLockWriteGuard<'a, Contents>>,
    changed: Vec<Arc<dyn Attribute>>,
}

/// Guard that keeps the tree locked for reading.
///
/// All values read through one guard come from one instant in
/// time. Multiple readers can lock the tree at once, so one render
/// never waits for another.
pub struct ReadGuard<'a> {
    tree: RwLockReadGuard<'a, Contents>,
}

impl<'a> WriteGuard<'a> {
    pub(super) fn open(tree: &'a Tree) -> Self {
        Self {
            tree: Some(tree.hold_for_writing()),
            changed: Vec::new(),
        }
    }
}

impl WriteGuard<'_> {
    /// Writes a value to an attribute.
    pub fn set<T: AttributeValue>(&mut self, attribute: &Report<T>, value: T) {
        if let Some(unwoken) = attribute.store(value) {
            self.mark_changed(unwoken);
        }
    }

    /// Raises a fault for a reason, and marks its member faulted.
    pub fn raise<T: AttributeValue>(&mut self, fault: &Fault<T>, reason: T) {
        for unwoken in fault.set(Some(reason)) {
            self.mark_changed(unwoken);
        }
    }

    /// Reads the current value of an attribute, including any writes
    /// made through this guard.
    pub fn get<A: Readable>(&self, attribute: &A) -> A::Value {
        attribute.read_value()
    }

    /// Records a changed attribute once so each subscriber wakes at
    /// most once.
    fn mark_changed(&mut self, attribute: Arc<dyn Attribute>) {
        if !self
            .changed
            .iter()
            .any(|existing| std::ptr::addr_eq(Arc::as_ptr(existing), Arc::as_ptr(&attribute)))
        {
            self.changed.push(attribute);
        }
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        // Release the tree before notifying subscribers, so a
        // subscriber that reads on wake does not block on this guard.
        drop(self.tree.take());

        for attribute in self.changed.drain(..) {
            attribute.notify();
        }
    }
}

impl<'a> ReadGuard<'a> {
    pub(super) fn open(tree: &'a Tree) -> Self {
        Self {
            tree: tree.hold_for_reading(),
        }
    }
}

impl ReadGuard<'_> {
    /// Returns the current value of a report, setting, or fault.
    pub fn get<A: Readable>(&self, attribute: &A) -> A::Value {
        attribute.read_value()
    }

    /// Returns a reference to the tree's attribute map.
    pub(super) fn attributes(&self) -> &AttributeMap {
        &self.tree.attributes
    }
}
