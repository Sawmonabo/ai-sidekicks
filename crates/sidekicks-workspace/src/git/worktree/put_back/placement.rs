//! A marked put-back retains its reservations. Record the landing and each
//! pointer authorization before publishing them, including on another volume.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, entry_identity, file_mode_of,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::mutex_lock::lock;

use super::record::{
    BranchStore, COMMONDIR_TEXT, LinkingFiles, TakenRecord, WrittenRecord, write_new_link,
};
use super::unmarked_names::{Reservation, changed};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::{index_lock_path, joined};
use crate::git::worktree::kept_copy::identity::{ChildFolderIdentity, CopyIdentity};
use crate::git::worktree::kept_copy::original::{EntryStamp, RecordLinks};
use crate::git::worktree::kept_copy::saved_state::record::{Claim, LooseHead, Stages, Writes};
use crate::git::worktree::kept_copy::{
    FILE_WATCH_FOLDER, KEPT_RECORD_ENTRY, KEPT_TREE_ENTRY, is_watch_entry, omitted_record_name,
};
use crate::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::links::read_link;
use crate::git::worktree::tree_records::ownership::link_facts;
use crate::git::worktree::tree_records::publication::staged_matches;

mod checkout;
pub(in super::super) use checkout::CleanupSource;
mod record;

/// Ownership after the database acknowledges the reservation.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Placement {
    pub(super) tree: DirectoryIdentity,
    pub(super) record: DirectoryIdentity,
    links: Option<RecordLinks>,
    writes: Writes,
    payload: Option<[u8; 32]>,
    refs_payload: Option<[u8; 32]>,
    temporary: bool,
    pub(super) refs: Option<ChildFolderIdentity>,
    pub(super) branch_store: BranchStore,
    pub(super) made_branch: bool,
    original: FileFacts,
    issued: Option<Pointer>,
    index: Option<Pointer>,
    ready: bool,
    retiring: Option<Retiring>,
}

// An interrupted unlink can leave either the selected prefix or that
// prefix without its final entry. No third state authorizes another unlink.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Retiring {
    refs: bool,
    before: [u8; 32],
    after: [u8; 32],
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct Pointer {
    staged: FileFacts,
    digest: [u8; 32],
}

/// The tree and record writers share the existing on-disk claim. Only
/// updating that one file is serialized, on their blocking threads.
#[derive(Clone)]
pub(super) struct PlacementWriter {
    kept: PathBuf,
    current: Arc<Mutex<CopyIdentity>>,
}

impl Reservation {
    /// Enter placement after acknowledgment, before making a branch or
    /// releasing the target. Fail if the retained names have changed.
    pub(super) async fn begin(
        &mut self,
        taken: &TakenRecord,
        temporary: bool,
    ) -> io::Result<PlacementWriter> {
        let kept = self.kept.clone();
        let record = taken.record_folder.clone();
        let branch_store = taken.branch_store;
        let copy = self.copy;
        self.copy = joined(
            tokio::task::spawn_blocking(move || {
                copy.require_captured_tree(&kept)?;
                let tree = kept.join(KEPT_TREE_ENTRY);
                let (original, _) = read_link(&tree, GIT_ENTRY_NAME)?;
                let selected = Placement {
                    tree: DirectoryIdentity::read(&tree)?,
                    record: DirectoryIdentity::read(&record)?,
                    links: None,
                    writes: Writes::default(),
                    payload: None,
                    refs_payload: None,
                    temporary,
                    original,
                    issued: None,
                    index: None,
                    ready: false,
                    retiring: None,
                    refs: None,
                    branch_store,
                    made_branch: false,
                };
                let mut next = copy;
                let names = next.names.as_mut().ok_or_else(changed)?;
                if selected.tree.identity != copy.copy
                    || !names.owns_record(selected.record.identity)
                    || original.identity != copy.pointer.identity
                {
                    return Err(changed());
                }
                names.placement = Some(selected);
                copy.require_captured_tree(&kept)?;
                next.update(&kept, &copy)?;
                Ok(next)
            })
            .await,
        )?;
        Ok(PlacementWriter {
            kept: self.kept.clone(),
            current: Arc::new(Mutex::new(self.copy)),
        })
    }
}

