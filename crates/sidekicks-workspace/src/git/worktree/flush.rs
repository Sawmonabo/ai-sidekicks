//! Flushing what a put-back wrote to disk, files and folders together, one per processor at a time,
//! so it survives a power loss.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{DirectoryIdentity, EntryIdentity, flush_folder};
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

/// The post-Git selection to flush. Keep only the root open across the walk.
pub(super) enum DiskWrite {
    /// A regular file in the worktree record.
    File(Arc<CopyRoot>, EntryIdentity),
    /// A listed directory in the landed tree or the record.
    Folder(Arc<CopyRoot>, DirectoryIdentity),
    /// A directory where the operation added a name outside those roots.
    Parent,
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
            Self::Parent => flush_folder(path),
        }
    }
}

/// Flushes every selected entry, deduplicating additional parents, at most one per
/// processor at a time. Every flush settles before a failure is returned: the one failure, or every
/// one named "flushing to disk".
pub(super) async fn flush_to_disk(
    entries: impl IntoIterator<Item = (PathBuf, DiskWrite)>,
    parents: impl IntoIterator<Item = PathBuf>,
) -> Result<(), SettleFailures<DiskFlushError>> {
    let mut seen = HashSet::new();
    let flushes = entries
        .into_iter()
        .chain(parents.into_iter().map(|path| (path, DiskWrite::Parent)))
        .filter(|(path, write)| seen.insert(path.clone()) || !matches!(write, DiskWrite::Parent))
        .collect::<Vec<_>>();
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
