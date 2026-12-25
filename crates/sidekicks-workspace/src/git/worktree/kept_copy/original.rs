//! A copied worktree can still change through an editor outside the daemon. Move its original
//! out of the live slot before checking the copy, keeping it under the pending row's id. An
//! interrupted check or removal leaves the original out of reach of the leftover sweep.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ignore::WalkBuilder;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{
    EntryIdentity, FileFacts, LeftoverSweep, RegularFileOpen, create_file_atomically,
    entry_changed_at, entry_identity, file_facts_of, file_mode, open_regular_file, remove_link,
    remove_regular_file, rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::folder_move::{
    FolderCopyError, FolderMoveError, FolderMoveTools, did_rename, prepare_copy,
};
use super::identity::{CopyIdentity, folder_identity};
use super::saved_state::{HEAD_REFS, read_head_refs};
use super::{
    KEPT_RECORD_ENTRY, KEPT_TREE_ENTRY, KeepFailure, KeepStepError, KeptCopyTools, KeptSavedState,
    MovedAsideWorktree, WorktreeAside,
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::capture_steps::{IndexLock, joined};
use crate::git::worktree::reads::{
    LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
    common_folder_of_record, linked_pointers, own_worktree_record, parse_git_file,
    read_linked_tree_record, read_pointer,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::trust_envelope::components_equal;

/// The Git record belonging to the worktree row at its registered mount and path.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegisteredWorktree {
    /// The mount's Git common folder.
    pub(crate) common: PathBuf,
    /// The name Git gave the linked record.
    pub(crate) git_id: String,
}

impl RegisteredWorktree {
    /// The mount stores a resolved common folder. Never follow a new link at that
    /// location. Fail if the current record resolves elsewhere or cannot be read.
    async fn require_record(&self, record: &Path) -> io::Result<()> {
        if !self.common.is_absolute()
            || !record.is_absolute()
            || record.file_name() != Some(OsStr::new(&self.git_id))
        {
            return Err(changed());
        }
        let expected = self
            .common
            .join(LINKED_RECORDS_FOLDER_NAME)
            .join(&self.git_id);
        if !components_equal(&resolve_real_path(record).await?, &expected) {
            return Err(changed());
        }
        Ok(())
    }
}

/// The verified checkout before its processes and file watch are stopped.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct WorktreeSource {
    /// The registration checked again when the copy's state is recorded.
    pub(crate) registered: RegisteredWorktree,
    record: PathBuf,
    original: Original,
}

impl WorktreeSource {
    /// Identifies the checkout and checks both Git links against the stored registration.
    /// Fails on a missing link, a different repository or a different worktree.
    pub(crate) async fn identify(
        git: &GitRunner,
        place: Option<&Place>,
        tree: &Path,
        registered: RegisteredWorktree,
    ) -> Result<Self, KeepStepError> {
        // Sample all three links before Git reads them. In particular, a late
        // commondir change must not become the trusted version after rev-parse.
        let path = tree.to_path_buf();
        let expected = registered
            .common
            .join(LINKED_RECORDS_FOLDER_NAME)
            .join(&registered.git_id);
        registered
            .require_record(&expected)
            .await
            .map_err(KeepStepError::RecordListing)?;
        let original = joined(
            tokio::task::spawn_blocking(move || {
                Ok(Original {
                    checkout: Checkout::read(&path)?,
                    record: folder_identity(&expected)?,
                    links: RecordLinks::read(&expected)?,
                })
            })
            .await,
        )
        .map_err(KeepStepError::RecordListing)?;
        let record = read_linked_tree_record(git, place, tree)
            .await
            .map_err(KeepStepError::Record)?
            .ok_or(KeepStepError::NoOwnRecord)?;
        let source = Self {
            registered,
            record,
            original,
        };
        source.recheck(tree).await?;
        Ok(source)
    }

