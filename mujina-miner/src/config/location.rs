//! Configuration file and directory discovery.
//!
//! MIP-0001 UR11 keeps the daemon out of system paths unless it runs
//! as a packaged service. This module covers an explicit file, an
//! explicit directory, and a `.mujina/` directory found by walking up
//! from the working directory. The system layout, the XDG layout, and
//! the flags that select them are not built yet.

use std::env;
use std::path::{Path, PathBuf};

use crate::tracing::prelude::*;

/// Environment variable specifying one read-only config file.
const CONFIG_FILE: &str = "MUJINA_CONFIG_FILE";

/// Environment variable specifying the configuration directory.
const DIR: &str = "MUJINA_DIR";

/// Directory name checked when walking up from the working directory.
const DISCOVERED_DIR: &str = ".mujina";

/// Main configuration file inside a configuration directory.
const MAIN: &str = "config.yaml";

/// Drop-in configuration directory inside a configuration directory.
const DROP_IN: &str = "config.d";

/// File where the daemon saves client writes.
const SAVED: &str = "saved-config.yaml";

/// Discovered configuration storage location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// Single configuration file read at startup.
    ///
    /// Nothing persists to disk, so client writes last only while the
    /// daemon runs.
    File(PathBuf),

    /// Directory containing configuration files and saved config.
    Directory(PathBuf),

    /// Compiled defaults with no configuration on disk.
    ///
    /// The daemon runs on compiled defaults, the environment, and
    /// transient client writes.
    Defaults,
}

impl Location {
    /// Returns the first location that resolves.
    pub fn discover() -> Self {
        if let Some(file) = env::var_os(CONFIG_FILE) {
            return Self::File(PathBuf::from(file));
        }
        if let Some(directory) = env::var_os(DIR) {
            return Self::Directory(PathBuf::from(directory));
        }
        match env::current_dir() {
            Ok(working) => Self::walk_up(&working),
            Err(e) => {
                warn!(error = %e, "cannot read the working directory");
                Self::Defaults
            }
        }
    }

    /// Logs where configuration comes from and goes to.
    ///
    /// Which location resolved decides whether a client's writes
    /// survive a restart, so say it once at startup rather than
    /// leaving it to be worked out from a missing file.
    pub fn announce(&self) {
        match self {
            Self::File(file) => info!(
                file = %file.display(),
                "Reading configuration from one file. A client's writes will not be saved."
            ),
            Self::Directory(directory) => info!(
                directory = %directory.display(),
                "Reading configuration from a directory."
            ),
            Self::Defaults => info!(
                "No configuration directory found. Running on compiled defaults \
                 and the environment; a client's writes will not be saved."
            ),
        }
    }

    /// Returns the configuration files to read, lowest first.
    ///
    /// The main file comes first and the drop-ins follow in lexical
    /// order, so a later file overrides an earlier one, which is
    /// systemd's drop-in convention.
    pub fn files(&self) -> Vec<PathBuf> {
        let directory = match self {
            Self::File(file) => return vec![file.clone()],
            Self::Directory(directory) => directory,
            Self::Defaults => return Vec::new(),
        };

        let mut files = Vec::new();
        let main = directory.join(MAIN);
        if main.is_file() {
            files.push(main);
        }

        let Ok(entries) = directory.join(DROP_IN).read_dir() else {
            return files;
        };
        let mut drop_ins: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|kind| kind == "yaml"))
            .collect();
        drop_ins.sort();
        files.extend(drop_ins);

        files
    }

    /// Returns the file the daemon saves a client's writes into.
    ///
    /// `None` means client writes are transient and last only until the
    /// next restart.
    pub fn saved(&self) -> Option<PathBuf> {
        match self {
            Self::Directory(directory) => Some(directory.join(SAVED)),
            Self::File(_) | Self::Defaults => None,
        }
    }

    /// Returns the first `.mujina` directory at or above a directory.
    fn walk_up(from: &Path) -> Self {
        for directory in from.ancestors() {
            let candidate = directory.join(DISCOVERED_DIR);
            if candidate.is_dir() {
                return Self::Directory(candidate);
            }
        }
        Self::Defaults
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_file_saves_nothing() {
        let location = Location::File(PathBuf::from("/tmp/one.yaml"));

        assert_eq!(location.files(), vec![PathBuf::from("/tmp/one.yaml")]);
        assert_eq!(location.saved(), None);
    }

    #[test]
    fn the_defaults_read_and_write_no_files() {
        assert!(Location::Defaults.files().is_empty());
        assert_eq!(Location::Defaults.saved(), None);
    }

    #[test]
    fn a_directory_saves_beside_its_config_files() {
        let location = Location::Directory(PathBuf::from("/etc/mujina"));

        assert_eq!(
            location.saved(),
            Some(PathBuf::from("/etc/mujina/saved-config.yaml"))
        );
    }
}
