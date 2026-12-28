//! Retiring a captured Git record and its separate refs, under the repository's records hold.
//! Only the kept row's own folders can go. Check the live claims and the contents again
//! after an exclusive rename. A later pass recognizes an interrupted removal by identity,
//! including when some entries already went, and leaves a new occupant untouched.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{DOES_WATCH_OUTLIVE_TREE_MOVE, EntryIdentity, entry_identity};
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitError, GitRunner};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::claims::{KeptCopyClaims, KeptCopyClaimsReadError};
use crate::git::worktree::folder_names::read_folder_names;
use crate::git::worktree::kept_copy::folder_move::take_folder_name;
use crate::git::worktree::kept_copy::identity::{CopyIdentity, folder_identity};
use crate::git::worktree::kept_copy::original::{RecordLinks, VerifiedEntry, compare_entry};
use crate::git::worktree::kept_copy::saved_state::{RefStore, SavedStateError};
use crate::git::worktree::kept_copy::{
    FILE_WATCH_FOLDER, KEPT_RECORD_ENTRY, KEPT_REF_STORE_ENTRY, KEPT_TREE_ENTRY,
    omitted_record_name,
};
use crate::git::worktree::leftover_name::{LeftoverKind, is_leftover_name, leftover_name};
use crate::git::worktree::path_holds::PathHolds;
use crate::git::worktree::put_back::unmarked_names::remove_unmarked_names;
use crate::git::worktree::reads::{
    LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
    common_folder_of_record, own_worktree_record, read_record_git_file, read_record_named_by,
};
use crate::git::worktree::removed_store::kept_folder_for_tree;
use crate::git::worktree::removed_store::rows::RemovedWorktreeRow;
use crate::git::worktree::service::cleanup::{FileWatch, file_watch_stop_message};

/// What a stale record's removal reads before it removes anything: what live trees and put-backs
/// hold, and the names in use.
#[derive(Clone, Copy)]
pub(crate) struct StaleRecordTools<'a> {
    /// What live trees and put-backs hold, read when asked.
    pub(crate) claims: &'a KeptCopyClaims,
    /// The names in use, which a record set aside holds.
    pub(crate) names_in_use: &'a Arc<PathHolds>,
}