impl PlacementWriter {
    /// The latest proof after this attempt's claim writes.
    pub(super) fn claim(&self) -> CopyIdentity {
        *lock(&self.current)
    }

    fn update<T>(&self, change: impl FnOnce(&mut Placement) -> io::Result<T>) -> io::Result<T> {
        let mut current = lock(&self.current);
        let mut next = *current;
        let state = next
            .names
            .as_mut()
            .and_then(|names| names.placement.as_mut())
            .ok_or_else(changed)?;
        let result = change(state)?;
        next.update(&self.kept, &current)?;
        *current = next;
        Ok(result)
    }

    /// Save the branch only after its exclusive creation.
    pub(super) async fn made_branch(&self) -> io::Result<CopyIdentity> {
        let writer = self.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                writer.update(|state| {
                    state.made_branch = true;
                    Ok(())
                })
            })
            .await,
        )?;
        Ok(self.claim())
    }

    /// Renew only the previous config selected by this attempt. Fail if
    /// another write or a missing claim broke the sequence.
    pub(super) fn renew_config(
        &self,
        previous: Option<FileFacts>,
        current: FileFacts,
    ) -> io::Result<()> {
        self.update(|state| {
            if !state.branch_store.common.is_ambiguous() || state.branch_store.anchor != previous {
                return Err(changed());
            }
            state.branch_store.anchor = Some(current);
            Ok(())
        })
    }

    /// Record the private stage before writing any of its contents.
    /// Fails when the copy claim changes.
    pub(super) fn stage(&self, stage: ChildFolderIdentity) -> io::Result<()> {
        let mut current = lock(&self.current);
        *current = current.staging(&self.kept, stage)?;
        Ok(())
    }

    /// Select the new staged tree and its copied pointer before the rename.
    pub(super) fn copied(&self, path: &Path, expected: EntryIdentity) -> io::Result<()> {
        let tree = DirectoryIdentity::read(path)?;
        let (pointer, bytes) = read_link(path, GIT_ENTRY_NAME)?;
        let (original, kept) = read_link(&self.kept.join(KEPT_TREE_ENTRY), GIT_ENTRY_NAME)?;
        let mut current = lock(&self.current);
        let mut next = *current;
        let selected = next.stage.ok_or_else(changed)?;
        let state = next
            .names
            .as_mut()
            .and_then(|names| names.placement.as_mut())
            .ok_or_else(changed)?;
        if tree.identity != expected
            || original != state.original
            || bytes != kept
            || selected != ChildFolderIdentity::read(path)?
        {
            return Err(changed());
        }
        state.tree = tree;
        state.original = pointer;
        next.update(&self.kept, &current)?;
        *current = next;
        Ok(())
    }

    /// Keep each authorized stub or rebase file and separate refs directory
    /// in the same claim until all of Git's record is selected.
    pub(super) fn record(&self, entry: Claim) -> io::Result<()> {
        self.update(|state| match entry {
            Claim::Refs(identity) if state.refs.is_none() => {
                state.refs = Some(identity);
                Ok(())
            }
            other => state.writes.remember(other),
        })
    }

    /// Transfer the stage claim to the selected name before rewriting
    /// anything in the published tree. Refuse a replaced directory.
    pub(super) fn landed(&self, tree: &Path) -> io::Result<()> {
        let mut current = lock(&self.current);
        if current.stage.is_some() {
            *current = current.published(&self.kept, tree)?;
        }
        Ok(())
    }

    /// Bind the staged pointer to the selected destination and exact bytes.
    pub(super) fn issue(
        &self,
        tree: &Path,
        original: FileFacts,
        staged: FileFacts,
        contents: &str,
    ) -> io::Result<()> {
        self.update(|state| {
            if state.tree != DirectoryIdentity::read(tree)? || state.original != original {
                return Err(changed());
            }
            state.issued = Some(Pointer {
                staged,
                digest: Sha256::digest(contents.as_bytes()).into(),
            });
            Ok(())
        })
    }

    /// Recheck the record reservation before writing a child.
    pub(super) fn require_record(&self, record: &Path) -> io::Result<()> {
        let selected = lock(&self.current)
            .names
            .and_then(|names| names.placement)
            .ok_or_else(changed)?;
        if DirectoryIdentity::read(record)? != selected.record {
            return Err(changed());
        }
        Ok(())
    }

    // Internal creations only. A failed parent flush can follow a successful
    // claim rename. Roll back the file only if the old claim is still current.
    fn claim_created(
        &self,
        record: &Path,
        name: &Path,
        confirm: impl FnOnce(&mut Placement, Pointer) -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = HeldFolder::open_stored(record, record)?;
        let (file, facts) = parent
            .open_isolated_file(record, name)?
            .ok_or_else(changed)?;
        let selected = selected_file(&record.join(name), &file, facts)?;
        let prior = *lock(&self.current);
        let mut verified = None;
        let Err(failure) = self.update(|state| {
            parent.require_identity(record, state.record)?;
            confirm(state, selected)?;
            verified = Some(*state);
            Ok(())
        }) else {
            return Ok(());
        };
        let Some(selected_state) = verified else {
            return Err(failure);
        };
        let retract = || {
            let persisted = CopyIdentity::read(&self.kept, prior.id)?;
            let mut expected = prior;
            expected.names.as_mut().ok_or_else(changed)?.placement = Some(selected_state);
            if persisted == expected {
                return Ok(());
            }
            if persisted != prior
                || !parent.remove_regular_file_while(record, name, &file, || {
                    parent.require_identity(record, selected_state.record)?;
                    Ok(read_selection(record, name)? == Some(selected))
                })?
            {
                return Err(changed());
            }
            Ok(())
        };
        Err(CleanupFailures::new(
            failure,
            retract().err().into_iter().collect(),
            "recording the restored file",
        )
        .into_io_error())
    }

    /// Only the index actually created in the new record can be committed.
    pub(super) fn index(&self, record: &Path, facts: FileFacts) -> io::Result<()> {
        let name = index_lock_path(Path::new(INDEX_FILE_NAME));
        self.claim_created(record, &name, |state, selected| {
            if selected.staged != facts {
                return Err(changed());
            }
            state.index = Some(selected);
            Ok(())
        })
    }

    /// Retain the two links created by this attempt before Git changes HEAD.
    pub(super) async fn links(
        &self,
        written: WrittenRecord<'_>,
        linking: &LinkingFiles,
        common: EntryIdentity,
    ) -> io::Result<()> {
        let expected = linking.record_gitdir.clone();
        written
            .run(self, move |writer, written| {
                let record = written.folder;
                let name = Path::new(RECORD_GITDIR_FILE_NAME);
                writer.require_record(record)?;
                let backlink = write_new_link(&record.join(name), expected.as_bytes())?;
                writer.claim_created(record, name, |state, selected| {
                    let links = RecordLinks::read(record)?;
                    let (gitdir, contents) = read_link(record, RECORD_GITDIR_FILE_NAME)?;
                    let (directory, text) = read_link(record, RECORD_COMMONDIR_FILE_NAME)?;
                    if gitdir.identity != backlink
                        || gitdir != selected.staged
                        || contents != expected.as_bytes()
                        || directory.identity != common
                        || text != COMMONDIR_TEXT
                    {
                        return Err(changed());
                    }
                    links.check(record, true)?;
                    state.links = Some(links);
                    Ok(())
                })
            })
            .await
    }

    /// Select the completed record while the checkout name is reserved.
    /// Reject a changed index, replacement link or unexpected owner.
    pub(super) async fn seal(
        &self,
        written: WrittenRecord<'_>,
        originals: Stages,
        head: Option<LooseHead>,
    ) -> io::Result<()> {
        written
            .run(self, move |writer, written| {
                writer.update(|state| {
                    let record = written.folder;
                    let payload = Payload::read(
                        record,
                        state.record,
                        Contents::BeforeUnlock(state.temporary),
                    )?;
                    if state.index != payload.locked_index()? {
                        return Err(changed());
                    }
                    state.links.ok_or_else(changed)?.check(record, true)?;
                    state.writes.verify(
                        record,
                        &writer.kept.join(KEPT_RECORD_ENTRY),
                        &originals,
                        head.as_ref(),
                        |name| {
                            payload
                                .entries
                                .iter()
                                .find(|child| child.relative == name)
                                .map(|child| child.stamp)
                        },
                    )?;
                    state.writes = Writes::default();
                    state.payload = Some(payload.digest);
                    state.refs_payload = match (written.refs, state.refs) {
                        (Some(path), Some(expected))
                            if ChildFolderIdentity::read(path)? == expected =>
                        {
                            Some(Payload::read(path, expected.folder, Contents::Refs)?.digest)
                        }
                        (None, None) => None,
                        _ => return Err(changed()),
                    };
                    Ok(())
                })
            })
            .await
    }

    /// Compare the record to its original selection before exposure or refresh.
    pub(super) async fn verify(&self, written: WrittenRecord<'_>) -> io::Result<CopyIdentity> {
        written
            .run(self, |writer, written| {
                let copy = writer.claim();
                copy.require_captured_tree(&writer.kept)?;
                let state = copy
                    .names
                    .and_then(|names| names.placement)
                    .ok_or_else(changed)?;
                if state.written(written)?.locked_index()? != state.index {
                    return Err(changed());
                }
                Ok(copy)
            })
            .await
    }

    /// Only the exclusive index lock is an output of refresh. Check every
    /// other payload against the pre-refresh selection before taking it.
    pub(super) async fn refreshed(&self, written: WrittenRecord<'_>) -> io::Result<()> {
        written
            .run(self, |writer, written| {
                writer.update(|state| {
                    let index = state.written(written)?.locked_index()?;
                    if index.is_some() != state.index.is_some() {
                        return Err(changed());
                    }
                    state.index = index;
                    Ok(())
                })
            })
            .await
    }

    /// Publish the selected index without replacing any existing name and
    /// bind the tree pointer's final status time before unlocking.
    pub(super) async fn ready(
        &self,
        tree: &Path,
        written: WrittenRecord<'_>,
        pointer: FileFacts,
    ) -> io::Result<Placement> {
        let tree = tree.to_owned();
        written
            .run(self, move |writer, written| {
                writer.update(|state| {
                    if state.written(written)?.locked_index()? != state.index
                        || state.pointer(&tree)?.identity != pointer.identity
                        || link_facts(&tree, GIT_ENTRY_NAME)? != Some(pointer)
                    {
                        return Err(changed());
                    }
                    if let Some(index) = state.index {
                        written.publish_index(state.record, index.staged.identity)?;
                        let after = read_selection(written.folder, Path::new(INDEX_FILE_NAME))?
                            .ok_or_else(changed)?;
                        if !after.published_from(index) {
                            return Err(changed());
                        }
                        state.index = Some(after);
                    }
                    state.issued.as_mut().ok_or_else(changed)?.staged = pointer;
                    state.ready = true;
                    Ok(*state)
                })
            })
            .await
    }
}

