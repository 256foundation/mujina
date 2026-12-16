//! Configuration file and directory discovery.
//!
//! MIP-0001 UR11 keeps the daemon out of system paths unless it runs
//! as a packaged service. This module covers an explicit file, an
//! explicit directory, and a `.mujina/` directory found by walking up
//! from the working directory. The system layout, the XDG layout, and
//! the flags that select them are not built yet.

use std::env;
use std::ffi::OsString;
use std::io;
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
    ///
    /// Empty environment variables are treated as unset.
    pub fn discover() -> Self {
        let working = match env::current_dir() {
            Ok(working) => Some(working),
            Err(e) => {
                warn!(error = %e, "cannot read the working directory");
                None
            }
        };
        Self::discover_from(
            env::var_os(CONFIG_FILE),
            env::var_os(DIR),
            working.as_deref(),
        )
    }

    /// Resolves a location from explicit environment values and a
    /// working directory.
    fn discover_from(
        config_file: Option<OsString>,
        dir: Option<OsString>,
        working: Option<&Path>,
    ) -> Self {
        if let Some(file) = config_file.filter(|value| !value.is_empty()) {
            return Self::File(PathBuf::from(file));
        }
        if let Some(directory) = dir.filter(|value| !value.is_empty()) {
            return Self::Directory(PathBuf::from(directory));
        }
        match working {
            Some(working) => Self::walk_up(working),
            None => Self::Defaults,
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
    /// systemd's drop-in convention. An absent `config.d/` directory
    /// yields no drop-ins; any other error reading `config.d/` is
    /// returned to the caller.
    pub fn files(&self) -> io::Result<Vec<PathBuf>> {
        let directory = match self {
            Self::File(file) => return Ok(vec![file.clone()]),
            Self::Directory(directory) => directory,
            Self::Defaults => return Ok(Vec::new()),
        };

        let mut files = Vec::new();
        let main = directory.join(MAIN);
        if main.is_file() {
            files.push(main);
        }

        let entries = match directory.join(DROP_IN).read_dir() {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
            Err(e) => return Err(e),
        };

        let mut drop_ins = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|kind| kind == "yaml") {
                drop_ins.push(path);
            }
        }
        drop_ins.sort();
        files.extend(drop_ins);

        Ok(files)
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn scratch_dir() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mujina-location-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn a_single_file_saves_nothing() {
        let location = Location::File(PathBuf::from("/tmp/one.yaml"));

        assert_eq!(
            location.files().expect("single file"),
            vec![PathBuf::from("/tmp/one.yaml")]
        );
        assert_eq!(location.saved(), None);
    }

    #[test]
    fn the_defaults_read_and_write_no_files() {
        assert!(Location::Defaults.files().expect("defaults").is_empty());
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

    #[test]
    fn empty_env_vars_are_treated_as_unset() {
        let dir = scratch_dir();
        let discovered = dir.join(DISCOVERED_DIR);
        std::fs::create_dir_all(&discovered).expect("create .mujina");

        let from_empty_both = Location::discover_from(
            Some(OsString::from("")),
            Some(OsString::from("")),
            Some(&dir),
        );
        assert_eq!(from_empty_both, Location::Directory(discovered.clone()));

        let from_empty_file = Location::discover_from(
            Some(OsString::from("")),
            Some(OsString::from("/etc/mujina")),
            Some(&dir),
        );
        assert_eq!(
            from_empty_file,
            Location::Directory(PathBuf::from("/etc/mujina"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absent_drop_in_directory_is_empty_and_non_directory_errors() {
        let dir = scratch_dir();
        let location = Location::Directory(dir.clone());
        assert!(location.files().expect("absent config.d").is_empty());

        // A regular file where config.d belongs fails read_dir
        // instead of silently disappearing.
        std::fs::write(dir.join(DROP_IN), "not a directory").expect("write file");
        assert!(location.files().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
