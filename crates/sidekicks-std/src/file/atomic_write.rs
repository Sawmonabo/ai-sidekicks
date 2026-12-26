//! Replaces a file so that a crash at any moment leaves the old contents or the new, never half of
//! either and never neither: the platform's crash-safe replace writes and renames it, and then the
//! folder itself is flushed where the system can flush one, since until then the rename lives only
//! in memory and a power loss can undo it.
//! [`remove_file_durably`] removes a file with the same folder flush, so no power loss brings it
//! back.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{
    ConditionalWrite, HeldFolder, LeftoverSweep, RegularFileChange, open_file_identity,
};
use tokio::task::JoinError;

use super::bounded_read::FileSnapshot;
use crate::cleanup_failures::CleanupFailures;
use crate::missing_entry::{MissingEntry as _, is_missing_entry};

/// Why a crash-safe write failed.
#[derive(Debug, thiserror::Error)]
pub enum AtomicWriteError {
    /// Making, writing, flushing or renaming the temporary file failed, so the target keeps its
    /// old contents; the temporary file's removal failure, if any, rides beside it.
    #[error("writing {} failed", path.display())]
    Write {
        /// The file written.
        path: PathBuf,
        /// The file system's failure, with any failure to remove the temporary file.
        #[source]
        failure: CleanupFailures<io::Error>,
    },
    /// The rename landed, but the folder flush or confirmation of the published file failed.
    #[error("{} was written, but its durable publication could not be confirmed", path.display())]
    FlushFolder {
        /// The file written.
        path: PathBuf,
        /// The flush or confirmation failure.
        #[source]
        failure: io::Error,
    },
    /// The blocking task that wrote the file ended before it finished.
    #[error("the write of {} ended before it finished", path.display())]
    Interrupted {
        /// The file written.
        path: PathBuf,
        /// Why the task ended.
        #[source]
        failure: JoinError,
    },
}

/// Why a durable removal failed; the file may be gone, but a power loss could still bring it back.
#[derive(Debug, thiserror::Error)]
pub enum DurableRemoveError {
    /// The file system refused the removal or the flush of the file's folder.
    #[error("removing {} or flushing its folder failed", path.display())]
    Remove {
        /// The file removed.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
    /// The blocking task that removed the file ended before it finished.
    #[error("the removal of {} ended before it finished", path.display())]
    Interrupted {
        /// The file removed.
        path: PathBuf,
        /// Why the task ended.
        #[source]
        failure: JoinError,
    },
}

/// Removes `file_path`, then flushes its folder, so the removal survives a power loss; a file
/// already gone counts as removed. `file_path` is absolute. Fails with [`DurableRemoveError`].
pub async fn remove_file_durably(file_path: &Path) -> Result<(), DurableRemoveError> {
    let target = file_path.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        std::fs::remove_file(&target).none_if_missing()?;
        let folder = target
            .parent()
            .expect("a path ending in a file name has the folder before it");
        sidekicks_platforms::flush_folder(folder)
    })
    .await;
    match removed {
        Ok(removed) => removed.map_err(|failure| DurableRemoveError::Remove {
            path: file_path.to_path_buf(),
            failure,
        }),
        Err(failure) => Err(DurableRemoveError::Interrupted {
            path: file_path.to_path_buf(),
            failure,
        }),
    }
}

/// Replaces `file_path` with `contents`, a new file made with `mode` less the umask (unused on
/// Windows), durably and all at once. `file_path` is absolute and its folder must exist. A failure
/// before the rename removes the temporary file `<name>.<random>.tmp` and leaves the old file in
/// place. `contents` is moved to the write and dropped there, so a buffer that wipes itself on drop
/// leaves no copy behind.
pub async fn write_file_atomically(
    file_path: &Path,
    contents: impl AsRef<[u8]> + Send + 'static,
    mode: u32,
) -> Result<(), AtomicWriteError> {
    let target = file_path.to_path_buf();
    match tokio::task::spawn_blocking(move || write_and_flush(&target, contents.as_ref(), mode))
        .await
    {
        Ok(written) => written,
        Err(failure) => Err(AtomicWriteError::Interrupted {
            path: file_path.to_path_buf(),
            failure,
        }),
    }
}