    /// Requires the checkout and record that were present before stopping processes.
    /// Fails if a name or a link has been replaced.
    pub(super) async fn recheck(&self, tree: &Path) -> Result<(PathBuf, Original), KeepStepError> {
        self.registered
            .require_record(&self.record)
            .await
            .map_err(KeepStepError::RecordListing)?;
        require_owner(tree, tree, &self.record)
            .await
            .map_err(KeepStepError::RecordListing)?;
        let path = tree.to_path_buf();
        let original = self.original;
        let record = self.record.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                original.require(&path, &record)?;
                Ok((record, original))
            })
            .await,
        )
        .map_err(KeepStepError::RecordListing)
    }
}

/// The original checkout, its link to Git and the record whose index is being saved.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Original {
    checkout: Checkout,
    record: EntryIdentity,
    links: RecordLinks,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Checkout {
    tree: EntryIdentity,
    git_file: EntryStamp,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
/// A file or directory's identity, last change time and length.
pub(in super::super) struct EntryStamp {
    /// The named filesystem entry.
    pub(in super::super) identity: EntryIdentity,
    // A Windows relay must not round a distribution's nanoseconds to 100 ns ticks.
    changed_ns: i128,
    size: u64,
}

impl EntryStamp {
    /// Reads a real directory's stamp. Blocks and refuses a link or other entry.
    pub(in super::super) fn folder(path: &Path) -> io::Result<Self> {
        let entry = entry_identity(path)?;
        if !entry.is_folder {
            return Err(changed());
        }
        Self::read(&entry)
    }

    /// Reads a regular file's stamp. Blocks and refuses a link or other entry.
    pub(in super::super) fn regular(path: &Path) -> io::Result<Self> {
        let entry = entry_identity(path)?;
        if !entry.metadata.is_file() {
            return Err(io::Error::other(
                "a linked worktree has no regular Git pointer",
            ));
        }
        Self::read(&entry)
    }

    /// Uses the facts from one lookup. Fails when the change time cannot be read.
    pub(in super::super) fn read(entry: &sidekicks_platforms::IdentifiedEntry) -> io::Result<Self> {
        let nanos = match entry_changed_at(&entry.metadata)?.duration_since(UNIX_EPOCH) {
            Ok(after) => i128::try_from(after.as_nanos()).map_err(io::Error::other)?,
            Err(before) => {
                -i128::try_from(before.duration().as_nanos()).map_err(io::Error::other)?
            }
        };
        Ok(Self {
            identity: entry.identity,
            changed_ns: nanos,
            size: entry.metadata.len(),
        })
    }
}

/// Git's two linking files are rebuilt on put-back. Their stamps protect a new writer's
/// links when removing a stale record without copying the old links into the kept record.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct RecordLinks {
    gitdir: FileFacts,
    common: Option<FileFacts>,
}

impl RecordLinks {
    /// Reads the stamps without following links. Blocks and fails on an unreadable pointer.
    pub(in super::super) fn read(record: &Path) -> io::Result<Self> {
        Ok(Self {
            gitdir: Self::link(record, RECORD_GITDIR_FILE_NAME)?.ok_or_else(changed)?,
            common: Self::link(record, RECORD_COMMONDIR_FILE_NAME)?,
        })
    }

    // An alias of either omitted file would change its status time as the other name
    // went. A case variant could also be mistaken for an alias on a case-folded volume.
    fn link(record: &Path, name: &str) -> io::Result<Option<FileFacts>> {
        match open_regular_file(record, Path::new(name))? {
            RegularFileOpen::Gone => Ok(None),
            RegularFileOpen::Opened(file) => {
                let facts = file_facts_of(&file)?;
                if facts.link_count != 1 {
                    return Err(io::Error::other("a Git linking file has another hard link"));
                }
                Ok(Some(facts))
            }
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(changed()),
        }
    }

