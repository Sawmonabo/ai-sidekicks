//! Write every export file through the directory that created it. A renamed
//! folder, extra link or occupied name must never redirect or replace output.

use std::fs::File;
use std::io::{self, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{HeldFolder, check_private_run_folder};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::mutex_lock::lock;

use super::ExportError;

/// A newly created private folder in the selected export. The shared byte
/// count includes only the files published by this job.
#[derive(Clone)]
pub(super) struct ExportFolder {
    /// Original name, checked against the creating handle before publication.
    pub(super) path: PathBuf,
    /// Retain the directory even if the user renames or replaces it.
    pub(super) held: Arc<HeldFolder>,
    bytes: Arc<Mutex<SafeInt<0>>>,
}

impl ExportFolder {
    /// Make the selected folder under the original parent, refusing an existing entry.
    pub(super) fn create(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|_| path.is_absolute())
            .ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let held = HeldFolder::open(parent)?.create_held_private_child(parent, name)?;
        let folder = Self {
            path: path.to_owned(),
            held: Arc::new(held),
            bytes: Arc::new(Mutex::new(SafeInt::from_usize(0))),
        };
        if let Err(error) = folder.verify() {
            let failures = folder.held.remove_empty(path).err().into_iter().collect();
            return Err(
                CleanupFailures::new(error, failures, "creating the export folder").into_io_error(),
            );
        }
        Ok(folder)
    }

    /// Require the same private directory at its original name.
    pub(super) fn verify(&self) -> io::Result<()> {
        self.held.require_named_entry(&self.path)?;
        check_private_run_folder(&self.path).map_err(io::Error::other)?;
        self.held.require_named_entry(&self.path)
    }

    /// Make exactly one subordinate directory and retain its creation handle.
    pub(super) fn child(&self, name: &str) -> io::Result<Self> {
        self.verify()?;
        let held = self
            .held
            .create_held_private_child(&self.path, name.as_ref())?;
        let folder = Self {
            path: self.path.join(name),
            held: Arc::new(held),
            bytes: Arc::clone(&self.bytes),
        };
        folder.verify()?;
        Ok(folder)
    }

    /// Publish a completed file at a fresh name. Discard an incomplete write
    /// by handle, leaving any replacement at either name intact.
    pub(super) fn write(
        &self,
        name: &Path,
        write: impl FnOnce(&mut BufWriter<&File>) -> Result<(), ExportError>,
    ) -> Result<(), ExportError> {
        self.verify()?;
        let mut stage = self
            .held
            .stage_private_record(&self.path.join(".export"), &[])?;
        let mut writer = BufWriter::new(stage.file());
        write(&mut writer)?;
        writer.flush()?;
        drop(writer);
        stage.file().sync_all()?;
        let size = stage.file().metadata()?.len();
        stage.publish_new_while(name, || self.verify())?;
        stage.verify()?;
        stage.keep();
        let mut total = lock(&self.bytes);
        *total = total
            .get()
            .checked_add(size)
            .and_then(SafeInt::new)
            .ok_or_else(|| io::Error::other("The export is too large to measure."))?;
        Ok(())
    }

    /// Publish a serialized library document using the same checks as other files.
    pub(super) fn document(&self, name: &Path, bytes: &[u8]) -> io::Result<()> {
        self.write(name, |file| Ok(file.write_all(bytes)?))
            .map_err(io::Error::other)
    }

    /// Total bytes of the published files, excluding any private marker.
    pub(super) fn bytes(&self) -> SafeInt<0> {
        *lock(&self.bytes)
    }
}