/// Replaces the file `file_path` reaches, through any link to it, with `contents` as
/// [`write_file_atomically`] does, the new file taking that file's mode less the umask, so a
/// person's own file keeps its link and its mode; a file not there yet is made with
/// `new_file_mode`. Fails as [`write_file_atomically`] does, a failed resolve or mode read included
/// as [`AtomicWriteError::Write`].
pub async fn rewrite_file_in_place(
    file_path: &Path,
    contents: impl AsRef<[u8]> + Send + 'static,
    new_file_mode: u32,
) -> Result<(), AtomicWriteError> {
    let path = file_path.to_path_buf();
    match tokio::task::spawn_blocking(move || {
        let resolved = sidekicks_platforms::real_path(&path).and_then(|target| {
            let mode = sidekicks_platforms::file_mode(&target)?;
            Ok((target, mode))
        });
        let (target, mode) = match resolved {
            Ok(resolved) => resolved,
            Err(failure) if is_missing_entry(&failure) => (path, new_file_mode),
            Err(failure) => {
                return Err(AtomicWriteError::Write {
                    path,
                    failure: CleanupFailures::new(failure, Vec::new(), "reading the file's mode"),
                });
            }
        };
        write_and_flush(&target, contents.as_ref(), mode)
    })
    .await
    {
        Ok(written) => written,
        Err(failure) => Err(AtomicWriteError::Interrupted {
            path: file_path.to_path_buf(),
            failure,
        }),
    }
}

/// Replaces `file_path` with `contents` as [`write_file_atomically`] does, unless it already holds
/// exactly them with exactly `mode`, so a reader that has the file open never meets a rewrite it
/// did not need. A file that cannot be read, and a link, are replaced. Fails as
/// [`write_file_atomically`] does.
pub async fn write_file_atomically_if_changed(
    file_path: &Path,
    contents: &'static [u8],
    mode: u32,
) -> Result<(), AtomicWriteError> {
    let target = file_path.to_path_buf();
    match tokio::task::spawn_blocking(move || write_and_flush_if_changed(&target, contents, mode))
        .await
    {
        Ok(written) => written,
        Err(failure) => Err(AtomicWriteError::Interrupted {
            path: file_path.to_path_buf(),
            failure,
        }),
    }
}

/// Replaces `target` with `contents` as [`write_and_flush`] does, unless a file, never a link,
/// already stands there holding exactly them with exactly `mode`. A file that cannot be read is
/// replaced. Blocks; fails as [`write_and_flush`] does.
pub fn write_and_flush_if_changed(
    target: &Path,
    contents: &[u8],
    mode: u32,
) -> Result<(), AtomicWriteError> {
    let is_held = std::fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_file())
        && std::fs::read(target).is_ok_and(|held| held == contents)
        && matches!(sidekicks_platforms::has_file_mode(target, mode), Ok(true));
    if is_held {
        return Ok(());
    }
    write_and_flush(target, contents, mode)
}

/// Replaces `target` with `contents` as [`write_file_atomically`] does, on the calling thread: the
/// file replaced, then its folder flushed. Fails as [`write_file_atomically`] does, never with
/// [`AtomicWriteError::Interrupted`].
pub fn write_and_flush(target: &Path, contents: &[u8], mode: u32) -> Result<(), AtomicWriteError> {
    // No sweep of leftovers runs in the folders these writes go to, the person's own among them.
    sidekicks_platforms::replace_file_atomically(target, contents, mode, LeftoverSweep::Unswept)
        .map_err(|error| write_failure(target, error))?;
    flush_folder_of(target)
}

/// Create or replace through a locked temporary in the selected parent.
/// Return the published handle or none on a skip. Report a failed directory flush.
pub fn write_and_flush_swept(
    parent: &HeldFolder,
    target: &Path,
    contents: &[u8],
    mode: u32,
    check: impl FnOnce() -> io::Result<RegularFileChange>,
) -> Result<Option<File>, AtomicWriteError> {
    let written = parent
        .write_swept_file_while(target, contents, mode, check)
        .map_err(|error| write_failure(target, error))?;
    if written.is_some() {
        let folder = target.parent().expect("the published file has a parent");
        parent
            .flush(folder)
            .map_err(|failure| AtomicWriteError::FlushFolder {
                path: target.to_path_buf(),
                failure,
            })?;
    }
    Ok(written)
}

