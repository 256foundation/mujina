//! Attributes that store single values and handles that reference them.

use std::any::Any;
use std::sync::Arc;

use serde_json::Value;
use thiserror::Error;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;

use super::resolver::Origin;

/// A handle to a single value reported by a component.
///
/// Cloning the handle produces another handle to the same attribute.
/// The tree retains its own handle for as long as the member the
/// attribute belongs to lives, so a component may drop its handle
/// without closing the attribute for subscribers.
///
/// `Report` provides no `set` method. Writes go through a write guard
/// obtained from a cursor.
pub struct Report<T> {
    value: Arc<watch::Sender<T>>,
}

/// Requirements for a value stored in an attribute.
///
/// `Clone` allows a read to return a copy. `PartialEq` enables a write
/// to compare before storing, suppressing wakeups when the value is
/// unchanged. `Send` and `Sync` permit the value to cross threads.
/// `'static` excludes borrowed data, since the tree outlives the
/// components that write to it.
///
/// An implementation specifies the value's JSON form and unit in the
/// API. Quantity types stay free of API knowledge, and one
/// implementation defines the unit for all attributes of that type.
pub trait AttributeValue: Clone + PartialEq + Send + Sync + 'static {
    /// Unit suffix of the value.
    ///
    /// The unit joins the attribute's name, so `voltage` becomes
    /// `voltage_v`.
    ///
    /// Use the SI symbol where the quantity has one. Where the
    /// quantity counts events over a span of time, give the span in
    /// the unit, as in `per_s` or `per_h`, so `hashes` becomes
    /// `hashes_per_s`. Use `None` for a value with no unit.
    const UNIT: Option<&'static str> = None;

    /// Converts the value to JSON in the unit given by
    /// [`UNIT`](Self::UNIT).
    fn to_json(&self) -> Value;
}

/// Requirements for a value a client or a config file may set.
///
/// A setting arrives as JSON, from a config file, an environment
/// variable, or an API write, so it reads back from the same form
/// [`AttributeValue::to_json`] writes, in the unit the name gives.
pub trait SettingValue: AttributeValue + Sized {
    /// Reads the value from the JSON form a client writes.
    fn from_json(value: &Value) -> Result<Self, ValueError>;
}

/// Error returned when an attribute rejects a value.
#[derive(Debug, Error)]
pub enum ValueError {
    #[error("expected {0}")]
    WrongType(&'static str),

    #[error("{0}")]
    Rejected(String),

    #[error("the daemon reports this value, so a client cannot set it")]
    Reported,

    #[error("a client can only clear this value, by writing null to its path")]
    ClearOnly,

    #[error("this is a collection of members, not a value")]
    Collection,

    #[error("this is a member of a collection, not a value")]
    Member,
}

/// Kind of value an attribute stores, or the branch it marks.
///
/// MIP-0001 defines reported and setting attributes. A fault is a
/// third kind, which the daemon reports and a client may clear.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttributeKind {
    /// Value that the daemon measures or computes and clients read.
    Reported,

    /// Value that clients set and the daemon obeys.
    Setting,

    /// Fault that the daemon raises and a client clears by writing
    /// null.
    ///
    /// The daemon does not save the clear.
    Fault,

    /// Marker for a collection branch, with no value.
    Collection,

    /// Marker for a member branch in a collection, with no value.
    ///
    /// Represents the claim a component owns on that member.
    Member,
}

impl AttributeKind {
    /// Reports whether the entry marks a branch rather than storing a
    /// value.
    pub(super) fn is_branch(self) -> bool {
        matches!(self, Self::Collection | Self::Member)
    }
}

/// An attribute with its value type erased.
///
/// The tree stores all attributes under this trait, so one map can
/// keep attributes of different types.
pub(super) trait Attribute: Send + Sync {
    /// Wakes subscribers of this attribute.
    fn notify(&self);

    /// Returns the attribute's current value as JSON.
    ///
    /// The caller needs no knowledge of the value's type, which
    /// lets one piece of code render a subtree of mixed types.
    fn to_json(&self) -> Value;

    /// Returns which kind of value the attribute stores.
    ///
    /// Resolution reads this to find the settings, rather than
    /// being told which paths are settings.
    fn kind(&self) -> AttributeKind;

    /// Returns the layer the current value came from, for a setting.
    fn origin(&self) -> Option<Origin>;

    /// Parses and validates a JSON value without storing it.
    ///
    /// Returns the value with its type erased, as a candidate for
    /// [`store`](Self::store). A caller can also check each attribute
    /// a rule matches before writing to any of them. A reported
    /// attribute rejects each call. A fault admits only null, which
    /// clears it, and runs its check while the fault is set.
    fn admit_json(&self, value: &Value) -> Result<Box<dyn Any>, ValueError>;

    /// Stores the value a setting was found to take.
    ///
    /// Validation comes first, in [`admit_json`](Self::admit_json),
    /// so a rejected value never enters the tree. Returns whether
    /// the value changed, which tells the caller whether
    /// subscribers are owed a wakeup. A reported attribute stores
    /// nothing.
    fn store(&self, candidate: Candidate) -> bool;

