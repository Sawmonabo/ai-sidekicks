//! The put-back can lose its connection before the database acknowledges its mark.
//! Keep the exact directory and lock identities with the kept copy as they are created.
//! An empty directory or a Git lock alone never authorizes removal.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{
    EntryIdentity, HeldFolder, RegularFileOpen, create_new_file, entry_identity, flush_open_file,
    open_regular_file, remove_regular_file, rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::placement::Placement;
use super::record::{numbered_record_name, sanitize_record_name};
use super::undo::PutBackUndoError;
use super::{PutBackMark, restored_folder};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::kept_copy::identity::{CopyIdentity, folder_identity};
use crate::git::worktree::kept_copy::original::{EntryStamp, same_file};
use crate::git::worktree::kept_copy::{KEPT_RECORD_ENTRY, KEPT_TREE_ENTRY};
use crate::git::worktree::reads::{
    INITIALIZING_LOCK, RECORD_LOCK_FILE_NAME, parse_git_file, read_pointer_here,
};
use crate::git::worktree::risks::has_modules;
use crate::git::worktree::stale_record::{KeptRecord, StaleRecordError, StaleRecordTools, at};

// The lock has a private name until its identity is durable.
const STAGED_LOCK: &str = ".put-back-lock";

/// The target and optional Git record reserved by this attempt. The row supplies
/// both parents, so the evidence contains no paths a later deletion could follow.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct NameClaims {
    pub(super) placement: Option<Placement>,
    target: EntryStamp,
    target_number: u32,
    record: Option<RecordClaim>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct RecordClaim {
    folder: EntryStamp,
    // None identifies the original record in the kept row, never a caller-supplied path.
    number: Option<u64>,
    lock: Option<ClaimedLock>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct ClaimedLock {
    stamp: EntryStamp,
    temporary: bool,
}

/// The name reservation retained by a single put-back.
pub(in super::super) struct Reservation {
    pub(super) kept: PathBuf,
    pub(super) copy: CopyIdentity,
}

pub(super) fn changed() -> io::Error {
    io::Error::other("the put-back's folder or Git record changed")
}

impl Reservation {
    /// Takes a free checkout name and records its identity. Fails on a busy name,
    /// a changed copy or a failed write. Never adopts a pre-existing directory.
    pub(in super::super) async fn take_target(
        kept: &Path,
        id: RemovedWorktreeId,
        target: &Path,
        number: u32,
    ) -> io::Result<Self> {
        let kept = kept.to_path_buf();
        let target = target.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let copy = CopyIdentity::read(&kept, id)?;
                copy.require_captured_tree(&kept)?;
                // The row owner settled any marked attempt before retrying
                // a retained copy from a completed, now unreadable put-back.
                if copy.names.is_some_and(|names| names.placement.is_none()) {
                    return Err(changed());
                }
                let parent = target.parent().ok_or_else(changed)?;
                let owner = HeldFolder::open_stored(parent, parent)?;
                let next =
                    Self::create_folder(&copy, &kept, &owner, &target, |stamp| NameClaims {
                        placement: None,
                        target: stamp,
                        target_number: number,
                        record: None,
                    })?;
                Ok(Self { kept, copy: next })
            })
            .await,
        )
    }

    // Hold the created directory through the claim write. A later lookup
    // supplies the change time and size only for that same directory.
    fn create_folder(
        copy: &CopyIdentity,
        kept: &Path,
        owner: &HeldFolder,
        path: &Path,
        claim: impl FnOnce(EntryStamp) -> NameClaims,
    ) -> io::Result<CopyIdentity> {
        let parent = path.parent().ok_or_else(changed)?;
        let folder = owner.create_held_child(parent, path.file_name().ok_or_else(changed)?)?;
        let stamp = EntryStamp::folder(path);
        let observed = stamp.as_ref().ok().copied();
        let saved = stamp.and_then(|stamp| {
            if stamp.identity != folder.identity()? {
                return Err(changed());
            }
            owner.require_named_entry(parent)?;
            let mut next = *copy;
            next.names = Some(claim(stamp));
            next.update(kept, copy)?;
            Ok(next)
        });
        saved.map_err(|error| {
            let cleanup = owner.require_named_entry(parent).and_then(|()| {
                if let Some(stamp) = observed
                    && directory_stamp(path)? != Some(stamp)
                {
                    return Ok(());
                }
                folder.remove_empty(path)
            });
            CleanupFailures::new(
                error,
                cleanup.err().into_iter().collect(),
                "claiming the put-back directory",
            )
            .into_io_error()
        })
    }

    /// A previously numbered record may now have a lower number free. Give the
    /// original name priority only in the same repository at the same checkout.
    pub(super) fn preferred_record<'a>(
        &self,
        original: &'a Path,
        parent: &Path,
    ) -> Option<&'a str> {
        if self.copy.names?.target_number != 0 || original.parent()? != parent {
            return None;
        }
        let name = original.file_name()?.to_str()?;
        (sanitize_record_name(name) == name).then_some(name)
    }

    /// Takes the free Git record under the repository hold. Fails if occupied,
    /// or if the directory or its reservation cannot be written.
    pub(in super::super) async fn take_record(
        &mut self,
        owner: Arc<HeldFolder>,
        path: &Path,
        number: Option<u64>,
    ) -> io::Result<()> {
        let path = path.to_path_buf();
        let kept = self.kept.clone();
        let copy = self.copy;
        self.copy = joined(
            tokio::task::spawn_blocking(move || {
                let mut names = copy.names.ok_or_else(changed)?;
                Self::create_folder(&copy, &kept, &owner, &path, |folder| {
                    names.record = Some(RecordClaim {
                        folder,
                        number,
                        lock: None,
                    });
                    names
                })
            })
            .await,
        )?;
        Ok(())
    }

    /// Only the top-level links are rewritten. A submodule's Git file can
    /// point into the old record and its config can point back into the old
    /// tree. Refuse relocation before marking or moving any retained bytes.
    pub(super) async fn require_nested_links(
        &self,
        target: &Path,
        record: &Path,
    ) -> io::Result<()> {
        let copy = self.copy;
        let kept = self.kept.clone();
        let target = target.to_owned();
        let record = record.to_owned();
        let check = tokio::task::spawn_blocking(move || {
            copy.require_captured_tree(&kept)?;
            let tree = kept.join(KEPT_TREE_ENTRY);
            if copy.names.ok_or_else(changed)?.target_number == 0 {
                let bytes = read_pointer_here(&tree.join(GIT_ENTRY_NAME))?.ok_or_else(changed)?;
                let named =
                    parse_git_file(&target.join(GIT_ENTRY_NAME), &bytes)?.ok_or_else(changed)?;
                if named.file_name() == record.file_name()
                    && real_location(&named)? == real_location(&record)?
                {
                    return Ok(());
                }
            }
            let unsafe_move = || {
                io::Error::other(
                    "Nested Git data requires the original worktree and Git record names.",
                )
            };
            if has_modules(&kept.join(KEPT_RECORD_ENTRY))? {
                return Err(unsafe_move());
            }
            let walk = WalkBuilder::new(&tree)
                .standard_filters(false)
                .follow_links(false)
                .build();
            let marker = OsStr::new(GIT_ENTRY_NAME);
            for entry in walk {
                let entry = entry.map_err(io::Error::other)?;
                if entry.depth() > 1 && entry.file_name().eq_ignore_ascii_case(marker) {
                    return Err(unsafe_move());
                }
            }
            Ok(())
        });
        joined(check.await)
    }

    /// Stages the lock as a regular file in the identified directory. Returns whether
    /// it is temporary. Fails on a changed folder or a failed read, write or rename.
    pub(in super::super) async fn lock(&mut self, record: &Path) -> io::Result<bool> {
        let path = record.to_path_buf();
        let kept = self.kept.clone();
        let copy = self.copy;
        let (staged, temporary) = joined(
            tokio::task::spawn_blocking(move || {
                let mut next = copy;
                let claims = next.names.as_mut().ok_or_else(changed)?;
                let claim = claims.record.as_mut().ok_or_else(changed)?;
                if EntryStamp::folder(&path)? != claim.folder {
                    return Err(changed());
                }
                let source = kept.join(KEPT_RECORD_ENTRY);
                folder_identity(&source)?;
                let lock = open_regular_file(&source, Path::new(RECORD_LOCK_FILE_NAME))?;
                let staged = path.join(STAGED_LOCK);
                let mut file = create_new_file(&staged, 0o600)?;
                let identity = sidekicks_platforms::open_file_identity(&file)?;
                let folder_id = claim.folder.identity;
                let result = (|| {
                    let temporary = match lock {
                        RegularFileOpen::Gone => {
                            file.write_all(INITIALIZING_LOCK)?;
                            true
                        }
                        RegularFileOpen::Opened(mut source) => {
                            io::copy(&mut source, &mut file)?;
                            false
                        }
                        RegularFileOpen::SpecialFile | RegularFileOpen::Link => {
                            return Err(changed());
                        }
                    };
                    flush_open_file(&file)?;
                    drop(file);
                    let stamp = EntryStamp::regular(&staged)?;
                    if stamp.identity != identity || folder_identity(&path)? != folder_id {
                        return Err(changed());
                    }
                    claim.lock = Some(ClaimedLock { stamp, temporary });
                    claim.folder = EntryStamp::folder(&path)?;
                    Ok(temporary)
                })();
                let temporary = result.and_then(|temporary| {
                    next.update(&kept, &copy)?;
                    Ok(temporary)
                });
                if temporary.is_err() && EntryStamp::regular(&staged)?.identity == identity {
                    remove_regular_file(&path, Path::new(STAGED_LOCK))?;
                    if folder_identity(&path)? == folder_id {
                        fs::remove_dir(&path)?;
                    }
                }
                Ok((next, temporary?))
            })
            .await,
        )?;
        self.copy = staged;
        let path = record.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let claim = staged
                    .names
                    .and_then(|names| names.record)
                    .ok_or_else(changed)?;
                let source = path.join(STAGED_LOCK);
                if EntryStamp::folder(&path)? != claim.folder
                    || Some(EntryStamp::regular(&source)?) != claim.lock.map(|lock| lock.stamp)
                {
                    return Err(changed());
                }
                rename_without_replacing(&source, &path.join(RECORD_LOCK_FILE_NAME))
            })
            .await,
        )?;
        Ok(temporary)
    }

    /// Opens the name for exclusive placement only after the mark is durable.
    /// Returns the expected tree. Fails on replaced reservations.
    pub(super) async fn release_target(
        &self,
        target: &Path,
        record: &Path,
    ) -> io::Result<EntryIdentity> {
        let copy = self.copy;
        let names = copy.names.ok_or_else(changed)?;
        let kept = self.kept.clone();
        let target = target.to_owned();
        let record = record.to_owned();
        joined(
            tokio::task::spawn_blocking(move || {
                let claim = names.record.ok_or_else(changed)?;
                copy.require_captured_tree(&kept)?;
                claim.require_lock(&record, RECORD_LOCK_FILE_NAME)?;
                if EntryStamp::folder(&target)? != names.target {
                    return Err(changed());
                }
                fs::remove_dir(target)?;
                Ok(copy.copy)
            })
            .await,
        )
    }

    /// Removes the temporary lock after placement. Fails on a changed record or lock.
    pub(super) async fn unlock(&self, record: &Path) -> io::Result<()> {
        let claim = self
            .copy
            .names
            .and_then(|names| names.record)
            .ok_or_else(changed)?;
        let path = record.to_path_buf();
        joined(
            tokio::task::spawn_blocking(move || {
                let before = claim.require_lock(&path, RECORD_LOCK_FILE_NAME)?;
                if !initializing_lock(&path)?
                    || claim.require_lock(&path, RECORD_LOCK_FILE_NAME)? != before
                {
                    return Err(changed());
                }
                remove_regular_file(&path, Path::new(RECORD_LOCK_FILE_NAME))
            })
            .await,
        )
    }

    /// Removes an unmarked attempt's own names, retaining any cleanup failure.
    pub(super) async fn abandon(
        &self,
        target: &Path,
        record: Option<&Path>,
    ) -> Vec<PutBackUndoError> {
        self.finish(Some((target, record)))
            .await
            .err()
            .map(|source| PutBackUndoError::File {
                path: target.to_path_buf(),
                source,
            })
            .into_iter()
            .collect()
    }

    /// Releases an unmarked reservation. Before the mark, removes the exact
    /// empty directories and lock this attempt created. Fails on a filesystem error.
    pub(super) async fn finish(&self, abandoned: Option<(&Path, Option<&Path>)>) -> io::Result<()> {
        let names =
            abandoned.map(|(target, record)| (target.to_path_buf(), record.map(Path::to_path_buf)));
        let copy = self.copy;
        let kept = self.kept.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                copy.require_captured_tree(&kept)?;
                if let Some((target, record)) = names {
                    copy.names
                        .ok_or_else(changed)?
                        .remove(&kept, &target, record.as_deref())?;
                }
                let mut next = copy;
                next.names = None;
                next.update(&kept, &copy)
            })
            .await,
        )
    }
}

