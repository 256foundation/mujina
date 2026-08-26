//! The map of all attributes, and the lock that groups writes.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::tracing::prelude::*;

use super::attribute::Attribute;
use super::cursor::Cursor;
use super::path::Path;

/// The tree of all named values in the miner.
pub struct Tree {
    attributes: RwLock<AttributeMap>,
}

/// All attributes, in path order, so a subtree occupies a
/// contiguous range.
pub(super) type AttributeMap = BTreeMap<Path, Arc<dyn Attribute>>;

impl Tree {
    /// Creates an empty tree.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            attributes: RwLock::new(AttributeMap::new()),
        })
    }

    /// Returns a cursor on the root.
    pub fn root(self: &Arc<Self>) -> Cursor {
        Cursor::new(Arc::clone(self), Path::root())
    }

    /// Inserts an attribute at a path, replacing any existing
    /// attribute.
    pub(super) fn attach(&self, path: Path, attribute: Arc<dyn Attribute>) {
        let mut attributes = self.attributes.write();
        if crosses(&attributes, &path) {
            warn!(%path, "attaching an attribute whose path crosses another's");
        }
        if attributes.insert(path.clone(), attribute).is_some() {
            warn!(%path, "attaching an attribute where one already exists");
        }
    }

    /// Acquires the read lock on the tree.
    pub(super) fn hold_for_reading(&self) -> RwLockReadGuard<'_, AttributeMap> {
        self.attributes.read()
    }

    /// Acquires the write lock on the entire tree.
    pub(super) fn hold_for_writing(&self) -> RwLockWriteGuard<'_, AttributeMap> {
        self.attributes.write()
    }
}

/// Reports whether a path runs through another attribute, or
/// another attribute's path runs through it.
///
/// A name in a document is a value or a branch and never both, so
/// a render leaves out the deeper of two such attributes.
pub(super) fn crosses(attributes: &AttributeMap, path: &Path) -> bool {
    let beneath = attributes
        .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
        .next()
        .is_some_and(|(next, _)| next.starts_with(path));

    let mut ancestor = Path::root();
    let above = path.segments().split_last().is_some_and(|(_, branches)| {
        branches.iter().any(|name| {
            ancestor = ancestor.child(name);
            attributes.contains_key(&ancestor)
        })
    });

    beneath || above
}