impl Placement {
    /// Only a saved index has a stat cache to refresh.
    pub(super) fn has_index(self) -> bool {
        self.index.is_some()
    }

    fn written(self, record: WrittenRecord<'_>) -> io::Result<Payload> {
        let payload = Payload::read(
            record.folder,
            self.record,
            Contents::BeforeUnlock(self.temporary),
        )?;
        if self.payload != Some(payload.digest) || self.retiring.is_some() {
            return Err(changed());
        }
        self.links.ok_or_else(changed)?.check(record.folder, true)?;
        match (record.refs, self.refs) {
            (Some(path), Some(expected)) if ChildFolderIdentity::read(path)? == expected => {
                let current = Payload::read(path, expected.folder, Contents::Refs)?;
                if Some(current.digest) != self.refs_payload {
                    return Err(changed());
                }
            }
            (None, None) => (),
            _ => return Err(changed()),
        }
        Ok(payload)
    }

    /// Check the original or a replacement authorized before its rename.
    /// Return a fresh stamp only while the linked file is still that file.
    pub(super) fn pointer(self, tree: &Path) -> io::Result<EntryStamp> {
        let (facts, bytes) = read_link(tree, GIT_ENTRY_NAME)?;
        if (self.ready || facts != self.original)
            && !self.issued.is_some_and(|issued| {
                (if self.ready {
                    issued.staged == facts
                } else {
                    staged_matches(issued.staged, facts)
                }) && issued.digest == <[u8; 32]>::from(Sha256::digest(&bytes))
            })
        {
            return Err(changed());
        }
        let stamp = EntryStamp::regular(&tree.join(GIT_ENTRY_NAME))?;
        if stamp.identity != facts.identity
            || self.tree != DirectoryIdentity::read(tree)?
            || read_link(tree, GIT_ENTRY_NAME)? != (facts, bytes)
        {
            return Err(changed());
        }
        Ok(stamp)
    }
}