    fn files(self) -> [(&'static str, Option<FileFacts>); 2] {
        [
            (RECORD_COMMONDIR_FILE_NAME, self.common),
            (RECORD_GITDIR_FILE_NAME, Some(self.gitdir)),
        ]
    }

    /// Checks all surviving links before touching the record. Blocks and fails on a
    /// replacement. Missing links are accepted only after an interrupted removal.
    pub(in super::super) fn check(self, record: &Path, fresh: bool) -> io::Result<()> {
        for (name, expected) in self.files() {
            let current = Self::link(record, name)?;
            if (fresh || current.is_some()) && current != expected {
                return Err(changed());
            }
        }
        Ok(())
    }

    /// Removes only the original links, backlink last. Blocks and fails on a replacement
    /// or a failed removal. An interrupted pass can already have removed either one.
    pub(in super::super) fn remove(self, record: &Path) -> io::Result<()> {
        for (name, expected) in self.files() {
            if let Some(stamp) = Self::link(record, name)? {
                if Some(stamp) != expected {
                    return Err(changed());
                }
                remove_regular_file(record, Path::new(name))?;
            }
        }
        Ok(())
    }
}

impl Checkout {
    fn read(tree: &Path) -> io::Result<Self> {
        Ok(Self {
            tree: folder_identity(tree)?,
            git_file: EntryStamp::regular(&tree.join(GIT_ENTRY_NAME))?,
        })
    }
}

/// Verifies the tree's own record and its backlink to the live slot before capture or removal.
/// Fails if either pointer cannot be read or names a different checkout.
pub(super) async fn require_owner(actual: &Path, tree: &Path, record: &Path) -> io::Result<()> {
    if actual == tree {
        let common = common_folder_of_record(record).ok_or_else(changed)?;
        let owner = own_worktree_record(&actual.join(GIT_ENTRY_NAME), common).await?;
        if owner != Some(resolve_real_path(record).await?) {
            return Err(changed());
        }
        return Ok(());
    }
    let contents = read_pointer(&actual.join(GIT_ENTRY_NAME))
        .await?
        .ok_or_else(changed)?;
    require_pointer(&contents, tree, record).await
}

/// Reads a moved .git pointer relative to its original slot. Fails unless the
/// record in this repository still points back to that slot.
pub(super) async fn require_pointer(contents: &[u8], tree: &Path, record: &Path) -> io::Result<()> {
    let common = common_folder_of_record(record).ok_or_else(changed)?;
    let named = tree.join(GIT_ENTRY_NAME);
    let path = parse_git_file(&named, contents)?.ok_or_else(changed)?;
    let path = match path.strip_prefix(tree.join("..")) {
        Ok(relative) => tree.parent().ok_or_else(changed)?.join(relative),
        Err(_) => path,
    };
    let (owner, back) = linked_pointers(&path, common).await?.ok_or_else(changed)?;
    if owner != resolve_real_path(record).await?
        || back.file_name() != named.file_name()
        || resolve_real_location(&back).await? != resolve_real_location(&named).await?
    {
        return Err(changed());
    }
    Ok(())
}

/// Checks the saved index and Git's per-worktree refs under its index lock. Blocks and
/// fails on a changed, linked or unreadable file.
pub(super) fn require_record(live: &Path, kept: &Path) -> io::Result<()> {
    folder_identity(live)?;
    folder_identity(kept)?;
    for name in std::iter::once(INDEX_FILE_NAME).chain(HEAD_REFS) {
        if !same_file(live, kept, Path::new(name))? {
            return Err(io::Error::other("git's worktree record changed"));
        }
    }
    Ok(())
}

impl Original {
    /// Claims a new kept folder for this checkout. Fails if the folder is already taken or
    /// the identities cannot be saved there.
    pub(super) async fn claim(
        self,
        kept: &Path,
        id: RemovedWorktreeId,
    ) -> io::Result<CopyIdentity> {
        CopyIdentity::claim(
            kept,
            id,
            self.checkout.tree,
            self.checkout.git_file,
            self.record,
            self.links,
        )
        .await
    }

    /// Requires the same tree, Git file and record as at capture. Blocks and fails if a
    /// different checkout has taken either name, even when it has the same HEAD and index.
    pub(super) fn require(self, tree: &Path, record: &Path) -> io::Result<()> {
        if self.checkout != Checkout::read(tree)?
            || self.record != folder_identity(record)?
            || self.links != RecordLinks::read(record)?
        {
            return Err(io::Error::other(
                "the worktree or its Git record was replaced",
            ));
        }
        Ok(())
    }

