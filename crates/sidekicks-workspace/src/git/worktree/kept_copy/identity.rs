//! The kept directory and the original, published tree and Git record it belongs to.
//! Validate the row id and file-system identities before using any of these names for cleanup.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, LeftoverSweep, RegularFileChange,
    check_no_nested_mounts, entry_identity, real_path, rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::atomic_write::write_and_flush_swept;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::original::{EntryStamp, RecordLinks, require_pointer, require_record};
use super::{
    KEPT_LFS_ENTRY, KEPT_OBJECTS_ENTRY, KEPT_RECORD_ENTRY, KEPT_REF_STORE_ENTRY,
    KEPT_TREE_DELETING_ENTRY, KEPT_TREE_ENTRY,
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::put_back::unmarked_names::NameClaims;
use crate::git::worktree::reads::read_pointer;

const COPY_IDENTITY: &str = "copy-identity";
// Fixed-size stamps for the kept tree, reservations and in-flight publications.
const CLAIM_BYTES: usize = 8 * 1024;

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
pub(in super::super) fn folder_identity(path: &Path) -> io::Result<EntryIdentity> {
    let entry = entry_identity(path)?;
    if !entry.is_folder {
        return Err(io::Error::other(
            "a worktree folder is missing or was replaced",
        ));
    }
    Ok(entry.identity)
}

/// A private copy stage or separate Git refs store and the parent it belongs to.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct ChildFolderIdentity {
    /// The directory containing the selected folder.
    pub(in super::super) parent: EntryIdentity,
    /// The selected folder itself.
    pub(in super::super) folder: DirectoryIdentity,
}

impl ChildFolderIdentity {
    /// Identifies both directories. Blocks and fails on a link or a missing directory.
    pub(in super::super) fn read(path: &Path) -> io::Result<Self> {
        Ok(Self {
            folder: DirectoryIdentity::read(path)?,
            parent: folder_identity(path.parent().ok_or_else(changed)?)?,
        })
    }
}

/// The row supplies the names. These identities distinguish an interrupted move from an
/// unrelated folder that later took one of those names, even if only a partial tree remains.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct CopyIdentity {
    pub(in super::super) id: RemovedWorktreeId,
    /// The private unpublished tree and the parent in which it was created.
    pub(in super::super) stage: Option<ChildFolderIdentity>,
    /// The exclusively claimed directory.
    pub(in super::super) folder: EntryIdentity,
    /// The original checkout, or the copy that reclaimed its slot during rollback.
    pub(super) original: EntryIdentity,
    /// The tree in the kept folder.
    pub(in super::super) copy: EntryIdentity,
    /// The captured tree's own pointer, retained until Git's old record is gone.
    pub(in super::super) pointer: EntryStamp,
    /// Git's record at the time of capture.
    pub(in super::super) record: EntryIdentity,
    /// The two links to the worktree and repository, which are rewritten on put-back.
    pub(in super::super) links: RecordLinks,
    /// The captured refs directory if Git keeps this tree's refs in a separate store.
    pub(in super::super) refs: Option<ChildFolderIdentity>,
    /// The cleanup already finished. Later occupants can reuse both names and inode numbers.
    pub(in super::super) retired: bool,
    /// Reservations and publications belonging to one put-back attempt.
    pub(in super::super) names: Option<NameClaims>,
}