/// Why a stale record's removal stopped; what it set aside stays for the next look.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StaleRecordError {
    /// A pending cleanup must keep its saved tree for the next attempt.
    #[error("the worktree's Git record or a reserved name is still in use")]
    InUse,
    /// What live trees and put-backs hold could not be read.
    #[error(transparent)]
    Claims(#[from] KeptCopyClaimsReadError),
    /// A file or folder of the record could not be read, renamed or removed.
    #[error("{} could not be read, renamed or removed", path.display())]
    File {
        /// The entry.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// A path could not be resolved to compare it, or is no text the resolution reads.
    #[error("a record's path could not be resolved to compare it")]
    Resolve(#[source] io::Error),
    /// The system gave no random bytes for the record's name aside.
    #[error("the record's name aside could not be made")]
    LeftoverName(#[source] getrandom::Error),
    /// A watch that can outlive the move must stop before its record goes.
    #[error("{}", file_watch_stop_message(.0))]
    FileWatch(#[source] GitError),
    /// The repository's refs payload could not be read to remove the tree's refs there.
    #[error("the repository's refs payload could not be read")]
    RefStore(#[source] SavedStateError),
}

/// Turns a file operation's failure at `path` into the error that names the path.
pub(crate) fn at(path: &Path) -> impl FnOnce(io::Error) -> StaleRecordError {
    let path = path.to_path_buf();
    move |source| StaleRecordError::File { path, source }
}

/// The persisted paths for one completed discard.
#[derive(Clone, Copy)]
pub(crate) struct KeptRecord<'a> {
    /// The kept row's key.
    pub(crate) id: RemovedWorktreeId,
    /// Its claimed directory.
    pub(crate) kept: &'a Path,
    /// The record named by Git during capture.
    pub(crate) record: &'a Path,
    /// The checkout slot named by that record.
    pub(crate) original: &'a Path,
}

impl<'a> From<&'a RemovedWorktreeRow> for KeptRecord<'a> {
    fn from(row: &'a RemovedWorktreeRow) -> Self {
        Self {
            id: row.removed_worktree_id,
            kept: Path::new(row.kept_path.as_str()),
            record: Path::new(row.record_folder.as_str()),
            original: Path::new(row.original_path.as_str()),
        }
    }
}

fn changed() -> io::Error {
    io::Error::other("the captured Git record or its refs changed")
}

/// Only this attempt's successful removal can free a branch seen in the same pass.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordRetirement {
    /// The captured record was removed.
    Removed,
    /// No further cleanup was needed.
    Settled,
    /// Another tree owns a name. It stays in place even if the person deletes the copy.
    Retained,
    /// A competing operation or interrupted cleanup requires a later look.
    Deferred,
}

impl RecordRetirement {
    /// Fails while a later pass still needs the saved tree to finish an interrupted
    /// cleanup. A name now belonging to a different checkout may stay in place.
    pub(crate) fn require_settled(self) -> Result<Self, StaleRecordError> {
        match self {
            Self::Deferred => Err(StaleRecordError::InUse),
            Self::Removed | Self::Settled | Self::Retained => Ok(self),
        }
    }
}

/// Checks a completed discard and removes the record and payload only while they still
/// belong to it. Returns the status of this attempt. Fails on a read, a changed
/// capture or a failed removal. The caller holds this row and its repository throughout.
pub(crate) async fn remove_stale_record_and_refs(
    tools: StaleRecordTools<'_>,
    git: &GitRunner,
    place: Option<&Place>,
    target: KeptRecord<'_>,
    records_hold: &KeyHold<'static, PathBuf>,
    clear_names: bool,
) -> Result<RecordRetirement, StaleRecordError> {
    let KeptRecord {
        id,
        kept,
        record,
        original,
    } = target;
    let (Some(common), Some(records), Some(name)) = (
        common_folder_of_record(record),
        record.parent(),
        record.file_name().and_then(OsStr::to_str),
    ) else {
        return Err(at(record)(changed()));
    };
    if !record.is_absolute()
        || &resolve_real_location(common).await.map_err(at(common))? != records_hold.key()
        || records.file_name() != Some(OsStr::new(LINKED_RECORDS_FOLDER_NAME))
        || !original.is_absolute()
        || original.file_name().is_none()
        || kept != kept_folder_for_tree(original, place, &id)
    {
        return Err(at(record)(changed()));
    }
    let Some(copy) = CopyIdentity::recover(kept, id).await.map_err(at(kept))? else {
        // Deletion can have finished on disk before its row was cleared.
        return Ok(RecordRetirement::Settled);
    };
    let status = if copy.retired || !exists(&kept.join(KEPT_TREE_ENTRY)).await? {
        RecordRetirement::Settled
    } else {
        retire_record(tools, git, place, target, Arc::new(copy), common, name).await?
    };
    if clear_names && !Box::pin(remove_unmarked_names(tools, target, records_hold)).await? {
        return Ok(RecordRetirement::Deferred);
    }
    Ok(status)
}

async fn retire_record(
    tools: StaleRecordTools<'_>,
    git: &GitRunner,
    place: Option<&Place>,
    target: KeptRecord<'_>,
    copy: Arc<CopyIdentity>,
    common: &Path,
    name: &str,
) -> Result<RecordRetirement, StaleRecordError> {
    let KeptRecord {
        kept,
        record,
        original,
        ..
    } = target;
    let guard = Claims {
        tools,
        record,
        original,
    };
    let captured = CapturedFolder {
        name: record.to_path_buf(),
        saved: kept.join(KEPT_RECORD_ENTRY),
        copy: Arc::clone(&copy),
        identity: copy.record,
        links: Some(copy.links),
    };
    let obstruction = guard.obstruction(record).await?;
    if obstruction == Some(RecordRetirement::Deferred) {
        return Ok(RecordRetirement::Deferred);
    }
    // Locate and check the captured payload before the record can disappear. A new
    // repository setting must never silently turn a changed payload into a missing one.
    let payload = if let Some(identity) = copy.refs {
        let settings = RefStore::read(git, place, common)
            .await
            .map_err(StaleRecordError::RefStore)?;
        let payload = settings.payload.ok_or_else(|| at(record)(changed()))?;
        let refs = CapturedFolder {
            name: payload.tree_refs_folder(name),
            saved: kept.join(KEPT_REF_STORE_ENTRY),
            copy: Arc::clone(&copy),
            identity: identity.folder.identity,
            links: None,
        };
        let parent = refs
            .name
            .parent()
            .ok_or_else(|| at(record)(changed()))?
            .to_path_buf();
        let current = joined(tokio::task::spawn_blocking(move || folder_identity(&parent)).await)
            .map_err(at(&refs.name))?;
        if current != identity.parent {
            return Err(at(&refs.name)(changed()));
        }
        Some(refs)
    } else {
        None
    };
    let fresh = captured.owns(record).await?;
    // Git keeps the record's identity on worktree move. A reciprocal pointer
    // now at the new checkout is an owner's claim, even after its old slot is free.
    let moved = if fresh && let Some(pointer) = read_named_git_file(record).await? {
        pointer.file_name() == Some(OsStr::new(GIT_ENTRY_NAME))
            && !is_same_git_file(Some(&pointer), Some(&original.join(GIT_ENTRY_NAME))).await?
            && own_worktree_record(&pointer, common)
                .await
                .map_err(at(&pointer))?
                == Some(resolve_real_path(record).await.map_err(at(record))?)
    } else {
        false
    };
    if obstruction.is_some() || moved || (!fresh && exists(record).await?) {
        return replacement_status(&captured, payload.as_ref()).await;
    }
    if fresh {
        if !captured.can_remove(guard, record).await? {
            return Ok(RecordRetirement::Deferred);
        }
        copy.check_move(kept, original, record)
            .await
            .map_err(at(record))?;
        // The same step runs after a crash and on the distribution that owns the
        // watcher. A failed stop leaves the record intact for another pass.
        if DOES_WATCH_OUTLIVE_TREE_MOVE
            && let Some(watch) = FileWatch::for_git(git, place)
                .await
                .map_err(StaleRecordError::FileWatch)?
        {
            if !captured.can_remove(guard, record).await? {
                return Ok(RecordRetirement::Deferred);
            }
            let kept_path = kept.to_path_buf();
            let live = record.to_path_buf();
            let copy = Arc::clone(&copy);
            joined(
                tokio::task::spawn_blocking(move || {
                    copy.require_captured_record(&kept_path, &live)
                })
                .await,
            )
            .map_err(at(record))?;
            watch
                .stop(&kept.join(KEPT_TREE_ENTRY), record)
                .await
                .map_err(StaleRecordError::FileWatch)?;
        }
    } else {
        let folder = kept.to_path_buf();
        let copy = Arc::clone(&copy);
        joined(tokio::task::spawn_blocking(move || copy.require_captured_tree(&folder)).await)
            .map_err(at(kept))?;
    }
    let refs = if let Some(refs) = payload {
        let present = refs.owns(&refs.name).await?;
        if present {
            refs.compare(&refs.name, true).await?;
        } else if exists(&refs.name).await? {
            return replacement_status(&captured, Some(&refs)).await;
        } else if fresh {
            return Ok(RecordRetirement::Deferred);
        }
        Some((refs, present))
    } else {
        None
    };
    let removed = captured.remove(guard, fresh).await?;
    if guard.obstruction(record).await?.is_some() || exists(record).await? {
        return Ok(RecordRetirement::Deferred);
    }
    if let Some((refs, present)) = refs {
        let path = refs.name.clone();
        refs.remove(guard, present).await?;
        if exists(&path).await? || exists(record).await? {
            return Ok(RecordRetirement::Deferred);
        }
    }
    Arc::unwrap_or_clone(copy)
        .finish_retirement(kept)
        .await
        .map_err(at(kept))?;
    Ok(if removed {
        RecordRetirement::Removed
    } else {
        RecordRetirement::Settled
    })
}

// A replacement can arrive during either removal, including after the record went
// while the refs are under their private name. Keep the proof until both are settled.
async fn replacement_status(
    record: &CapturedFolder,
    refs: Option<&CapturedFolder>,
) -> Result<RecordRetirement, StaleRecordError> {
    if record.interrupted().await?.is_some() {
        return Ok(RecordRetirement::Deferred);
    }
    if let Some(refs) = refs
        && refs.interrupted().await?.is_some()
    {
        return Ok(RecordRetirement::Deferred);
    }
    Ok(RecordRetirement::Retained)
}

async fn exists(path: &Path) -> Result<bool, StaleRecordError> {
    Ok(tokio::fs::symlink_metadata(path)
        .await
        .none_if_missing()
        .map_err(at(path))?
        .is_some())
}

#[derive(Clone, Copy)]
struct Claims<'a> {
    tools: StaleRecordTools<'a>,
    record: &'a Path,
    original: &'a Path,
}

impl Claims<'_> {
    async fn obstruction(
        self,
        actual: &Path,
    ) -> Result<Option<RecordRetirement>, StaleRecordError> {
        if self.tools.names_in_use.is_held(self.record)
            || self.tools.names_in_use.is_held(self.original)
            || self
                .tools
                .claims
                .is_record_being_restored(self.record, None)
                .await?
        {
            return Ok(Some(RecordRetirement::Deferred));
        }
        let pointer = self.original.join(GIT_ENTRY_NAME);
        let in_use = self.tools.claims.is_live_tree_at(self.original).await?
            || is_record_named_by(&pointer, self.record).await?
            || (actual != self.record && is_record_named_by(&pointer, actual).await?);
        Ok(in_use.then_some(RecordRetirement::Retained))
    }
}