    /// Verifies a complete cross-volume copy off the runtime, with Git free to use its lock.
    /// Restores a changed or unreadable original and keeps both. If a new claim prevents that,
    /// keeps the pending row and the protected original for repair.
    pub(super) async fn finish_copy(
        self,
        tools: KeptCopyTools<'_>,
        aside: WorktreeAside<'_>,
        saved: &KeptSavedState,
    ) -> Result<(), KeepFailure> {
        let original = pending_original(aside.tree_folder, *aside.removed_worktree_id);
        let Err(error) = self.remove_verified(tools, aside, saved, &original).await else {
            return Ok(());
        };
        let restore = return_original(
            saved.identity,
            &original,
            aside.tree_folder,
            aside.kept_folder,
            &saved.state.record_folder,
        )
        .await;
        if let Err(restore) = restore {
            let failure = CleanupFailures::new(error, vec![restore], "verifying a worktree copy");
            return Err(KeepFailure::Unresolved(failure.into_io_error()));
        }
        Err(FolderMoveError::Incomplete(error).into())
    }

    async fn remove_verified(
        self,
        tools: KeptCopyTools<'_>,
        aside: WorktreeAside<'_>,
        saved: &KeptSavedState,
        original: &Path,
    ) -> io::Result<()> {
        let path = original.to_path_buf();
        let kept = aside.kept_folder.to_path_buf();
        let record = saved.state.record_folder.clone();
        let identity = saved.identity;
        let (entries, lock) = joined(
            tokio::task::spawn_blocking(move || {
                self.require(&path, &record)?;
                identity.require(&kept, &path, &record)?;
                let entries = verify_tree(&path, &kept.join(KEPT_TREE_ENTRY))?;
                let lock = IndexLock::take(&record.join(INDEX_FILE_NAME))?;
                Ok((entries, lock))
            })
            .await,
        )?;
        let (owner, refs) = tokio::join!(
            require_owner(original, aside.tree_folder, &saved.state.record_folder),
            read_head_refs(tools.git, tools.place, original),
        );
        let matches = refs
            .map(|head| head == saved.head)
            .map_err(io::Error::other);
        let path = original.to_path_buf();
        let kept = aside.kept_folder.to_path_buf();
        let record = saved.state.record_folder.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                let checked = (|| {
                    owner?;
                    if !matches? {
                        return Err(changed());
                    }
                    require_record(&record, &kept.join(KEPT_RECORD_ENTRY))?;
                    self.require(&path, &record)?;
                    identity.require(&kept, &path, &record)?;
                    lock.require_owned()
                })();
                lock.release()?;
                checked?;
                remove_verified_entries(&path, &kept.join(KEPT_TREE_ENTRY), entries)
            })
            .await,
        )
    }
}

/// The name of an original awaiting verification. This name is never a sweepable leftover.
pub(super) fn pending_original(tree: &Path, id: RemovedWorktreeId) -> PathBuf {
    tree.with_file_name(format!(".retiring-{id}"))
}

/// The verified outcome of an interrupted discard on the checkout's filesystem.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum DiscardLocation {
    /// No move took place. Only this claimed folder, if any, may be cleaned up.
    Original(Option<EntryIdentity>),
    /// The live tree and the published copy are both missing.
    Missing,
    /// The copy is verified but cannot authorize changes to the checkout or record.
    Preserve,
    /// The original and the copy both remain.
    Both,
    /// Only the verified moved tree remains.
    Moved,
}