impl CopyIdentity {
    /// Creates the kept directory exclusively before saving any state in it. Fails on a
    /// pre-existing claim, a redirected parent, or a failed write of the identity.
    pub(in super::super) async fn claim(
        kept: &Path,
        id: RemovedWorktreeId,
        original: EntryIdentity,
        pointer: EntryStamp,
        record: EntryIdentity,
        links: RecordLinks,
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
                let owner = HeldFolder::open_stored(parent, parent)?;
                let folder = owner
                    .create_held_private_child(parent, kept.file_name().ok_or_else(changed)?)?;
                let claim = Self {
                    id,
                    stage: None,
                    folder: folder.identity()?,
                    original,
                    copy: original,
                    pointer,
                    record,
                    links,
                    refs: None,
                    retired: false,
                    names: None,
                };
                let write = claim.bytes().and_then(|bytes| {
                    folder
                        .write_swept_file_while(&kept.join(COPY_IDENTITY), &bytes, 0o600, || {
                            owner.require_named_entry(parent)?;
                            Ok(RegularFileChange::Create)
                        })
                        .map_err(io::Error::other)
                });
                let write = write.and_then(|published| published.ok_or_else(changed));
                if let Err(error) = write {
                    let cleanup = owner
                        .require_named_entry(parent)
                        .and_then(|()| folder.remove_empty(&kept));
                    return Err(CleanupFailures::new(
                        error,
                        cleanup.err().into_iter().collect(),
                        "claiming the kept directory",
                    )
                    .into_io_error());
                }
                Ok(claim)
            })
            .await,
        )
    }

    /// Record the copy's creation handle before the first descendant. Blocks
    /// and fails if the existing claim or its parent changed.
    pub(in super::super) fn staging(
        mut self,
        kept: &Path,
        selected: ChildFolderIdentity,
    ) -> io::Result<Self> {
        let old = self;
        self.stage = Some(selected);
        self.update(kept, &old)?;
        Ok(self)
    }

    /// Remove only an unpublished copy bearing this kept row's exact stage
    /// identity. Blocks and refuses a missing generation or changed claim.
    pub(super) fn remove_stage(self, kept: &Path, path: &Path) -> io::Result<()> {
        let held = self.hold_stage(path)?;
        let claim = HeldClaim::open(kept, self.id)?;
        if claim.identity != self {
            return Err(changed());
        }
        held.remove_copy_stage(path)
    }

    fn hold_stage(self, path: &Path) -> io::Result<HeldFolder> {
        let name = super::folder_move::stage_name(self.id);
        let parent = path.parent().ok_or_else(changed)?;
        let expected = self.stage.ok_or_else(changed)?;
        if path.file_name() != Some(OsStr::new(&name))
            || expected.folder.is_ambiguous()
            || ChildFolderIdentity::read(path)? != expected
        {
            return Err(changed());
        }
        let held = HeldFolder::open_stored(parent, path)?;
        held.require_identity(path, expected.folder)?;
        Ok(held)
    }

    /// Records the staged tree's separate identity before a cross-volume publication.
    /// Blocks and fails on a changed claim or if the update cannot be made durable.
    pub(in super::super) fn with_copy(mut self, staged: &Path) -> io::Result<Self> {
        let kept = staged.parent().ok_or_else(changed)?;
        let old = self;
        let selected = self.stage.ok_or_else(changed)?;
        if ChildFolderIdentity::read(staged)? != selected {
            return Err(changed());
        }
        self.copy = selected.folder.identity;
        self.pointer = EntryStamp::regular(&staged.join(GIT_ENTRY_NAME))?;
        self.update(kept, &old)?;
        Ok(self)
    }

    /// Close a successful move at its selected destination. Blocks and
    /// refuses a changed folder or parent, or a failed claim update.
    pub(in super::super) fn published(mut self, kept: &Path, target: &Path) -> io::Result<Self> {
        let old = self;
        if self.stage.take() != Some(ChildFolderIdentity::read(target)?) {
            return Err(changed());
        }
        self.update(kept, &old)?;
        Ok(self)
    }

    /// On recovery, settle the landing or remove only the original stage.
    /// Blocks and refuses any change to the parent or an occupied slot.
    pub(in super::super) fn resolve_stage(mut self, kept: &Path, tree: &Path) -> io::Result<Self> {
        let Some(selected) = self.stage else {
            return Ok(self);
        };
        let target = if selected.parent == self.folder {
            kept.join(KEPT_TREE_ENTRY)
        } else {
            tree.to_owned()
        };
        let parent = target.parent().ok_or_else(changed)?;
        if folder_identity(parent)? != selected.parent {
            return Err(changed());
        }
        let path = parent.join(super::folder_move::stage_name(self.id));
        if entry_identity(&path).none_if_missing()?.is_some() {
            if entry_identity(&target).none_if_missing()?.is_some() {
                return Err(changed());
            }
            self.remove_stage(kept, &path)?;
        } else if entry_identity(&target).none_if_missing()?.is_some() {
            return self.published(kept, &target);
        }
        let old = self;
        self.stage = None;
        self.update(kept, &old)?;
        Ok(self)
    }

    /// Replaces the current claim after verifying its old value. Blocks and fails on a race.
    pub(in super::super) fn update(self, kept: &Path, old: &Self) -> io::Result<()> {
        let claim = HeldClaim::open(kept, self.id)?;
        if claim.identity != *old {
            return Err(changed());
        }
        let bytes = self.bytes()?;
        let written = write_and_flush_swept(
            &claim.folder,
            &kept.join(COPY_IDENTITY),
            &bytes,
            0o600,
            || {
                claim.verify(kept)?;
                Ok(RegularFileChange::Replace)
            },
        )
        .map_err(io::Error::other)?;
        written.map(drop).ok_or_else(changed)
    }

    fn bytes(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > CLAIM_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    /// Reads a bounded claim, refusing a foreign id or a changed folder. Blocks on its file.
    pub(in super::super) fn read(kept: &Path, id: RemovedWorktreeId) -> io::Result<Self> {
        Ok(HeldClaim::open(kept, id)?.identity)
    }

    /// Reads the claim on restart. A shutdown before its publication or after its removal
    /// authorizes no folder cleanup. Fails if a published claim does not match its directory.
    pub(in super::super) async fn recover(
        kept: &Path,
        id: RemovedWorktreeId,
    ) -> io::Result<Option<Self>> {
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

    /// Closes the claim on Git's names after both removals. Fails if the kept folder
    /// changed or its updated claim could not be written.
    pub(in super::super) async fn finish_retirement(self, kept: &Path) -> io::Result<()> {
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let retired = Self {
                    retired: true,
                    ..self
                };
                retired.update(&kept, &self)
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
        self.require_tree(kept, tree)?;
        if self.record != folder_identity(record)? {
            return Err(changed());
        }
        Ok(())
    }

    /// Compare the entire staged checkout after Git refresh and the
    /// published one again at registration. Only the latter may have a
    /// different Git pointer, which the registration checks separately.
    /// Fail if either tree or this kept claim changes during comparison.
    pub(in super::super) async fn verify_put_back(
        self,
        kept: &Path,
        tree: &Path,
        expected: EntryIdentity,
    ) -> io::Result<()> {
        let kept = kept.to_owned();
        let tree = tree.to_owned();
        joined(
            tokio::task::spawn_blocking(move || {
                let check = || {
                    self.require_captured_tree(&kept)?;
                    if folder_identity(&tree)? != expected
                        || self.stage.is_some_and(|s| s.folder.identity != expected)
                    {
                        return Err(changed());
                    }
                    if let Some(stage) = self.stage
                        && ChildFolderIdentity::read(&tree)? != stage
                    {
                        return Err(changed());
                    }
                    Ok(())
                };
                check()?;
                let saved = kept.join(KEPT_TREE_ENTRY);
                if self.stage.is_some() {
                    super::original::verify_tree(&saved, &tree)?;
                } else {
                    super::original::verify_copied_checkout(&tree, &saved, false)?;
                }
                check()
            })
            .await,
        )
    }

    /// Checks the retained tree and the live record together, including all Git pointers.
    /// Blocks and fails on a replaced checkout, record, pointer or claim.
    pub(in super::super) fn require_captured_record(
        self,
        kept: &Path,
        live: &Path,
    ) -> io::Result<()> {
        self.require_captured_tree(kept)?;
        if self.record != folder_identity(live)? {
            return Err(changed());
        }
        self.links.check(live, true)
    }

    /// Checks the captured tree and its Git pointer before retiring the old record.
    /// Blocks and fails on a changed claim or pointer, even within the original directory.
    pub(in super::super) fn require_captured_tree(self, kept: &Path) -> io::Result<()> {
        let tree = kept.join(KEPT_TREE_ENTRY);
        self.require_tree(kept, &tree)?;
        if self.pointer != EntryStamp::regular(&tree.join(GIT_ENTRY_NAME))? {
            return Err(changed());
        }
        Ok(())
    }

    /// Checks the kept directory and its captured tree. Fails on a changed or absent
    /// claim or tree. Blocks while reading the claim.
    pub(in super::super) fn require_tree(self, kept: &Path, tree: &Path) -> io::Result<()> {
        if Self::read(kept, self.id)? != self || self.copy != folder_identity(tree)? {
            return Err(changed());
        }
        Ok(())
    }

    /// Checks the moved tree's pointer at its original location and the saved record.
    /// Fails on a changed identity, pointer, index or per-worktree ref.
    pub(in super::super) async fn check_move(
        self,
        kept: &Path,
        tree: &Path,
        record: &Path,
    ) -> io::Result<()> {
        let copy = kept.join(KEPT_TREE_ENTRY);
        let contents = read_pointer(&copy.join(GIT_ENTRY_NAME))
            .await?
            .ok_or_else(changed)?;
        require_pointer(&contents, tree, record).await?;
        let kept = kept.to_path_buf();
        let record = record.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                self.require_captured_record(&kept, &record)?;
                require_record(&record, &kept.join(KEPT_RECORD_ENTRY))?;
                self.require_captured_record(&kept, &record)
            })
            .await,
        )
    }
}