// A missing or replaced name no longer belongs to the attempt. An actual stat
// failure still needs to reach the caller so that the claim can be retried.
fn directory_stamp(path: &Path) -> io::Result<Option<EntryStamp>> {
    entry_identity(path)
        .none_if_missing()?
        .filter(|entry| entry.is_folder)
        .as_ref()
        .map(EntryStamp::read)
        .transpose()
}

impl NameClaims {
    pub(super) fn owns_record(&self, identity: EntryIdentity) -> bool {
        self.record
            .is_some_and(|record| record.folder.identity == identity)
    }

    pub(super) fn require_lock(&self, record: &Path) -> io::Result<()> {
        let claim = self.record.ok_or_else(changed)?;
        let lock = claim.lock.ok_or_else(changed)?;
        let before = claim.require_lock(record, RECORD_LOCK_FILE_NAME)?;
        if lock.temporary && !initializing_lock(record)?
            || claim.require_lock(record, RECORD_LOCK_FILE_NAME)? != before
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn remove_empty_target(&self, target: &Path) -> io::Result<()> {
        if directory_stamp(target)? == Some(self.target) {
            let held = HeldFolder::open_stored(target, target)?;
            if directory_stamp(target)? == Some(self.target) {
                held.remove_empty(target)?;
            }
        }
        Ok(())
    }

    fn remove(self, kept: &Path, target: &Path, record: Option<&Path>) -> io::Result<()> {
        if let (Some(record), Some(claim)) = (record, self.record) {
            claim.remove(kept, record)?;
        }
        self.remove_empty_target(target)
    }
}

fn initializing_lock(path: &Path) -> io::Result<bool> {
    let RegularFileOpen::Opened(file) = open_regular_file(path, Path::new(RECORD_LOCK_FILE_NAME))?
    else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.take(INITIALIZING_LOCK.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == INITIALIZING_LOCK)
}

impl RecordClaim {
    fn require_lock(self, path: &Path, name: &str) -> io::Result<EntryStamp> {
        let lock = self.lock.ok_or_else(changed)?;
        if folder_identity(path)? != self.folder.identity {
            return Err(changed());
        }
        let current = EntryStamp::regular(&path.join(name))?;
        if current.identity != lock.stamp.identity {
            return Err(changed());
        }
        Ok(current)
    }