/// A selection from one sorted record walk. Persist its digest, never
/// names from Git. Keep the individual stamps during checked removal.
pub(in super::super) struct Payload {
    folder: HeldFolder,
    identity: DirectoryIdentity,
    entries: Vec<Child>,
    index: Option<(bool, Pointer)>,
    digest: [u8; 32],
}

struct Child {
    relative: PathBuf,
    stamp: EntryStamp,
    prefix: [u8; 32],
    bytes: Option<[u8; 32]>,
}

impl Pointer {
    fn published_from(self, staged: Self) -> bool {
        self.digest == staged.digest && staged_matches(staged.staged, self.staged)
    }
}

// Bind the exact file, bytes and mode, including across the lock's final rename.
fn read_selection(folder: &Path, relative: &Path) -> io::Result<Option<Pointer>> {
    let held = HeldFolder::open_stored(folder, folder)?;
    let Some((file, staged)) = held.open_isolated_file(folder, relative)? else {
        return Ok(None);
    };
    selected_file(&folder.join(relative), &file, staged).map(Some)
}

fn selected_file(path: &Path, file: &File, staged: FileFacts) -> io::Result<Pointer> {
    let mode = file_mode_of(file)?;
    let mut digest = Sha256::new();
    digest.update(mode.to_le_bytes());
    digest.update(checked_file_digest(file, staged, mode)?.ok_or_else(changed)?);
    if EntryStamp::regular(path)?.identity != staged.identity {
        return Err(changed());
    }
    Ok(Pointer {
        staged,
        digest: digest.finalize().into(),
    })
}