// Keep both directories and the exact marker open through publication or removal.
struct HeldClaim {
    parent: HeldFolder,
    folder: HeldFolder,
    marker: FileSnapshot,
    identity: CopyIdentity,
}

impl HeldClaim {
    fn open(kept: &Path, id: RemovedWorktreeId) -> io::Result<Self> {
        let path = kept.parent().ok_or_else(changed)?;
        let parent = HeldFolder::open_stored(path, path)?;
        let folder = HeldFolder::open_stored(path, kept)?;
        let marker = FileSnapshot::read_isolated(&folder, &kept.join(COPY_IDENTITY), CLAIM_BYTES)?
            .ok_or_else(changed)?;
        let identity: CopyIdentity =
            serde_json::from_slice(&marker.bytes).map_err(io::Error::other)?;
        if identity.id != id || identity.folder != folder.identity()? {
            return Err(changed());
        }
        parent.require_named_entry(path)?;
        Ok(Self {
            parent,
            folder,
            marker,
            identity,
        })
    }

    fn directory(&self, kept: &Path) -> io::Result<HeldFolder> {
        let parent = kept.parent().ok_or_else(changed)?;
        self.parent.require_named_entry(parent)?;
        let current = HeldFolder::open_stored(parent, kept)?;
        if current.identity()? != self.folder.identity()? {
            return Err(changed());
        }
        Ok(current)
    }