/// Returns the presence of the kept tree and the live tree, restoring any unverified original
/// first. Called under the discard hold on the owning machine. A new claim or an unreadable
/// entry leaves the pending row and both folders untouched for the next repair.
pub(crate) async fn recover_discard(
    tree: &Path,
    kept: &Path,
    id: RemovedWorktreeId,
    record: Option<&Path>,
    registered: Option<&RegisteredWorktree>,
) -> io::Result<DiscardLocation> {
    let original = pending_original(tree, id);
    let copy = kept.join(KEPT_TREE_ENTRY);
    let has_kept = has_directory(kept).await?;
    let has_copy = has_kept && has_directory(&copy).await?;
    let (has_original, has_tree) = tokio::try_join!(has_directory(&original), has_directory(tree))?;
    if record.is_none() && (has_original || has_copy || !has_tree) {
        return Err(changed());
    }
    let identity = CopyIdentity::recover(kept, id).await?;
    if !has_copy && !has_tree && !has_original {
        return Ok(DiscardLocation::Missing);
    }
    if has_copy && !has_original {
        let identity = identity.ok_or_else(changed)?;
        let folder = kept.to_path_buf();
        joined(tokio::task::spawn_blocking(move || identity.require_tree(&folder, &copy)).await)?;
        if registered.is_none() || identity.retired {
            // Losing the mount or its row cannot hide the person's only copy. Close
            // the record claim before listing, even if interrupted between the writes.
            if !identity.retired {
                identity.finish_retirement(kept).await?;
            }
            return Ok(DiscardLocation::Preserve);
        }
        if has_tree {
            return Ok(DiscardLocation::Both);
        }
    }
    let registered = registered.ok_or_else(changed)?;
    if let Some(record) = record {
        registered.require_record(record).await?;
    }
    if has_original {
        if !has_copy || has_tree {
            return Err(changed());
        }
        let identity = identity.ok_or_else(changed)?;
        return_original(identity, &original, tree, kept, record.ok_or_else(changed)?).await?;
        return Ok(DiscardLocation::Both);
    }
    if has_copy {
        let record = record.ok_or_else(changed)?;
        identity
            .ok_or_else(changed)?
            .check_move(kept, tree, record)
            .await?;
        return Ok(DiscardLocation::Moved);
    }
    if let Some(identity) = identity {
        let path = tree.to_path_buf();
        let live = record.map(Path::to_path_buf);
        joined(
            tokio::task::spawn_blocking(move || {
                if identity.original != folder_identity(&path)? {
                    return Err(changed());
                }
                if let Some(live) = live
                    && identity.record != folder_identity(&live)?
                {
                    return Err(changed());
                }
                Ok(())
            })
            .await,
        )?;
        if let Some(record) = record {
            require_owner(tree, tree, record).await?;
        }
    }
    Ok(DiscardLocation::Original(
        identity.map(|claim| claim.folder),
    ))
}

// The Git pointer is the last file removed. A crash or refusal at the final rmdir can
// leave a residual folder without it. Only the recorded identities authorize putting it back.
async fn return_original(
    identity: CopyIdentity,
    original: &Path,
    tree: &Path,
    kept: &Path,
    record: &Path,
) -> io::Result<()> {
    let path = original.to_path_buf();
    let kept = kept.to_path_buf();
    let live = record.to_path_buf();
    let (kept, path, live) = joined(
        tokio::task::spawn_blocking(move || {
            identity.require(&kept, &path, &live)?;
            Ok((kept, path, live))
        })
        .await,
    )?;
    let pointer = path.join(GIT_ENTRY_NAME);
    let restore = if tokio::fs::symlink_metadata(&pointer)
        .await
        .none_if_missing()?
        .is_some()
    {
        require_owner(original, tree, record).await?;
        None
    } else {
        let kept_pointer = kept.join(KEPT_TREE_ENTRY).join(GIT_ENTRY_NAME);
        let contents = read_pointer(&kept_pointer).await?.ok_or_else(changed)?;
        require_pointer(&contents, tree, record).await?;
        Some(contents)
    };
    let destination = tree.to_path_buf();
    joined(
        tokio::task::spawn_blocking(move || {
            identity.require(&kept, &path, &live)?;
            if let Some(contents) = restore {
                create_file_atomically(&pointer, &contents, 0o600, LeftoverSweep::Unswept)
                    .map_err(io::Error::other)?;
            }
            restore_original(&path, &destination, identity.original)
        })
        .await,
    )
}

async fn has_directory(path: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await.none_if_missing()? {
        Some(entry) if entry.is_dir() => Ok(true),
        Some(_) => Err(io::Error::other("a worktree path is no longer a folder")),
        None => Ok(false),
    }
}

fn restore_original(original: &Path, tree: &Path, expected: EntryIdentity) -> io::Result<()> {
    if folder_identity(original)? != expected {
        return Err(changed());
    }
    rename_without_replacing(original, tree)?;
    if folder_identity(tree)? != expected {
        return Err(changed());
    }
    Ok(())
}

