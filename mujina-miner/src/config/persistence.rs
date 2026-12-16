//! File loading and debounced saving for configuration layers.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context as _, Result};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use crate::systree::Origin;
use crate::tracing::prelude::*;

use super::Configuration;
use super::document;
use super::layers::Entry;
use super::location::Location;

/// Debounce delay before flushing saved configuration to disk.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(500);

impl Configuration {
    /// Writes saved config to its file until shutdown.
    ///
    /// A burst of writes waits out one debounce and costs one file
    /// write. Shutdown wakes out of any debounce immediately and
    /// writes only when pending changes exist.
    pub async fn save_until(self: Arc<Self>, shutdown: CancellationToken) {
        if self.saved_file.is_none() {
            debug!("Saved configuration is transient; nothing will be written.");
            return;
        }

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = self.save_requested.notified() => {}
            }

            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(DEBOUNCE) => {}
            }

            if self.is_dirty() {
                self.save().await;
            }
        }

        if self.is_dirty() {
            self.save().await;
        }
    }

    /// Writes saved config to its file and clears the dirty flag only
    /// after the atomic rename succeeds and no newer write arrived.
    async fn save(&self) {
        let Some(file) = &self.saved_file else {
            return;
        };

        let (generation, text) = {
            let layers = self.layers.read();
            let generation = self.generation.load(Ordering::Relaxed);
            match document::write(layers.entries(Origin::Saved)) {
                Ok(text) => (generation, text),
                Err(e) => {
                    error!(error = %e, "cannot write the saved configuration");
                    return;
                }
            }
        };

        if let Err(e) = write_saved(file, &text).await {
            error!(file = %file.display(), error = %format!("{e:#}"), "cannot save configuration");
            return;
        }

        debug!(file = %file.display(), "Saved configuration written.");

        // Acquire the read lock while checking generation so a
        // concurrent writer cannot interleave between the check and
        // clearing dirty.
        let _layers = self.layers.read();
        if self.generation.load(Ordering::Relaxed) == generation {
            self.dirty.store(false, Ordering::Release);
        }
    }
}

/// Reads each configuration file listed by `location`.
pub(super) fn read_files(location: &Location) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();

    for file in location
        .files()
        .context("cannot list configuration files")?
    {
        let read = read_file(&file)
            .with_context(|| format!("cannot use the configuration file {}", file.display()))?;
        info!(file = %file.display(), entries = read.len(), "Read a configuration file.");
        entries.extend(read);
    }

    Ok(entries)
}

/// Reads saved config, treating a missing file as an empty layer.
pub(super) fn read_saved(file: Option<&Path>) -> Result<Vec<Entry>> {
    let Some(file) = file else {
        return Ok(Vec::new());
    };
    if !file.exists() {
        return Ok(Vec::new());
    }

    let entries = read_file(file).with_context(|| {
        format!(
            "cannot use the saved configuration {}; correct the file or move it aside",
            file.display()
        )
    })?;
    info!(file = %file.display(), entries = entries.len(), "Read the saved configuration.");
    Ok(entries)
}

/// Reads one YAML file into configuration entries.
fn read_file(file: &Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(file).context("failed to read the file")?;
    document::read(&text)
}

/// Ensures parent directories exist, writes beside the target, syncs,
/// and atomically renames into place.
async fn write_saved(file: &Path, text: &str) -> Result<()> {
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }

    // Write beside the file and rename, so a crash mid-write leaves the
    // old file whole.
    let staged = file.with_extension("yaml.new");
    write_synced(&staged, text)
        .await
        .with_context(|| format!("cannot write staged file {}", staged.display()))?;
    tokio::fs::rename(&staged, file)
        .await
        .with_context(|| format!("cannot replace {}", file.display()))
}

/// Writes a file and waits for its data to reach the disk.
///
/// A rename can reach the disk before the data of the target file,
/// and a power loss between the two would leave an empty file where
/// the old one was.
async fn write_synced(file: &Path, text: &str) -> std::io::Result<()> {
    let mut staged = tokio::fs::File::create(file).await?;
    staged.write_all(text.as_bytes()).await?;
    staged.sync_all().await
}