    fn verify(&self, kept: &Path) -> io::Result<()> {
        self.directory(kept)?;
        if !self
            .marker
            .matches_isolated(&self.folder, &kept.join(COPY_IDENTITY))?
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// The original claim and the directories selected before taking down the public name.
pub(super) struct SelectedCopy {
    claim: HeldClaim,
    children: Vec<(PathBuf, HeldFolder)>,
}

fn is_marker(target: &str) -> bool {
    target == COPY_IDENTITY
}

fn marker_leftover(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| LeftoverSweep::recognizes(name, is_marker))
}

impl KeptDeletion {
    /// Takes the listed tree off its public name before deleting any part of it. A pending
    /// discard cannot authorize this move. Fails on a foreign or changed claim.
    pub(super) async fn begin(
        self,
        kept: &Path,
        id: RemovedWorktreeId,
    ) -> io::Result<Option<SelectedCopy>> {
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
                let claim = HeldClaim::open(&kept, id)?;
                if let Self::Pending(expected) = self
                    && (expected != Some(claim.identity.folder)
                        || published.is_some()
                        || removing.is_some())
                {
                    return Err(changed());
                }
                if published.is_some() && removing.is_some() {
                    return Err(changed());
                }
                check_no_nested_mounts(&real_path(&kept)?)?;
                let mut children = Vec::new();
                let stage = super::folder_move::stage_name(id);
                for name in claim.directory(&kept)?.entry_names()? {
                    let name = name?;
                    let path = kept.join(&name);
                    if name == COPY_IDENTITY || marker_leftover(&name) {
                        continue;
                    }
                    if (path == tree && published.is_some())
                        || (path == deleting && removing.is_some())
                    {
                        continue;
                    }
                    let child = if name == OsStr::new(&stage) {
                        claim.identity.hold_stage(&path)?
                    } else if matches!(
                        name.to_str(),
                        Some(
                            KEPT_RECORD_ENTRY
                                | KEPT_REF_STORE_ENTRY
                                | KEPT_LFS_ENTRY
                                | KEPT_OBJECTS_ENTRY
                        )
                    ) {
                        HeldFolder::open_stored(&kept, &path)?
                    } else {
                        return Err(changed());
                    };
                    children.push((path, child));
                }
                for (path, child) in &children {
                    child.require_named_entry(path)?;
                }
                if let Some(entry) = published.as_ref().or(removing.as_ref()) {
                    let path = if published.is_some() {
                        &tree
                    } else {
                        &deleting
                    };
                    let held = HeldFolder::open_stored(&kept, path)?;
                    if !entry.is_folder
                        || entry.identity != claim.identity.copy
                        || held.identity()? != entry.identity
                    {
                        return Err(changed());
                    }
                    claim.verify(&kept)?;
                    held.require_named_entry(path)?;
                    if published.is_some() {
                        rename_without_replacing(&tree, &deleting)?;
                    }
                    held.require_named_entry(&deleting)?;
                    children.push((deleting, held));
                }
                claim.verify(&kept)?;
                Ok(Some(SelectedCopy { claim, children }))
            })
            .await,
        )
    }
}