#[derive(Clone, Copy)]
enum Contents {
    BeforeUnlock(bool),
    BeforeRemoval(bool),
    Refs,
    Checkout,
    CleanupRecord,
}

impl Payload {
    fn locked_index(&self) -> io::Result<Option<Pointer>> {
        match self.index {
            Some((true, index)) => Ok(Some(index)),
            None => Ok(None),
            _ => Err(changed()),
        }
    }

    fn read(root: &Path, identity: DirectoryIdentity, contents: Contents) -> io::Result<Self> {
        let folder = HeldFolder::open_stored(root, root)?;
        folder.require_identity(root, identity)?;
        let mut digest = Sha256::new();
        let mut entries = Vec::new();
        let mut index = None;
        let mut index_entry = None;
        let index_lock = index_lock_path(Path::new(INDEX_FILE_NAME));
        let walk = WalkBuilder::new(root)
            .standard_filters(false)
            .follow_links(false)
            .sort_by_file_name(OsStr::cmp)
            .filter_entry(move |item| {
                // A live watcher owns its socket and cookies. Leave them out
                // of publication, and refuse removal while they remain.
                !matches!(contents, Contents::BeforeUnlock(_))
                    || item.depth() != 1
                    || !item.path().parent().is_some_and(|parent| {
                        matches!(is_watch_entry(parent, item.file_name()), Ok(true))
                    })
            })
            .build();
        for item in walk {
            let item = item.map_err(io::Error::other)?;
            if item.depth() == 0 {
                continue;
            }
            let path = item.path();
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            if item.depth() == 1 {
                if matches!(contents, Contents::Checkout)
                    && checkout::is_pointer(root, item.file_name())?
                {
                    // Cleanup keeps the reciprocal link until the children are gone.
                    continue;
                }
                if matches!(
                    contents,
                    Contents::BeforeRemoval(_) | Contents::CleanupRecord
                ) && is_watch_entry(root, item.file_name())?
                {
                    if omitted_record_name(root, item.file_name())? != Some(FILE_WATCH_FOLDER) {
                        return Err(changed());
                    }
                    let child = HeldFolder::open_stored(root, path)?;
                    if child.entry_names()?.next().transpose()?.is_some() {
                        return Err(changed());
                    }
                    entries.push(Child {
                        relative: relative.to_owned(),
                        stamp: EntryStamp::folder(path)?,
                        prefix: digest.clone().finalize().into(),
                        bytes: None,
                    });
                    continue;
                }
                if !matches!(contents, Contents::Refs | Contents::Checkout)
                    && (relative == Path::new(INDEX_FILE_NAME) || relative == index_lock)
                {
                    let selected = read_selection(root, relative)?.ok_or_else(changed)?;
                    let stamp = EntryStamp::regular(path)?;
                    if index.is_some() || stamp.identity != selected.staged.identity {
                        return Err(changed());
                    }
                    index = Some((relative == index_lock, selected));
                    index_entry = Some((relative.to_owned(), stamp, selected.digest));
                    continue;
                }
                if matches!(
                    contents,
                    Contents::BeforeRemoval(true) | Contents::BeforeUnlock(true)
                ) && relative == Path::new(RECORD_LOCK_FILE_NAME)
                {
                    continue;
                }
            }
            let prefix = digest.clone().finalize().into();
            let bytes = relative.as_os_str().as_encoded_bytes();
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
            let entry = entry_identity(path)?;
            let stamp = EntryStamp::read(&entry)?;
            let mut expected_bytes = None;
            if entry.metadata.is_file() {
                let parent = path.parent().ok_or_else(changed)?;
                let held = HeldFolder::open_stored(root, parent)?;
                let (file, mut facts) = held
                    .open_isolated_file(parent, Path::new(item.file_name()))?
                    .ok_or_else(changed)?;
                if facts.identity != entry.identity {
                    return Err(changed());
                }
                let mode = file_mode_of(&file)?;
                digest.update(mode.to_le_bytes());
                let shared_index = item.depth() == 1
                    && !matches!(contents, Contents::Refs | Contents::Checkout)
                    && relative
                        .to_str()
                        .and_then(|name| name.strip_prefix("sharedindex."))
                        .and_then(|suffix| GitObjectId::new(suffix.to_owned()))
                        .is_some();
                if matches!(contents, Contents::Checkout | Contents::CleanupRecord) {
                    let selected = selected_file(path, &file, facts)?;
                    digest.update(selected.digest);
                    expected_bytes = Some(selected.digest);
                } else if shared_index || entry.metadata.permissions().readonly() {
                    // Flushing a read-only file can change its attribute time.
                    // Git can touch a shared index just by reading it. Bind
                    // the bytes, mode and identity through either change.
                    digest.update(checked_file_digest(&file, facts, mode)?.ok_or_else(changed)?);
                    facts.changed = 0;
                    if shared_index {
                        facts.modified = 0;
                    }
                }
                digest.update(serde_json::to_vec(&facts).map_err(io::Error::other)?);
            } else if entry.is_folder {
                // Removing a child changes its parent's size and ctime.
                // Keep the directory generation stable across that transition.
                let directory = DirectoryIdentity::read(path)?;
                if directory.identity != stamp.identity {
                    return Err(changed());
                }
                digest.update(serde_json::to_vec(&directory).map_err(io::Error::other)?);
            } else if entry.metadata.is_symlink() {
                if matches!(contents, Contents::Checkout | Contents::CleanupRecord) {
                    let target = std::fs::read_link(path)?;
                    if EntryStamp::read(&entry_identity(path)?)? != stamp {
                        return Err(changed());
                    }
                    let bytes = target.as_os_str().as_encoded_bytes();
                    let target = Sha256::digest(bytes);
                    digest.update(target);
                    expected_bytes = Some(target.into());
                }
                digest.update(serde_json::to_vec(&stamp).map_err(io::Error::other)?);
            } else {
                return Err(changed());
            }
            entries.push(Child {
                relative: relative.to_owned(),
                stamp,
                prefix,
                bytes: expected_bytes,
            });
        }
        folder.require_identity(root, identity)?;
        let digest = digest.finalize().into();
        if let Some((relative, stamp, bytes)) = index_entry {
            entries.push(Child {
                relative,
                stamp,
                prefix: digest,
                bytes: Some(bytes),
            });
        }
        Ok(Self {
            folder,
            identity,
            entries,
            index,
            digest,
        })
    }