/// Restores the live name after a failed database write without displacing a new claim.
/// Across volumes, verifies the private copy before publishing it. On failure the whole
/// kept tree and pending row survive for repair.
pub(super) async fn undo_move(
    tools: FolderMoveTools<'_>,
    moved: &MovedAsideWorktree,
) -> Result<(), FolderMoveError> {
    let identity = moved.identity;
    let folder = &moved.kept_folder;
    let tree = &moved.tree_folder;
    let record = &moved.state.record_folder;
    let kept = folder.join(KEPT_TREE_ENTRY);
    identity
        .check_move(folder, tree, record)
        .await
        .map_err(FolderMoveError::Rename)?;
    let from = kept.clone();
    let to = tree.clone();
    let renamed = joined(
        tokio::task::spawn_blocking(move || restore_original(&from, &to, identity.copy)).await,
    );
    if did_rename(renamed)? {
        return require_owner(tree, tree, record)
            .await
            .map_err(FolderMoveError::Incomplete);
    }
    let staged = prepare_copy(tools, &kept, tree, moved.copy.clone()).await?;
    let from = kept.clone();
    let to = staged.path.clone();
    let live = tree.clone();
    let root = folder.clone();
    let record_path = record.clone();
    let placed = joined(
        tokio::task::spawn_blocking(move || {
            let mut restored = identity;
            restored.original = folder_identity(&to)?;
            verify_tree(&from, &to)?;
            identity.require_copy(&root, &from, &record_path)?;
            restored.update(&root, &identity)?;
            restore_original(&to, &live, restored.original)?;
            Ok(restored)
        })
        .await,
    );
    let restored = match placed {
        Ok(restored) => restored,
        Err(error) => return Err(staged.discard(FolderCopyError::Verification(error)).await),
    };
    require_owner(tree, tree, record)
        .await
        .map_err(FolderMoveError::Incomplete)?;
    let tree = tree.clone();
    let root = folder.clone();
    let record = record.clone();
    joined(
        tokio::task::spawn_blocking(move || {
            restored.require(&root, &tree, &record)?;
            let entries = verify_tree(&kept, &tree)?;
            restored.require(&root, &tree, &record)?;
            remove_verified_entries(&kept, &tree, entries)
        })
        .await,
    )
    .map_err(FolderMoveError::Incomplete)
}

fn changed() -> io::Error {
    io::Error::other("the worktree changed during its copy")
}

/// A source entry compared against its saved counterpart, with stamps for both.
pub(in super::super) struct VerifiedEntry {
    relative: PathBuf,
    original: EntryStamp,
    copy: EntryStamp,
}

/// Compares an entry without following links. Blocks and fails on a mismatch or a read error.
pub(in super::super) fn compare_entry(
    original: &Path,
    copy: &Path,
    relative: &Path,
) -> io::Result<VerifiedEntry> {
    let source = original.join(relative);
    let destination = copy.join(relative);
    let left = entry_identity(&source)?;
    let right = entry_identity(&destination)?;
    let kind = left.metadata.file_type();
    if kind != right.metadata.file_type() {
        return Err(changed());
    }
    if kind.is_symlink() {
        let source_target = fs::read_link(&source)?;
        let copy_target = fs::read_link(&destination)?;
        if source_target.as_os_str() != copy_target.as_os_str() {
            return Err(changed());
        }
    } else if !left.is_folder && !kind.is_file()
        || left.metadata.permissions().readonly() != right.metadata.permissions().readonly()
        || file_mode(&source)? != file_mode(&destination)?
        || (kind.is_file() && !same_file(original, copy, relative)?)
    {
        return Err(changed());
    }
    Ok(VerifiedEntry {
        relative: relative.to_path_buf(),
        original: EntryStamp::read(&left)?,
        copy: EntryStamp::read(&right)?,
    })
}

