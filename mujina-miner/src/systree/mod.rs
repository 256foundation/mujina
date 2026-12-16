//! Systree attribute tree for the miner.
//!
//! An attribute is one named value, and it has a path, like a file
//! in a filesystem. The hashrate of the first hash thread on a
//! Bitaxe board sits at
//! `/boards/bitaxe-gamma-e2f56f9b/threads/0/hashes_per_s`.
//!
//! A component such as a board attaches the attributes it reports
//! at startup and retains a handle to each. Reading and writing go
//! through the handle, so a component never builds a path.
//! MIP-0001 specifies the tree and the API that serves it.
//!
//! Attributes are nearly all that exists in memory. The path
//! `/boards/bitaxe-gamma-e2f56f9b/threads` exists only because the
//! attributes under it begin with it. sysfs gives such a directory
//! a kobject, and the systree has no counterpart to it. The
//! exceptions are markers. One declares a collection such as
//! `/boards`, so that it reads as empty while it has no member.
//! Another stands for the claim a component owns on a member of a
//! collection, which decides how long the member's attributes live.
//!
//! Three kinds of attribute live here. The daemon writes a report
//! and a client reads it. A client writes a setting and the daemon
//! obeys it, and its value comes from the configuration layers
//! through a [`Resolver`]. A component can register a check over
//! two settings that limit each other, which sees the values both
//! would take after a change (see [`Cursor::check_pair`]). The
//! daemon raises a [`Fault`] when a member fails, and a client
//! clears it with a write of null, which the daemon does not save.
//!
//! See `README.md` in this directory for the systree user mental
//! model and Rust contributor guide.

mod attribute;
mod cursor;
mod fault;
mod guard;
mod member;
mod pair;
mod path;
mod render;
mod resolver;
mod selector;
mod setting;
mod tree;
mod values;

#[cfg(test)]
mod tests;

pub use attribute::{AttributeKind, AttributeValue, Report, SettingValue, ValueError};
pub use cursor::Cursor;
pub use fault::Fault;
pub use guard::{ReadGuard, Readable, WriteGuard};
pub use member::{Claim, MemberStatus};
pub use path::{Path, PathError};
pub use render::leaves;
pub use resolver::{Origin, Resolver, Unconfigured};
pub use selector::Selector;
pub use setting::{Setting, in_range, within};
pub use tree::{Plan, Transaction, Tree, WriteError};
