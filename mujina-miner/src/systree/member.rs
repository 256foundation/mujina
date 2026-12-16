//! Membership in a collection such as `/boards`.
//!
//! A component claims a member's place in a collection, and its
//! claim decides how long the member's attributes live. A member
//! goes when its claim is dropped, unless a configuration entry
//! includes the member's own key. The member then stays, absent,
//! with its settings, until no entry includes the key.

use std::sync::Arc;

use serde_json::{Map, Value};

use super::attribute::{Attribute, AttributeKind, AttributeValue, Report, ValueError};
use super::cursor::Cursor;
use super::resolver::Origin;
use super::tree::Tree;

/// Presence state of a collection member.
///
/// A board a client has tuned stays in the tree after it is
/// unplugged. Presence is therefore a value a member reports, not
/// the presence of a branch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemberStatus {
    /// Member is present and answering.
    Present,

    /// Member is absent.
    Absent,

    /// Member is present but not working.
    Faulted,
}

impl AttributeValue for MemberStatus {
    fn to_json(&self) -> Value {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Faulted => "faulted",
        }
        .into()
    }
}

/// Marker for a branch whose members come and go.
///
/// A path with attributes under it needs no marker; it exists
/// because they do. A collection is different in that its members
/// come and go, and a client that reads it between two of them is
/// owed an empty collection, not a path that is not there. A member
/// is marked too, so its place renders while the claim on it
/// stands. A marker sits in the map at the path it marks and
/// renders as an empty object, which the attributes under it fill.
pub(super) enum Marker {
    /// Marker for a collection.
    ///
    /// Keeps the collection visible when it has no members.
    Collection,

    /// Marker for a member's place in a collection.
    ///
    /// Each claim inserts its own marker, so the marker in the map
    /// identifies which claim owns the place.
    Member,
}

impl Attribute for Marker {
    fn notify(&self) {}

    fn to_json(&self) -> Value {
        Value::Object(Map::new())
    }

    fn kind(&self) -> AttributeKind {
        match self {
            Self::Collection => AttributeKind::Collection,
            Self::Member => AttributeKind::Member,
        }
    }

    fn origin(&self) -> Option<Origin> {
        None
    }

    fn store_json(&self, _value: &Value, _origin: Origin) -> Result<bool, ValueError> {
        Err(match self {
            Self::Collection => ValueError::Collection,
            Self::Member => ValueError::Member,
        })
    }

    fn check_json(&self, _value: &Value) -> Result<(), ValueError> {
        Err(match self {
            Self::Collection => ValueError::Collection,
            Self::Member => ValueError::Member,
        })
    }

    fn reset(&self) -> bool {
        false
    }
}

/// A component's claim on a member's place in a collection.
///
/// Dropping the claim ends the member. Its attributes leave the
/// tree, unless a configuration entry includes the member's key.
/// Then the member stays with any kept reports, its settings, and
/// its status, which reads absent, while its other reports leave. A
/// later claim on the same key clears what an earlier one left, and
/// the earlier claim's drop then changes nothing.
pub struct Claim {
    tree: Arc<Tree>,
    member: Cursor,
    marker: Arc<dyn Attribute>,
    status: Report<MemberStatus>,
    kept: Vec<Arc<dyn Attribute>>,
}

impl Claim {
    pub(super) fn new(
        tree: Arc<Tree>,
        member: Cursor,
        marker: Arc<dyn Attribute>,
        status: Report<MemberStatus>,
    ) -> Self {
        Self {
            tree,
            member,
            marker,
            kept: vec![status.erased()],
            status,
        }
    }

    /// Returns the handle to the member's status.
    pub fn status(&self) -> &Report<MemberStatus> {
        &self.status
    }

    /// Keeps a reported attribute in the tree if this member stays
    /// absent after its claim drops.
    ///
    /// Use this for static properties that still describe an absent
    /// member, such as a board's model. Passing a report outside this
    /// member's subtree has no effect.
    pub fn keep<T: AttributeValue>(&mut self, report: &Report<T>) {
        self.kept.push(report.erased());
    }

    pub(super) fn member(&self) -> &Cursor {
        &self.member
    }

    pub(super) fn marker(&self) -> &Arc<dyn Attribute> {
        &self.marker
    }

    pub(super) fn kept(&self) -> &[Arc<dyn Attribute>] {
        &self.kept
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.tree.release(self);
    }
}