    /// Clears a fault for a client null write without notifying
    /// subscribers.
    ///
    /// Returns the attributes whose values changed, for the caller
    /// to notify once it releases the map. They are the fault and
    /// the status of its member. An attribute of another kind
    /// changes nothing.
    fn clear(self: Arc<Self>) -> Vec<Arc<dyn Attribute>> {
        Vec::new()
    }
}

/// The value a setting would take in a change, before it is stored.
///
/// A change works out a candidate for each setting it reaches. It
/// stores them only after the checks over pairs of settings have
/// seen them together.
pub(super) enum Candidate {
    /// A value a layer supplies and the setting accepts, with the
    /// layer it came from.
    Supplied(Box<dyn Any>, Origin),

    /// The compiled default.
    ///
    /// A setting takes the default when no layer supplies its path, so
    /// deleting a saved entry exposes the default beneath it. It also
    /// takes the default in place of a value that it rejects, or that
    /// a check over its pair rejects.
    Default,
}

impl Candidate {
    /// Returns the value a setting would take from what the layers
    /// supply for its path.
    ///
    /// The error gives the reason the setting rejects the value, and
    /// the caller decides whether to log a warning before falling back
    /// to the default.
    pub(super) fn of(
        setting: &dyn Attribute,
        supplied: Option<(Value, Origin)>,
    ) -> Result<Self, ValueError> {
        match supplied {
            Some((value, origin)) => Ok(Self::Supplied(setting.admit_json(&value)?, origin)),
            None => Ok(Self::Default),
        }
    }
}

impl<T: AttributeValue> Report<T> {
    /// Returns the current value in the attribute.
    ///
    /// Acquires no lock. A single value cannot be partially read, so a
    /// solitary read requires no guard. The returned value may reflect
    /// a group of writes still in progress, since a guard stores
    /// incrementally and notifies subscribers upon release.
    pub fn get(&self) -> T {
        self.value.borrow().clone()
    }

    /// Returns a receiver that wakes when the value changes.
    ///
    /// To observe the current value and all subsequent values, perform
    /// these steps in order: subscribe, read the current value through
    /// the receiver, then wait. A write occurring after a read but
    /// before a subscribe would not wake the receiver. Prefer
    /// [`follow`](Self::follow) when possible to avoid such mistakes.
    pub fn subscribe(&self) -> watch::Receiver<T> {
        self.value.subscribe()
    }

    /// Returns a stream of the current value and each later value.
    ///
    /// The first await returns immediately with the value presently in
    /// the attribute, so iterating the stream processes the current
    /// value before awaiting changes.
    pub fn follow(&self) -> WatchStream<T> {
        WatchStream::new(self.value.subscribe())
    }

    pub(super) fn new(value: Arc<watch::Sender<T>>) -> Self {
        Self { value }
    }

    /// Returns a type-erased reference to this attribute.
    pub(super) fn erased(&self) -> Arc<dyn Attribute> {
        self.value.clone()
    }

    /// Stores a value in the attribute without notifying subscribers.
    ///
    /// Returns the attribute, with its type erased, when the value
    /// differs from the current value and its subscribers are owed a
    /// wakeup. The write guard aggregates those attributes and
    /// notifies their subscribers after releasing the tree.
    pub(super) fn store(&self, value: T) -> Option<Arc<dyn Attribute>> {
        store_quietly(&self.value, value).then(|| self.erased())
    }
}

impl<T> Clone for Report<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
        }
    }
}

impl<T: AttributeValue> Attribute for watch::Sender<T> {
    fn notify(&self) {
        self.send_modify(|_| ());
    }

    fn to_json(&self) -> Value {
        self.borrow().to_json()
    }

    fn kind(&self) -> AttributeKind {
        AttributeKind::Reported
    }

    fn origin(&self) -> Option<Origin> {
        None
    }

    fn admit_json(&self, _value: &Value) -> Result<Box<dyn Any>, ValueError> {
        Err(ValueError::Reported)
    }

    fn store(&self, _candidate: Candidate) -> bool {
        false
    }
}

/// Stores a value in a watch channel without waking its subscribers.
///
/// Returns whether the value changed, so a caller can wake them once
/// the group of writes it belongs to has finished.
pub(super) fn store_quietly<T: PartialEq>(channel: &watch::Sender<T>, value: T) -> bool {
    let mut changed = false;
    channel.send_if_modified(|current| {
        if *current != value {
            *current = value;
            changed = true;
        }
        // Value is stored regardless. Returning false suppresses
        // the immediate wakeup; the write guard emits it after
        // releasing the tree.
        //
        // tokio documents false as a promise that the value is
        // unmodified. It leaves the channel's version unchanged and
        // wakes nobody, which is the intent here. `notify` advances
        // the version afterward. A receiver that borrows in between
        // reads the new value before the notification arrives.
        false
    });
    changed
}
