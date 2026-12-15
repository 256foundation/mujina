//! Setting value origins and layer resolution.
//!
//! Configuration layers store what was set, and the tree stores what
//! is in effect. A setting attribute asks a resolver for its value as
//! it is created, and again whenever a layer changes, so nothing in
//! the tree waits for configuration and nothing in configuration
//! waits for the tree.

use std::fmt;

use serde_json::Value;

use super::path::Path;

/// The layer a setting's value came from.
///
/// Listed lowest to highest. MIP-0001 UR3 fixes the order of all
/// but the last, which is what a client wrote since the daemon
/// started. A client's write goes into that layer and into the
/// saved layer, and the daemon writes no other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    /// Compiled into the daemon.
    Builtin,

    /// A file a package dropped in.
    Package,

    /// A file a system service wrote at boot.
    Runtime,

    /// A file the administrator wrote.
    Admin,

    /// What a client wrote through the API, kept across restarts.
    Saved,

    /// An environment variable, read once at startup.
    Environment,

    /// A command-line argument, read once at startup.
    Argument,

    /// Value written by a client since the daemon started.
    ///
    /// Outranks the layers read at startup until the next restart.
    Api,
}

/// Resolves the effective value for a setting path.
pub trait Resolver: Send + Sync {
    /// Returns the value in effect for a path and the layer it came
    /// from, or `None` when no layer specifies the path.
    fn resolve(&self, path: &Path) -> Option<(Value, Origin)>;

    /// Returns all matching values for a path, ordered from highest
    /// precedence layer to lowest.
    ///
    /// The tree walks these candidates in order so a value that a
    /// setting rejects falls through to lower layers before falling
    /// back to the compiled default.
    fn resolve_candidates(&self, path: &Path) -> Vec<(Value, Origin)> {
        self.resolve(path).into_iter().collect()
    }

    /// Reports whether an entry in any layer includes a member's
    /// own key, so the member stays while it is away.
    ///
    /// A rule with a wildcard where the key belongs includes no
    /// member. It describes a class, and a class keeps nothing.
    fn keeps_member(&self, member: &Path) -> bool;
}

/// Resolver with no layers.
///
/// Each setting keeps its compiled default.
pub struct Unconfigured;

impl Resolver for Unconfigured {
    fn resolve(&self, _path: &Path) -> Option<(Value, Origin)> {
        None
    }

    fn keeps_member(&self, _member: &Path) -> bool {
        false
    }
}

impl Origin {
    /// Returns the name the API reports for the layer.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Package => "package",
            Self::Runtime => "runtime",
            Self::Admin => "admin",
            Self::Saved => "saved",
            Self::Environment => "environment",
            Self::Argument => "argument",
            Self::Api => "api",
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