/// Creates or replaces `target` while `is_current` still holds just before publication.
/// Check cancellation and any deadline after the final filesystem checks.
/// Returns the confirmed file, or `None` when a writer wins or the check refuses. A failed
/// parent flush or failed confirmation of the published file follows the rename.
pub fn write_and_flush_while(
    target: &Path,
    contents: &[u8],
    parent: &HeldFolder,
    publication: ConditionalWrite<'_>,
    is_current: impl FnOnce() -> io::Result<bool>,
    ready: impl FnOnce() -> bool,
) -> Result<Option<FileSnapshot>, AtomicWriteError> {
    let Some(identity) = sidekicks_platforms::write_file_atomically_while(
        target,
        contents,
        parent,
        publication,
        is_current,
        |_| ready(),
    )
    .map_err(|error| write_failure(target, error))?
    else {
        return Ok(None);
    };
    let confirm = || -> io::Result<FileSnapshot> {
        parent.flush(target.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let file = FileSnapshot::read_isolated(parent, target, contents.len())?
            .ok_or(io::ErrorKind::NotFound)?;
        if open_file_identity(file.file())? != identity || file.bytes != contents {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    };
    confirm()
        .map(Some)
        .map_err(|failure| AtomicWriteError::FlushFolder {
            path: target.to_path_buf(),
            failure,
        })
}

/// Attach a destination to the platform write failure, keeping any temporary cleanup error.
pub fn write_failure(
    target: &Path,
    error: sidekicks_platforms::AtomicWriteError,
) -> AtomicWriteError {
    AtomicWriteError::Write {
        path: target.to_path_buf(),
        failure: CleanupFailures::new(
            error.failure,
            error.removal_failure.into_iter().collect(),
            "writing the file",
        ),
    }
}

// Flushes the folder `target` was just renamed into, so a power loss cannot undo the rename.
fn flush_folder_of(target: &Path) -> Result<(), AtomicWriteError> {
    let folder = target
        .parent()
        .expect("a path ending in a file name has the folder before it");
    sidekicks_platforms::flush_folder(folder).map_err(|failure| AtomicWriteError::FlushFolder {
        path: target.to_path_buf(),
        failure,
    })
}

#[cfg(test)]
mod tests {
    use sidekicks_platforms::{has_file_mode, make_file_link};

    use super::{rewrite_file_in_place, write_file_atomically, write_file_atomically_if_changed};

    #[tokio::test]
    async fn a_write_can_tighten_a_files_mode_and_a_rewrite_keeps_it() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let kept = folder.path().join("kept.json");
        write_file_atomically(&kept, b"{}", 0o644)
            .await
            .expect("the file is written");

        write_file_atomically_if_changed(&kept, b"{}", 0o600)
            .await
            .expect("the file is checked");
        assert!(has_file_mode(&kept, 0o600).expect("the file's mode reads"));

        rewrite_file_in_place(&kept, b"{\"a\":1}", 0o644)
            .await
            .expect("the file is rewritten");
        let made = folder.path().join("made.json");
        rewrite_file_in_place(&made, b"{}", 0o640)
            .await
            .expect("the new file is written");

        assert_eq!(std::fs::read(&kept).expect("the file reads"), b"{\"a\":1}");
        assert!(has_file_mode(&kept, 0o600).expect("the file's mode reads"));
        assert!(has_file_mode(&made, 0o640).expect("the new file's mode reads"));
    }

    // Fails when the rewrite replaces the link with a file of its own, so a settings file linked
    // into the person's dotfiles stops following them.
    #[tokio::test]
    async fn a_rewrite_through_a_link_writes_its_target_and_keeps_the_link() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let target = folder.path().join("dotfiles.json");
        write_file_atomically(&target, b"{}", 0o600)
            .await
            .expect("the target is written");
        let link = folder.path().join("settings.json");
        make_file_link(&target, &link).expect("the link is made");

        rewrite_file_in_place(&link, b"{\"a\":1}", 0o644)
            .await
            .expect("the file is rewritten through its link");

        let link_metadata = std::fs::symlink_metadata(&link).expect("the link reads");
        assert!(link_metadata.file_type().is_symlink());
        assert_eq!(
            std::fs::read(&target).expect("the target reads"),
            b"{\"a\":1}"
        );
    }
}
