//! Fault attributes that a component raises and a client clears.

use std::any::Any;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;

use super::attribute::{
    Attribute, AttributeKind, AttributeValue, Candidate, Report, ValueError, store_quietly,
};
use super::member::MemberStatus;
use super::resolver::Origin;

/// A handle to the reason a member failed.
///
/// The value is null while all is well. A component raises it
/// through a write guard, and it then stays until a client clears
/// it with a write of null. The daemon does not save the clear.
///
/// The member's status follows the fault. The tree writes the two
/// together, so the status reads faulted exactly while the fault
/// has a reason.
pub struct Fault<T> {
    cell: Arc<FaultCell<T>>,
}

impl<T: AttributeValue> Fault<T> {
    /// Returns the reason the fault was raised for, or `None`
    /// while all is well.
    pub fn get(&self) -> Option<T> {
        self.cell.value.borrow().clone()
    }

    /// Returns a receiver that wakes at a raise and at a clear.
    ///
    /// A client's clear tells the component that it may try again.
    pub fn subscribe(&self) -> watch::Receiver<Option<T>> {
        self.cell.value.subscribe()
    }

    /// Returns a stream of the current fault and each later change.
    pub fn follow(&self) -> WatchStream<Option<T>> {
        WatchStream::new(self.cell.value.subscribe())
    }

    pub(super) fn new(status: Report<MemberStatus>, check: Option<Check>) -> Self {
        Self {
            cell: Arc::new(FaultCell {
                value: watch::channel(None).0,
                status,
                check,
            }),
        }
    }

    /// Returns a type-erased reference to this attribute.
    pub(super) fn erased(&self) -> Arc<dyn Attribute> {
        self.cell.clone()
    }

    /// Stores a reason, or none, and the status that goes with it,
    /// without notifying subscribers.
    ///
    /// Returns the attributes whose values changed. The write
    /// guard notifies their subscribers after releasing the tree.
    pub(super) fn set(&self, reason: Option<T>) -> Vec<Arc<dyn Attribute>> {
        self.cell.clone().set(reason)
    }
}

impl<T> Clone for Fault<T> {
    fn clone(&self) -> Self {
        Self {
            cell: self.cell.clone(),
        }
    }
}

/// Internal state of a fault attribute.
///
/// The status belongs to the member that fails. The check runs at
/// a client's clear.
struct FaultCell<T> {
    value: watch::Sender<Option<T>>,
    status: Report<MemberStatus>,
    check: Option<Check>,
}

/// Validator that may reject a client clear with a reason.
pub(super) type Check = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

impl<T: AttributeValue> FaultCell<T> {
    /// Stores a reason, or none, and the status that goes with it.
    ///
    /// The caller keeps the tree open for writing, so a render
    /// observes both stores as one write.
    fn set(self: Arc<Self>, reason: Option<T>) -> Vec<Arc<dyn Attribute>> {
        let status = match reason {
            Some(_) => MemberStatus::Faulted,
            None => MemberStatus::Present,
        };
        let status = self.status.store(status);
        let fault = store_quietly(&self.value, reason).then_some(self as Arc<dyn Attribute>);

        fault.into_iter().chain(status).collect()
    }
}

impl<T: AttributeValue> Attribute for FaultCell<T> {
    fn notify(&self) {
        self.value.send_modify(|_| ());
    }

    fn to_json(&self) -> Value {
        self.value.borrow().to_json()
    }

    fn kind(&self) -> AttributeKind {
        AttributeKind::Fault
    }

    fn origin(&self) -> Option<Origin> {
        None
    }

    fn admit_json(&self, value: &Value) -> Result<Box<dyn Any>, ValueError> {
        if !value.is_null() {
            return Err(ValueError::ClearOnly);
        }
        // Clearing an unset fault changes nothing, so skip the check.
        if self.value.borrow().is_none() {
            return Ok(Box::new(()));
        }
        if let Some(check) = &self.check {
            check().map_err(ValueError::Rejected)?;
        }
        Ok(Box::new(()))
    }

    fn store(&self, _candidate: Candidate) -> bool {
        false
    }

    fn clear(self: Arc<Self>) -> Vec<Arc<dyn Attribute>> {
        self.set(None)
    }
}