// A sorted walk on both sides sees additions, deletions, empty directories and ignored files.
// Recheck both sides after the byte comparison for saves through previously opened handles.
fn verify_tree(original: &Path, copy: &Path) -> io::Result<Vec<VerifiedEntry>> {
    folder_identity(original)?;
    folder_identity(copy)?;
    let walk = |folder: &Path| {
        WalkBuilder::new(folder)
            .standard_filters(false)
            .follow_links(false)
            .sort_by_file_name(OsStr::cmp)
            .build()
    };
    let mut copied = walk(copy);
    let mut stamps = Vec::new();
    for entry in walk(original) {
        let source = entry.map_err(io::Error::other)?;
        let destination = copied
            .next()
            .ok_or_else(changed)?
            .map_err(io::Error::other)?;
        let relative = source
            .path()
            .strip_prefix(original)
            .map_err(io::Error::other)?;
        if destination
            .path()
            .strip_prefix(copy)
            .map_err(io::Error::other)?
            != relative
        {
            return Err(changed());
        }
        stamps.push(compare_entry(original, copy, relative)?);
    }
    if copied.next().is_some() {
        return Err(changed());
    }
    for (root, source) in [(original, true), (copy, false)] {
        let mut again = walk(root);
        for previous in &stamps {
            let entry = again
                .next()
                .ok_or_else(changed)?
                .map_err(io::Error::other)?;
            let expected = if source {
                previous.original
            } else {
                previous.copy
            };
            if entry.path().strip_prefix(root).map_err(io::Error::other)? != previous.relative
                || EntryStamp::read(&entry_identity(entry.path())?)? != expected
            {
                return Err(changed());
            }
        }
        if again.next().is_some() {
            return Err(changed());
        }
    }
    Ok(stamps)
}

// Remove only the entries compared, children first. Never recursively sweep a late addition.
// Directory times on the original change as we remove its children. The last file is the Git
// pointer, so a refusal at any earlier entry leaves the surviving tree attached to its record.
fn remove_verified_entries(
    original: &Path,
    copy: &Path,
    mut entries: Vec<VerifiedEntry>,
) -> io::Result<()> {
    let root = entries.first().ok_or_else(changed)?;
    let (tree_id, copy_id) = (root.original.identity, root.copy.identity);
    let git_index = entries
        .iter()
        .position(|entry| entry.relative == Path::new(GIT_ENTRY_NAME))
        .ok_or_else(changed)?;
    let pointer = entries.remove(git_index);
    let root = entries.remove(0);
    for entry in entries.into_iter().rev().chain([pointer, root]) {
        if folder_identity(original)? != tree_id || folder_identity(copy)? != copy_id {
            return Err(changed());
        }
        entry.remove(original, copy)?;
    }
    Ok(())
}

impl VerifiedEntry {
    /// Rechecks both entries and removes only the one compared. Blocks and fails on
    /// change or a failed removal. The private source path prevents saves by the old
    /// name. POSIX cannot exclude a write via an open descriptor up to the unlink.
    pub(in super::super) fn remove(self, original: &Path, copy: &Path) -> io::Result<()> {
        // Unlinking another name for the same inode changes its status time. Compare
        // bytes, modes and link targets again, then check neither changed during that read.
        let current = compare_entry(original, copy, &self.relative)?;
        let path = original.join(&self.relative);
        let saved = entry_identity(&copy.join(&self.relative))?;
        let live = entry_identity(&path)?;
        if current.copy != self.copy
            || EntryStamp::read(&saved)? != current.copy
            || current.original.identity != self.original.identity
            || EntryStamp::read(&live)? != current.original
        {
            return Err(changed());
        }
        if live.is_folder {
            fs::remove_dir(&path)?;
        } else if live.metadata.file_type().is_symlink() {
            remove_link(&path)?;
        } else {
            remove_regular_file(original, &self.relative)?;
        }
        Ok(())
    }
}

/// Compares two optional Git files with bounded buffers and no link traversal.
/// Blocks and fails on a read error. Two missing names agree.
pub(in super::super) fn same_file(live: &Path, kept: &Path, name: &Path) -> io::Result<bool> {
    let (mut left, mut right) = match (
        open_regular_file(live, name)?,
        open_regular_file(kept, name)?,
    ) {
        (RegularFileOpen::Gone, RegularFileOpen::Gone) => return Ok(true),
        (RegularFileOpen::Opened(left), RegularFileOpen::Opened(right)) => {
            (BufReader::new(left), BufReader::new(right))
        }
        _ => return Ok(false),
    };
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}
