//! Flushing what a put-back wrote to disk, files and folders together, one per processor at a time,
//! so it survives a power loss.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{DirectoryIdentity, EntryIdentity, HeldFolder};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::processor_bound::map_with_processor_bound;
use sidekicks_std::settle_all::SettleFailures;
use tokio::task::JoinError;

/// Why one flush to disk failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DiskFlushError {
    /// The system's flush of the entry at `path` failed.
    #[error("flushing {} to disk failed", path.display())]
    Flush {
        /// The file or folder flushed.
        path: PathBuf,
        /// The flush's own failure.
        #[source]
        failure: io::Error,
    },
    /// The blocking task that flushed the entry at `path` ended before it finished.
    #[error("the flush of {} ended before it finished", path.display())]
    Interrupted {
        /// The file or folder flushed.
        path: PathBuf,
        /// Why the task ended.
        #[source]
        failure: JoinError,
    },
}

/// Original parents selected while publishing the entries of one operation.
/// A shared shard keeps its first selection even when several files reach it.
#[derive(Debug, Default)]
pub(in crate::git) struct FolderWrites(HashMap<PathBuf, (Arc<CopyRoot>, DirectoryIdentity)>);

impl FolderWrites {
    /// Select the closest existing ancestor of a configured store.
    /// Fail on a redirected root or an unreadable entry.
    pub(in crate::git) fn existing_root(path: &Path) -> io::Result<Arc<CopyRoot>> {
        Self::existing_ancestor(path).map(|(_, root)| root)
    }

    /// Keep the original boundary for a retry after some parents have been created.
    pub(in crate::git) fn existing_ancestor(path: &Path) -> io::Result<(&Path, Arc<CopyRoot>)> {
        for folder in path.ancestors() {
            if let Some(root) = CopyRoot::open_if_present(folder)? {
                return Ok((folder, Arc::new(root)));
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    /// Remember the original parent, refusing a later substitution.
    fn remember(&mut self, root: &Arc<CopyRoot>, path: &Path, held: &HeldFolder) -> io::Result<()> {
        let (_, identity) = self
            .0
            .entry(path.to_owned())
            .or_insert((Arc::clone(root), DirectoryIdentity::read(path)?));
        held.require_identity(path, *identity)
    }

    /// Make any missing parents outermost first, through the selected root.
    /// Keep both ends of each new directory entry for the final flush.
    pub(in crate::git) fn ensure(&mut self, root: &Arc<CopyRoot>, folder: &Path) -> io::Result<()> {
        self.ensure_recording(root, folder, |_, _| {})
    }

    /// Include existing ancestors in the flush. An interrupted attempt may
    /// already have created every folder without flushing its parent.
    pub(in crate::git) fn ensure_chain(
        &mut self,
        root: &Arc<CopyRoot>,
        boundary: &Path,
        folder: &Path,
    ) -> io::Result<()> {
        self.ensure(root, folder)?;
        for path in folder.ancestors() {
            if !path.starts_with(boundary) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if !self.0.contains_key(path) {
                self.remember(root, path, &root.folder(path)?)?;
            }
            if path == boundary {
                return Ok(());
            }
        }
        Err(io::ErrorKind::InvalidInput.into())
    }

    /// Report only directories created by this operation, excluding concurrent creations.
    pub(in crate::git) fn ensure_recording(
        &mut self,
        root: &Arc<CopyRoot>,
        folder: &Path,
        mut created: impl FnMut(&Path, DirectoryIdentity),
    ) -> io::Result<()> {
        let mut missing = Vec::new();
        let mut path = folder;
        let mut held = loop {
            if let Some(held) = root.folder_if_present(path)? {
                break held;
            }
            missing.push(path);
            path = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        };
        self.remember(root, path, &held)?;
        for next in missing.into_iter().rev() {
            let name = next.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            held = match held.create_held_child(path, name) {
                Ok(child) => {
                    let id = DirectoryIdentity::read(next)?;
                    child.require_identity(next, id)?;
                    created(next, id);
                    child
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => root.folder(next)?,
                Err(error) => return Err(error),
            };
            self.remember(root, next, &held)?;
            path = next;
        }
        Ok(())
    }

    /// The generation selected when the directory was first opened. Fail
    /// for an unselected folder or if the original name has since changed.
    pub(super) fn identity(&self, path: &Path) -> io::Result<DirectoryIdentity> {
        self.selected(path)?;
        Ok(self.0.get(path).ok_or(io::ErrorKind::InvalidInput)?.1)
    }

    /// Recheck a selected directory from its original root before using it.
    pub(in crate::git) fn selected(&self, path: &Path) -> io::Result<HeldFolder> {
        let (root, identity) = self.0.get(path).ok_or(io::ErrorKind::InvalidInput)?;
        let held = root.folder(path)?;
        held.require_identity(path, *identity)?;
        Ok(held)
    }

    /// Reject a displaced parent before registering the restored checkout.
    pub(in crate::git) fn check(&self) -> io::Result<()> {
        for path in self.0.keys() {
            self.selected(path)?;
        }
        Ok(())
    }

    /// Flush all selected parents from a blocking worker before committing the operation.
    pub(in crate::git) fn flush(&self) -> io::Result<()> {
        self.entries()
            .try_for_each(|(path, write)| write.flush(&path))
    }

    /// Every parent that names new files or directories.
    pub(super) fn entries(&self) -> impl Iterator<Item = (PathBuf, DiskWrite)> {
        self.0.iter().map(|(path, (root, identity))| {
            (path.clone(), DiskWrite::Folder(Arc::clone(root), *identity))
        })
    }
}

/// The post-Git selection to flush. Keep only the root open across the walk.
pub(super) enum DiskWrite {
    /// A regular file in the worktree record.
    File(Arc<CopyRoot>, EntryIdentity),
    /// A listed directory in the landed tree or the record.
    Folder(Arc<CopyRoot>, DirectoryIdentity),
}

impl DiskWrite {
    fn flush(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::File(root, identity) => {
                let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
                let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
                let held = root.folder(parent)?;
                held.flush_regular_file(parent, Path::new(name), *identity)?;
                root.folder(parent)?;
                held.require_named_entry(parent)
            }
            Self::Folder(root, identity) => {
                let held = root.folder(path)?;
                held.require_identity(path, *identity)?;
                held.flush(path)?;
                root.folder(path)?;
                held.require_named_entry(path)
            }
        }
    }
}

/// Flush every selection at most one per processor at a time. All flushes
/// settle before a failure is returned, including overlapping store roots.
pub(super) async fn flush_to_disk(
    entries: impl IntoIterator<Item = (PathBuf, DiskWrite)>,
) -> Result<(), SettleFailures<DiskFlushError>> {
    let flushes = entries.into_iter().collect::<Vec<_>>();
    map_with_processor_bound(flushes, "flushing to disk", |(path, write)| async move {
        let flushed_path = path.clone();
        match tokio::task::spawn_blocking(move || write.flush(&flushed_path)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(failure)) => Err(DiskFlushError::Flush { path, failure }),
            Err(failure) => Err(DiskFlushError::Interrupted { path, failure }),
        }
    })
    .await
    .map(drop)
}