impl SelectedCopy {
    /// Remove only entries held under the original claim. Take the marker last
    /// so an interrupted deletion can be retried without trusting a name alone.
    pub(super) async fn remove(self, kept: &Path) -> io::Result<()> {
        let kept = kept.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let Self { claim, children } = self;
                claim.verify(&kept)?;
                for (path, child) in &children {
                    child.require_named_entry(path)?;
                }
                for name in claim.directory(&kept)?.entry_names()? {
                    let name = name?;
                    let path = kept.join(&name);
                    if name == COPY_IDENTITY || children.iter().any(|(entry, _)| entry == &path) {
                        continue;
                    }
                    if !marker_leftover(&name) {
                        return Err(changed());
                    }
                    let removed = claim.folder.remove_atomic_leftover_while(
                        &kept,
                        Path::new(&name),
                        is_marker,
                        || {
                            claim.verify(&kept)?;
                            Ok(true)
                        },
                    )?;
                    if !removed && entry_identity(&path).none_if_missing()?.is_some() {
                        return Err(changed());
                    }
                }
                let stage = super::folder_move::stage_name(claim.identity.id);
                for (path, child) in children {
                    claim.verify(&kept)?;
                    if path.file_name() == Some(OsStr::new(&stage)) {
                        child.remove_copy_stage(&path)?;
                    } else {
                        child.remove_tree(&path, None)?;
                    }
                }
                for entry in claim.directory(&kept)?.entry_names()? {
                    if entry? != COPY_IDENTITY {
                        return Err(changed());
                    }
                }
                if !claim.folder.remove_regular_file_while(
                    &kept,
                    Path::new(COPY_IDENTITY),
                    claim.marker.file(),
                    || {
                        claim.verify(&kept)?;
                        Ok(true)
                    },
                )? {
                    return Err(changed());
                }
                drop(claim.marker);
                claim
                    .parent
                    .require_named_entry(kept.parent().ok_or_else(changed)?)?;
                claim.folder.remove_empty(&kept)
            })
            .await,
        )
    }
}