    /// Recheck every selected child under the same parent on the owning
    /// disk. Any extra child prevents the final empty-directory removal.
    pub(super) fn remove(
        mut self,
        root: &Path,
        kept: &Path,
        copy: &mut CopyIdentity,
        refs: bool,
    ) -> io::Result<()> {
        let mut before = self.digest;
        self.remove_children(root, |prefix| {
            let mut next = *copy;
            let state = next
                .names
                .as_mut()
                .and_then(|names| names.placement.as_mut())
                .ok_or_else(changed)?;
            state.retiring = Some(Retiring {
                refs,
                before,
                after: prefix,
            });
            next.update(kept, copy)?;
            *copy = next;
            before = prefix;
            Ok(())
        })?;
        self.folder.remove_empty(root)
    }

    fn remove_children(
        &mut self,
        root: &Path,
        mut authorize: impl FnMut([u8; 32]) -> io::Result<()>,
    ) -> io::Result<()> {
        for Child {
            relative,
            stamp,
            prefix,
            bytes,
        } in self.entries.drain(..).rev()
        {
            authorize(prefix)?;
            self.folder.require_identity(root, self.identity)?;
            let path = root.join(&relative);
            let entry = entry_identity(&path)?;
            let parent = path.parent().ok_or_else(changed)?;
            let held = HeldFolder::open_stored(root, parent)?;
            let name = Path::new(path.file_name().ok_or_else(changed)?);
            if entry.is_folder && entry.identity == stamp.identity {
                let selected = HeldFolder::open_stored(root, &path)?;
                if entry_identity(&path)?.identity != stamp.identity {
                    return Err(changed());
                }
                selected.remove_empty(&path)?;
            } else if EntryStamp::read(&entry)? != stamp {
                return Err(changed());
            } else if entry.metadata.is_symlink() {
                held.remove_selected_link(parent, name, stamp.identity, || {
                    if let Some(expected) = bytes {
                        let target = std::fs::read_link(&path)?;
                        if Sha256::digest(target.as_os_str().as_encoded_bytes())[..] != expected {
                            return Err(changed());
                        }
                    }
                    if EntryStamp::read(&entry_identity(&path)?)? != stamp {
                        return Err(changed());
                    }
                    Ok(())
                })?;
            } else {
                let (file, facts) = held.open_isolated_file(parent, name)?.ok_or_else(changed)?;
                if facts.identity != stamp.identity
                    || !held.remove_regular_file_while(parent, name, &file, || {
                        if let Some(expected) = bytes
                            && selected_file(&path, &file, facts)?.digest != expected
                        {
                            return Ok(false);
                        }
                        Ok(EntryStamp::regular(&path)? == stamp)
                    })?
                {
                    return Err(changed());
                }
            }
        }
        self.folder.require_identity(root, self.identity)
    }
}

impl Placement {
    /// Keep the record, index, links and external refs selected before
    /// unlock through the last Git read. Reject a changed payload.
    pub(super) async fn finish(
        self,
        record: WrittenRecord<'_>,
        writer: &PlacementWriter,
    ) -> io::Result<()> {
        record
            .run(writer, move |_, written| {
                if self.written(written)?.index != self.index.map(|index| (false, index)) {
                    return Err(changed());
                }
                Ok(())
            })
            .await
    }

    /// A published checkout can precede neither its record proof nor a
    /// started removal of that record.
    pub(super) fn can_return_tree(self) -> bool {
        self.payload.is_some() && self.retiring.is_none()
    }
}
