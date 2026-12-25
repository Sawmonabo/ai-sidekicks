//! The kept directory and the original, published tree and Git record it belongs to.
//! Validate the row id and file-system identities before using any of these names for cleanup.

use std::fs;
use std::io::{self, Read as _};
use std::path::Path;

use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{
    EntryIdentity, LeftoverSweep, RegularFileOpen, atomic_write_target_of, create_file_atomically,
    entry_identity, open_regular_file, remove_regular_file, remove_tree, rename_without_replacing,
};
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{
    KEPT_LFS_ENTRY, KEPT_OBJECTS_ENTRY, KEPT_RECORD_ENTRY, KEPT_REF_STORE_ENTRY,
    KEPT_TREE_DELETING_ENTRY, KEPT_TREE_ENTRY,
};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::leftover_name::{LeftoverKind, is_leftover_name};

const COPY_IDENTITY: &str = "copy-identity";

/// What may be removed on behalf of a kept row.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy)]
pub(crate) enum KeptDeletion {
    /// Only a folder identified before cleanup, with no published tree. Without a claim
    /// only the row and its pins can go, even if a folder now stands at that name.
    Pending(Option<EntryIdentity>),
    /// An explicit deletion or the cleanup of a finished put-back.
    Listed,
}

fn changed() -> io::Error {
    io::Error::other("the saved worktree no longer owns its folder")
}

/// Returns the identity of a real directory. Blocks and fails on links and other entries.
pub(super) fn folder_identity(path: &Path) -> io::Result<EntryIdentity> {
    let entry = entry_identity(path)?;
    if !entry.is_folder {
        return Err(io::Error::other(
            "a worktree folder is missing or was replaced",
        ));
    }
    Ok(entry.identity)
}

/// The row supplies the names. These identities distinguish an interrupted move from an
/// unrelated folder that later took one of those names, even if only a partial tree remains.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CopyIdentity {
    id: RemovedWorktreeId,
    /// The exclusively claimed directory.
    pub(super) folder: EntryIdentity,
    /// The original checkout, or the copy that reclaimed its slot during rollback.
    pub(super) original: EntryIdentity,
    /// The tree in the kept folder.
    pub(super) copy: EntryIdentity,
    /// Git's record at the time of capture.
    pub(super) record: EntryIdentity,
}

impl CopyIdentity {
    /// Creates the kept directory exclusively before saving any state in it. Fails on a
    /// pre-existing claim, a redirected parent, or a failed write of the identity.
    pub(super) async fn claim(
        kept: &Path,
        id: RemovedWorktreeId,
        original: EntryIdentity,
        record: EntryIdentity,
    ) -> io::Result<Self> {
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let parent = kept.parent().ok_or_else(changed)?;
                match fs::create_dir(parent) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error);
                    }
                    _ => {}
                }
                folder_identity(parent)?;
                fs::create_dir(&kept)?;
                let claim = Self {
                    id,
                    folder: folder_identity(&kept)?,
                    original,
                    copy: original,
                    record,
                };
                let bytes = serde_json::to_vec(&claim).map_err(io::Error::other)?;
                let write = create_file_atomically(
                    &kept.join(COPY_IDENTITY),
                    &bytes,
                    0o600,
                    LeftoverSweep::Unswept,
                );
                if let Err(error) = write {
                    if folder_identity(&kept)? == claim.folder {
                        fs::remove_dir(&kept)?;
                    }
                    return Err(io::Error::other(error));
                }
                Ok(claim)
            })
            .await,
        )
    }

    /// Records the staged tree's separate identity before a cross-volume publication.
    /// Blocks and fails on a changed claim or if the update cannot be made durable.
    pub(super) fn with_copy(mut self, staged: &Path) -> io::Result<Self> {
        let kept = staged.parent().ok_or_else(changed)?;
        let old = self;
        self.copy = folder_identity(staged)?;
        self.update(kept, old)?;
        Ok(self)
    }

    /// Replaces the current claim after verifying its old value. Blocks and fails on a race.
    pub(super) fn update(self, kept: &Path, old: Self) -> io::Result<()> {
        if Self::read(kept, self.id)? != old {
            return Err(changed());
        }
        let bytes = serde_json::to_vec(&self).map_err(io::Error::other)?;
        write_and_flush(&kept.join(COPY_IDENTITY), &bytes, 0o600).map_err(io::Error::other)
    }

    /// Reads a bounded claim, refusing a foreign id or a changed folder. Blocks on its file.
    pub(super) fn read(kept: &Path, id: RemovedWorktreeId) -> io::Result<Self> {
        let folder = folder_identity(kept)?;
        let RegularFileOpen::Opened(file) = open_regular_file(kept, Path::new(COPY_IDENTITY))?
        else {
            return Err(changed());
        };
        // The fixed-width file identities fit in a few hundred decimal characters.
        let mut bytes = Vec::new();
        file.take(1025).read_to_end(&mut bytes)?;
        let expected: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if bytes.len() > 1024 || expected.id != id || expected.folder != folder {
            return Err(changed());
        }
        Ok(expected)
    }

    /// Reads the claim on restart. A shutdown before its publication or after its removal
    /// authorizes no folder cleanup. Fails if a published claim does not match its directory.
    pub(super) async fn recover(kept: &Path, id: RemovedWorktreeId) -> io::Result<Option<Self>> {
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                if entry_identity(&kept.join(COPY_IDENTITY))
                    .none_if_missing()?
                    .is_none()
                {
                    return Ok(None);
                }
                Self::read(&kept, id).map(Some)
            })
            .await,
        )
    }

    /// Verifies both folders and the record. Blocks and fails if any identity changed.
    pub(super) fn require(self, kept: &Path, original: &Path, record: &Path) -> io::Result<()> {
        self.require_copy(kept, &kept.join(KEPT_TREE_ENTRY), record)?;
        if self.original != folder_identity(original)? {
            return Err(changed());
        }
        Ok(())
    }

    /// Checks that the claimed tree, folder and record still agree with the saved identities.
    /// Blocks and fails if any was replaced or is unreadable.
    pub(super) fn require_copy(self, kept: &Path, tree: &Path, record: &Path) -> io::Result<()> {
        if Self::read(kept, self.id)? != self
            || self.copy != folder_identity(tree)?
            || self.record != folder_identity(record)?
        {
            return Err(changed());
        }
        Ok(())
    }
}