// Both a record and its optional external refs are captured directories. Only a record
// has the two linking files that do not go into the saved contents.
#[derive(Clone)]
struct CapturedFolder {
    name: PathBuf,
    saved: PathBuf,
    copy: Arc<CopyIdentity>,
    identity: EntryIdentity,
    links: Option<RecordLinks>,
}

struct Compared {
    saved: EntryIdentity,
    entries: Vec<VerifiedEntry>,
    watch_folder: Option<EntryIdentity>,
}

impl CapturedFolder {
    async fn owns(&self, path: &Path) -> Result<bool, StaleRecordError> {
        let name = path.to_path_buf();
        let expected = self.identity;
        joined(
            tokio::task::spawn_blocking(move || {
                Ok(entry_identity(&name)
                    .none_if_missing()?
                    .is_some_and(|entry| entry.is_folder && entry.identity == expected))
            })
            .await,
        )
        .map_err(at(path))
    }

    // A suffix is only a candidate. The captured identity selects the interrupted removal.
    async fn interrupted(&self) -> Result<Option<PathBuf>, StaleRecordError> {
        let (Some(parent), Some(name)) = (
            self.name.parent(),
            self.name.file_name().and_then(OsStr::to_str),
        ) else {
            return Err(at(&self.name)(changed()));
        };
        for item in read_folder_names(parent).await.map_err(at(parent))? {
            if is_leftover_name(&item, Some(name), LeftoverKind::Removing) {
                let path = parent.join(item);
                if self.owns(&path).await? {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    async fn can_remove(&self, guard: Claims<'_>, path: &Path) -> Result<bool, StaleRecordError> {
        if !self.owns(path).await?
            || guard.obstruction(path).await?.is_some()
            || (path != guard.record && exists(guard.record).await?)
            || (path != self.name && exists(&self.name).await?)
        {
            return Ok(false);
        }
        if self.links.is_none() {
            return Ok(true);
        }
        let Some(pointer) = read_named_git_file(path).await? else {
            // The backlink goes last. Only a previous removal can leave it absent.
            return Ok(path != self.name && !exists(&path.join(RECORD_GITDIR_FILE_NAME)).await?);
        };
        let expected = guard.original.join(GIT_ENTRY_NAME);
        is_same_git_file(Some(&pointer), Some(&expected)).await
    }

    async fn remove(self, guard: Claims<'_>, fresh: bool) -> Result<bool, StaleRecordError> {
        let names = guard.tools.names_in_use;
        let aside = if fresh {
            if !self.can_remove(guard, &self.name).await? {
                return Ok(false);
            }
            leftover_name(&self.name, LeftoverKind::Removing)
                .map_err(StaleRecordError::LeftoverName)?
        } else if let Some(path) = self.interrupted().await? {
            path
        } else {
            return Ok(false);
        };
        if names.is_held(&aside) {
            return Err(at(&aside)(changed()));
        }
        let hold = names.hold(&aside);
        let current = if fresh { &self.name } else { &aside };
        let compared = self.compare(current, fresh).await?;
        if fresh {
            if !self.can_remove(guard, &self.name).await? {
                return Ok(false);
            }
            take_folder_name(&self.name, &aside, self.identity)
                .await
                .map_err(at(&self.name))?;
        }
        if !self.can_remove(guard, &aside).await? {
            // Never restore a partially removed record or replace another writer's claim.
            if !fresh {
                self.compare(&aside, true).await?;
            }
            if !self.owns(&aside).await?
                || is_record_named_by(&guard.original.join(GIT_ENTRY_NAME), &aside).await?
            {
                return Err(at(&aside)(changed()));
            }
            take_folder_name(&aside, &self.name, self.identity)
                .await
                .map_err(at(&aside))?;
            return Ok(false);
        }
        let path = aside.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                let _hold = hold;
                self.remove_matching(&path, compared, fresh)
            })
            .await,
        )
        .map_err(at(&aside))?;
        Ok(true)
    }

    fn require_folders(&self, path: &Path, saved: EntryIdentity) -> io::Result<()> {
        let kept = self.saved.parent().ok_or_else(changed)?;
        if self.links.is_none()
            && let Some(refs) = self.copy.refs
            && folder_identity(path.parent().ok_or_else(changed)?)? != refs.parent
        {
            return Err(changed());
        }
        if folder_identity(path)? != self.identity
            || folder_identity(kept)? != self.copy.folder
            || folder_identity(&self.saved)? != saved
        {
            return Err(changed());
        }
        Ok(())
    }

    // Recheck the private name after the rename. Never sweep an addition recursively.
    fn remove_matching(&self, path: &Path, compared: Compared, fresh: bool) -> io::Result<()> {
        let kept = self.saved.parent().ok_or_else(changed)?;
        self.copy.require_captured_tree(kept)?;
        self.require_folders(path, compared.saved)?;
        if let Some(links) = self.links {
            links.check(path, fresh)?;
        }
        if let Some(expected) = compared.watch_folder {
            let watch = path.join(FILE_WATCH_FOLDER);
            if folder_identity(&watch)? != expected {
                return Err(changed());
            }
            fs::remove_dir(watch)?;
        }
        for entry in compared.entries.into_iter().rev() {
            self.require_folders(path, compared.saved)?;
            entry.remove(path, &self.saved)?;
        }
        self.require_folders(path, compared.saved)?;
        if let Some(links) = self.links {
            links.remove(path)?;
        }
        self.require_folders(path, compared.saved)?;
        fs::remove_dir(path)
    }

    async fn compare(&self, path: &Path, fresh: bool) -> Result<Compared, StaleRecordError> {
        let captured = self.clone();
        let root = path.to_path_buf();
        joined(tokio::task::spawn_blocking(move || captured.compare_contents(&root, fresh)).await)
            .map_err(at(path))
    }

    // A crash can leave a strict subset of the captured entries. Compare every survivor
    // before removing any of them. A fresh record must still match the complete copy.
    fn compare_contents(&self, path: &Path, fresh: bool) -> io::Result<Compared> {
        let kept = self.saved.parent().ok_or_else(changed)?;
        self.copy.require_captured_tree(kept)?;
        let saved = folder_identity(&self.saved)?;
        self.require_folders(path, saved)?;
        if let Some(links) = self.links {
            links.check(path, fresh)?;
        }
        let walk = |root: &Path| {
            WalkBuilder::new(root)
                .standard_filters(false)
                .follow_links(false)
                .build()
                .filter(|entry| !matches!(entry, Ok(item) if item.depth() == 0))
        };
        let mut watch_folder = None;
        let mut entries = Vec::new();
        for entry in walk(path) {
            let file = entry.map_err(io::Error::other)?;
            let relative = file.path().strip_prefix(path).map_err(io::Error::other)?;
            if self.links.is_some()
                && file.depth() == 1
                && let Some(name) = omitted_record_name(path, file.file_name())?
            {
                match name {
                    RECORD_GITDIR_FILE_NAME | RECORD_COMMONDIR_FILE_NAME => {}
                    FILE_WATCH_FOLDER => watch_folder = Some(folder_identity(file.path())?),
                    _ => return Err(changed()),
                }
                continue;
            }
            if !file
                .file_type()
                .is_some_and(|kind| kind.is_dir() || kind.is_file())
            {
                return Err(changed());
            }
            entries.push(compare_entry(path, &self.saved, relative)?);
        }
        if fresh {
            let mut expected = 0;
            for entry in walk(&self.saved) {
                entry.map_err(io::Error::other)?;
                expected += 1;
            }
            if expected != entries.len() {
                return Err(changed());
            }
        }
        Ok(Compared {
            saved,
            entries,
            watch_folder,
        })
    }
}

/// The `.git` a record's `gitdir` names, as [`read_record_git_file`] reads it, with its failure
/// carried as a stale record's.
pub(crate) async fn read_named_git_file(
    record_folder: &Path,
) -> Result<Option<PathBuf>, StaleRecordError> {
    read_record_git_file(record_folder)
        .await
        .map_err(at(&record_folder.join(RECORD_GITDIR_FILE_NAME)))
}

async fn canonical(folder: &Path) -> Result<PathBuf, StaleRecordError> {
    canonical_folder_path(folder)
        .await
        .map_err(StaleRecordError::Resolve)
}

/// Whether `first` and `second` name one `.git` file: the same name in folders that resolve to one.
/// Fails when either folder cannot be resolved.
pub(crate) async fn is_same_git_file(
    first: Option<&Path>,
    second: Option<&Path>,
) -> Result<bool, StaleRecordError> {
    let (Some(first), Some(second)) = (first, second) else {
        return Ok(false);
    };
    if first.file_name() != second.file_name() {
        return Ok(false);
    }
    let (Some(first_folder), Some(second_folder)) = (first.parent(), second.parent()) else {
        return Ok(false);
    };
    Ok(canonical(first_folder).await? == canonical(second_folder).await?)
}

/// Whether the `.git` at `git_file` names `record_folder`. Fails when the file cannot be read or
/// its path resolved.
pub(crate) async fn is_record_named_by(
    git_file: &Path,
    record_folder: &Path,
) -> Result<bool, StaleRecordError> {
    let Some(named_record) = read_record_named_by(git_file).await.map_err(at(git_file))? else {
        return Ok(false);
    };
    Ok(canonical(&named_record).await? == canonical(record_folder).await?)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use rstest::rstest;
    use rusqlite::params;
    use sidekicks_contracts::worktree::lifecycle::WorktreeState;
    use sidekicks_platforms::{make_folder_link, real_path, rename_without_replacing};
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::events::log_service::test_fixture::open_log;

    use super::{
        CapturedFolder, Claims, CopyIdentity, KEPT_RECORD_ENTRY, KEPT_TREE_ENTRY, RecordLinks,
        StaleRecordTools, folder_identity,
    };
    use crate::git::worktree::claims::KeptCopyClaims;
    use crate::git::worktree::kept_copy::identity::ChildFolderIdentity;
    use crate::git::worktree::kept_copy::original::EntryStamp;
    use crate::git::worktree::path_holds::PathHolds;
    use crate::git::worktree::removal::new_removed_worktree_id;
    use crate::git::worktree::schema::schema_parts;
    use crate::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

    const READ_STATEMENT_CAPACITY: usize = 4;

    // Kills comparing the record's `gitdir` with the original path as written, which keeps a stale
    // record whose path git wrote through another spelling; and dropping either live-tree
    // judgment: while a live row stands the records folder must keep its modification time, which a
    // record renamed aside changes even when it goes back, and it is read-only, so the system
    // refuses that rename where it can.
    #[rstest]
    #[case::stale_record_named_through_another_spelling(false)]
    #[case::record_held_by_a_live_row_s_tree(true)]
    #[tokio::test]
    async fn a_stale_record_is_removed_unless_a_live_tree_stands_at_its_path(
        #[case] is_live_row: bool,
    ) {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let real_scratch = real_path(scratch.path()).expect("the scratch folder resolves");
        // The row keeps the tree's path through a link; git wrote the real one.
        let link = real_scratch.join("trees-link");
        fs::create_dir(real_scratch.join("trees")).expect("the trees folder is made");
        make_folder_link(&real_scratch.join("trees"), &link).expect("the link is made");
        let original_path = link.join("fix");
        let record_folder = real_scratch.join("repo/.git/worktrees/fix");
        fs::create_dir_all(&record_folder).expect("the record is made");
        let gitdir = real_scratch.join("trees/fix/.git");
        fs::write(
            record_folder.join("gitdir"),
            format!("{}\n", gitdir.display()),
        )
        .expect("the record's gitdir is written");

        let database = TestDatabase::new(schema_parts());
        // Opening the log makes the database's tables.
        let _log = open_log(&database, None).await;
        let connection = database.reader();
        for row in project_and_mount_rows("mount", None) {
            connection
                .execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        if is_live_row {
            connection
                .execute(
                    "INSERT INTO worktrees (id, repo_mount_id, created_by_session_id, branch_name, \
                     base_ref, fs_root, state, created_at, updated_at) VALUES ('live', 'mount', \
                     'session', 'fix', 'main', ?1, ?2, ?3, ?3)",
                    params![
                        original_path.to_str().expect("the scratch path is text"),
                        <&'static str>::from(WorktreeState::Ready),
                        PARENT_ROWS_AT
                    ],
                )
                .expect("a live tree stands at the original path");
        }
        let claims = KeptCopyClaims::new(Arc::new(DatabaseReadPool::new(
            database.path(),
            READ_STATEMENT_CAPACITY,
        )));
        let names_in_use = Arc::new(PathHolds::default());
        let tools = StaleRecordTools {
            claims: &claims,
            names_in_use: &names_in_use,
        };

        let records_folder = record_folder.parent().expect("a record sits in a folder");
        let records_folder_before =
            fs::metadata(records_folder).expect("the records folder's metadata reads");
        let permissions = records_folder_before.permissions();
        if is_live_row {
            let mut read_only = permissions.clone();
            read_only.set_readonly(true);
            fs::set_permissions(records_folder, read_only)
                .expect("the records folder is read-only");
        }

        let kept = real_scratch.join("kept");
        let copy = CopyIdentity::claim(
            &kept,
            new_removed_worktree_id(),
            folder_identity(&real_scratch.join("trees")).expect("the original is identified"),
            EntryStamp::regular(&record_folder.join("gitdir")).expect("the pointer is identified"),
            folder_identity(&record_folder).expect("the record is identified"),
            RecordLinks::read(&record_folder).expect("the links are read"),
        )
        .await
        .expect("the kept folder is claimed");
        let tree = kept.join(KEPT_TREE_ENTRY);
        let saved = kept.join(KEPT_RECORD_ENTRY);
        let staged = kept.join("staged");
        fs::create_dir(&staged).expect("the copy stage is made");
        let selected = ChildFolderIdentity::read(&staged).expect("the stage is identified");
        let copy = copy.staging(&kept, selected).expect("the stage is claimed");
        fs::write(
            staged.join(".git"),
            format!("gitdir: {}\n", record_folder.display()),
        )
        .expect("the kept pointer is written");
        let copy = copy.with_copy(&staged).expect("the staged tree is claimed");
        rename_without_replacing(&staged, &tree).expect("the tree moves to its kept name");
        let copy = copy.published(&kept, &tree).expect("the tree is published");
        fs::create_dir(&saved).expect("the record copy omits the linking files");
        let captured = CapturedFolder {
            name: record_folder.clone(),
            saved,
            copy: Arc::new(copy),
            identity: copy.record,
            links: Some(copy.links),
        };
        let removal = captured
            .remove(
                Claims {
                    tools,
                    record: &record_folder,
                    original: &original_path,
                },
                true,
            )
            .await;

        let records_folder_modified = fs::metadata(records_folder)
            .and_then(|metadata| metadata.modified())
            .expect("the records folder's modification time reads");
        fs::set_permissions(records_folder, permissions).expect("the permissions are put back");
        if is_live_row {
            assert_eq!(
                records_folder_modified,
                records_folder_before
                    .modified()
                    .expect("the records folder's modification time reads"),
                "no `.removing-` name was ever made"
            );
        }
        let is_removed = removal.expect("the record is judged with nothing renamed");
        let is_record_kept = is_live_row;
        assert_eq!(is_removed, !is_record_kept);
        assert_eq!(record_folder.exists(), is_record_kept);
        let names: Vec<_> = fs::read_dir(records_folder)
            .expect("the records folder reads")
            .map(|entry| entry.expect("an entry reads").file_name())
            .collect();
        assert_eq!(
            names.len(),
            usize::from(is_record_kept),
            "nothing is left aside"
        );
    }
}