    fn remove(self, kept: &Path, path: &Path) -> io::Result<()> {
        let Some(folder) = directory_stamp(path)? else {
            return Ok(());
        };
        if folder.identity != self.folder.identity {
            return Ok(());
        }
        let mut entries = fs::read_dir(path)?;
        let first = entries.next().transpose()?;
        if entries.next().transpose()?.is_some() {
            return Ok(());
        }
        if let Some(entry) = first {
            let Some(lock) = self.lock else {
                return Ok(());
            };
            let Some(candidate) = entry_identity(&entry.path()).none_if_missing()? else {
                return Ok(());
            };
            if !candidate.metadata.is_file() || candidate.identity != lock.stamp.identity {
                return Ok(());
            }
            let before = EntryStamp::read(&candidate)?;
            // The publish rename can advance the lock's and directory's status times.
            // Validate the same inode and its bytes under the published name.
            let name = if entry.file_name() == STAGED_LOCK {
                if before != lock.stamp {
                    return Ok(());
                }
                STAGED_LOCK
            } else if entry.file_name() == RECORD_LOCK_FILE_NAME {
                let relative = Path::new(RECORD_LOCK_FILE_NAME);
                let same = if lock.temporary {
                    initializing_lock(path)?
                } else {
                    same_file(path, &kept.join(KEPT_RECORD_ENTRY), relative)?
                };
                if !same {
                    return Ok(());
                }
                RECORD_LOCK_FILE_NAME
            } else {
                return Ok(());
            };
            if EntryStamp::folder(path)? != folder || self.require_lock(path, name)? != before {
                return Err(changed());
            }
            remove_regular_file(path, Path::new(name))?;
        } else if folder != self.folder {
            return Ok(());
        }
        if folder_identity(path)? == self.folder.identity {
            fs::remove_dir(path)?;
        }
        Ok(())
    }
}

/// A committed database mark can outlive its acknowledgment. Undo only reservations
/// while the put-back has not entered placement, leaving their evidence until the mark
/// is cleared. Fails if the claim or any name cannot be checked or removed.
pub(super) async fn recover_placement(
    tools: StaleRecordTools<'_>,
    mark: &PutBackMark,
    progress: &WorktreeCopy,
    _records: &KeyHold<'static, PathBuf>,
) -> io::Result<Option<(CopyIdentity, Placement)>> {
    let WorktreeCopy::PuttingBack {
        removed_worktree_id,
        ..
    } = progress
    else {
        return Err(changed());
    };
    let id = *removed_worktree_id;
    let copy = CopyIdentity::recover(&mark.kept_folder, id)
        .await?
        .ok_or_else(changed)?;
    let record = &mark.record_folder;
    if tools
        .claims
        .is_live_tree_at(&mark.target_folder)
        .await
        .map_err(io::Error::other)?
        || tools
            .claims
            .is_record_being_restored(record, Some(id))
            .await
            .map_err(io::Error::other)?
    {
        return Err(changed());
    }
    if let Some(placement) = copy.names.and_then(|names| names.placement) {
        return Ok(Some((copy, placement)));
    }
    if tools.names_in_use.is_held(&mark.target_folder) || tools.names_in_use.is_held(record) {
        return Err(changed());
    }
    let mark = mark.clone();
    joined(
        tokio::task::spawn_blocking(move || {
            let kept = &mark.kept_folder;
            copy.require_captured_tree(kept)?;
            if let Some(names) = copy.names {
                names.remove(kept, &mark.target_folder, Some(&mark.record_folder))?;
                let mut next = copy;
                next.names = None;
                next.update(kept, &copy)?;
            }
            Ok(None)
        })
        .await,
    )
}

/// Removes only the names this kept row claimed before its mark, under the repository
/// hold. A live tree, a put-back or a replaced name stays in place. Returns false when
/// a temporary hold needs another pass. Fails on a read or cleanup error.
pub(crate) async fn remove_unmarked_names(
    tools: StaleRecordTools<'_>,
    target: KeptRecord<'_>,
    _records_hold: &KeyHold<'static, PathBuf>,
) -> Result<bool, StaleRecordError> {
    let kept = target.kept;
    let Some(copy) = CopyIdentity::recover(kept, target.id)
        .await
        .map_err(at(kept))?
    else {
        return Ok(true);
    };
    let Some(claims) = copy.names else {
        return Ok(true);
    };
    if claims.placement.is_some() {
        // A database mark or a completed put-back owns this placement.
        return Ok(true);
    }
    let checkout = if claims.target_number == 0 {
        target.original.to_path_buf()
    } else {
        restored_folder(target.original, claims.target_number)
    };
    let reservation = Reservation {
        kept: kept.to_path_buf(),
        copy,
    };
    if tools.names_in_use.is_held(&checkout) {
        return Ok(false);
    }
    if tools.claims.is_live_tree_at(&checkout).await? {
        return reservation
            .finish(None)
            .await
            .map(|()| true)
            .map_err(at(kept));
    }
    let record = if let Some(claim) = claims.record {
        let parent = target
            .record
            .parent()
            .ok_or_else(|| at(target.record)(changed()))?;
        let record = if let Some(number) = claim.number {
            let name = checkout
                .file_name()
                .ok_or_else(|| at(&checkout)(changed()))?;
            let base = sanitize_record_name(&name.to_string_lossy());
            parent.join(numbered_record_name(&base, number))
        } else {
            let name = reservation
                .preferred_record(target.record, parent)
                .ok_or_else(|| at(target.record)(changed()))?;
            parent.join(name)
        };
        if tools.names_in_use.is_held(&record) {
            return Ok(false);
        }
        if tools.claims.is_record_being_restored(&record, None).await? {
            return reservation
                .finish(None)
                .await
                .map(|()| true)
                .map_err(at(kept));
        }
        Some(record)
    } else {
        None
    };
    reservation
        .finish(Some((&checkout, record.as_deref())))
        .await
        .map(|()| true)
        .map_err(at(kept))
}