impl KeptDeletion {
    /// Takes the listed tree off its public name before deleting any part of it. A pending
    /// discard cannot authorize this move. Fails on a foreign or changed claim.
    pub(super) async fn begin(
        self,
        kept: &Path,
        id: RemovedWorktreeId,
    ) -> io::Result<Option<CopyIdentity>> {
        if matches!(self, Self::Pending(None)) {
            return Ok(None);
        }
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                if entry_identity(&kept).none_if_missing()?.is_none() {
                    return Ok(None);
                }
                let tree = kept.join(KEPT_TREE_ENTRY);
                let deleting = kept.join(KEPT_TREE_DELETING_ENTRY);
                let published = entry_identity(&tree).none_if_missing()?;
                let removing = entry_identity(&deleting).none_if_missing()?;
                if matches!(self, Self::Listed)
                    && published.is_none()
                    && removing.is_none()
                    && entry_identity(&kept.join(COPY_IDENTITY))
                        .none_if_missing()?
                        .is_none()
                {
                    return Ok(None);
                }
                let claim = CopyIdentity::read(&kept, id)?;
                if let Self::Pending(expected) = self
                    && (expected != Some(claim.folder) || published.is_some() || removing.is_some())
                {
                    return Err(changed());
                }
                if let Some(entry) = published {
                    if !entry.is_folder || entry.identity != claim.copy {
                        return Err(changed());
                    }
                    rename_without_replacing(&tree, &deleting)?;
                    if folder_identity(&deleting)? != claim.copy {
                        return Err(changed());
                    }
                }
                if removing.is_some_and(|entry| !entry.is_folder || entry.identity != claim.copy) {
                    return Err(changed());
                }
                Ok(Some(claim))
            })
            .await,
        )
    }
}

impl CopyIdentity {
    /// Removes only entries in the claimed folder. The claim goes last so an interrupted
    /// deletion can be retried without trusting a folder name alone.
    pub(super) async fn remove(self, kept: &Path) -> io::Result<()> {
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                if Self::read(&kept, self.id)? != self {
                    return Err(changed());
                }
                for entry in fs::read_dir(&kept)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    if name == COPY_IDENTITY {
                        continue;
                    }
                    let is_owned =
                        matches!(
                            name.to_str(),
                            Some(
                                KEPT_RECORD_ENTRY
                                    | KEPT_REF_STORE_ENTRY
                                    | KEPT_LFS_ENTRY
                                    | KEPT_OBJECTS_ENTRY
                                    | KEPT_TREE_DELETING_ENTRY
                            )
                        ) || is_leftover_name(&name, Some(KEPT_TREE_ENTRY), LeftoverKind::Copying)
                            || name.to_str().and_then(atomic_write_target_of)
                                == Some(COPY_IDENTITY);
                    if !is_owned
                        || folder_identity(&kept)? != self.folder
                        || (name == KEPT_TREE_DELETING_ENTRY
                            && folder_identity(&entry.path())? != self.copy)
                    {
                        return Err(changed());
                    }
                    remove_tree(&entry.path())?;
                }
                if Self::read(&kept, self.id)? != self {
                    return Err(changed());
                }
                remove_regular_file(&kept, Path::new(COPY_IDENTITY))?;
                fs::remove_dir(&kept)
            })
            .await,
        )
    }
}
