//! Recover interrupted reclaims and retire stale files under the original owner.
//! Keep shared Git temporaries. The sweep decides which loose objects need packing.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::wsl::GuestFolders;
use sidekicks_platforms::{StageSelection, entry_identity};
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::removal::StoredTree;
use tokio::time::Instant;

use super::pack_file::remaining;
use super::reclaim::{RECLAIM_PACK_PREFIX, temporary_name};
use super::storage::{
    SelectedFile, SweepStorage, fan_out_name, listed_entries, require_exact_name, select_child,
};
use super::{
    CapturePacking, PACK_EXTENSION, PACK_INDEX_EXTENSION, PACK_REVERSE_INDEX_EXTENSION,
    PACK_SEGMENT, PackingError,
};
use crate::git::turn_snapshot::capture_folder::{
    CAPTURES_SEGMENT, is_partial_capture_folder_name, is_scratch_index_file_name,
};
use crate::git::turn_snapshot::capture_steps::joined;

/// Longer than a capture and the longest Git operation allowed in the folder.
pub(super) const STALE_LEFTOVER_AGE: Duration = Duration::from_hours(1);

const TEMPORARY_OBJECT_PREFIX: &str = "tmp_obj_";

/// Only isolated names can be packed. A shared name also rules out folder-wide pruning.
#[derive(Default)]
pub(super) struct LooseObjects {
    pub(super) isolated: Vec<GitObjectId>,
    pub(super) shared: HashSet<GitObjectId>,
}

/// Clear the owner's stale partial folders even when the repository is gone.
/// Reject changes to the selected folder or its ancestry.
pub(super) fn clear_partial_capture_folders(
    owner: &StoredTree,
    guest: Option<&GuestFolders>,
) -> io::Result<()> {
    let captures = select_child(owner, CAPTURES_SEGMENT)?;
    if !captures.is_present() {
        return captures.verify();
    }
    let cutoff = stale_cutoff();
    let parent = captures.held()?;
    for entry in listed_entries(parent, captures.path())? {
        let name = entry?;
        if !is_partial_capture_folder_name(&name) {
            continue;
        }
        let path = captures.path().join(&name);
        let Some(entry) = entry_identity(&path).none_if_missing()? else {
            continue;
        };
        if !entry.is_folder || entry.metadata.modified()? > cutoff {
            continue;
        }
        let partial = captures.descendant(&path)?;
        if partial.is_present() {
            if let Some(guest) = guest {
                guest.verify()?;
            }
            require_exact_name(parent, captures.path(), &name)?;
            if partial.held()?.identity()? != entry.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if entry_identity(&path)?.metadata.modified()? <= cutoff {
                partial.remove()?;
            }
        }
    }
    captures.verify()
}

impl CapturePacking {
    /// Restore only an intact pair whose original name is free. Keep uncertain
    /// files and check independent candidates even if one recovery fails.
    pub(super) async fn recover_packs(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        pending: Vec<GitObjectId>,
    ) -> Result<(), PackingError> {
        let started = Instant::now();
        let mut failure = None;
        for id in pending {
            if remaining(started).is_zero() {
                return Err(PackingError::Folder(io::ErrorKind::TimedOut.into()));
            }
            let original = format!("{PACK_SEGMENT}-{}.{PACK_EXTENSION}", id.as_str());
            let name = temporary_name(Path::new(&original));
            let mut pair = match self
                .verify_pack(place, storage, name.into(), id, started)
                .await
            {
                Ok(pair) => pair,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };
            let selected = Arc::clone(storage);
            let restored = joined(
                self.folder_work
                    .run_blocking(move || {
                        pair.data.rename(&selected.packs, Path::new(&original), || {
                            selected.verify()?;
                            require_exact_name(
                                selected.packs.held()?,
                                selected.packs.path(),
                                pair.index.name.as_os_str(),
                            )?;
                            pair.index.verify(&selected.packs)
                        })
                    })
                    .await,
            );
            if let Err(error) = restored {
                failure.get_or_insert(PackingError::Folder(error));
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl SweepStorage {
    /// Release stale storage and list interrupted retirements for verification.
    /// Leave any uncertain data files alone, including a republished pack.
    pub(super) fn prepare(&self, run_began_at: SystemTime) -> io::Result<Vec<GitObjectId>> {
        let packs = &self.packs;
        let mut pending = Vec::new();
        for name in listed_entries(packs.held()?, packs.path())? {
            let name = name?;
            if let Some(original) = name
                .to_str()
                .and_then(|name| name.strip_prefix(RECLAIM_PACK_PREFIX))
            {
                let original = Path::new(original);
                if let Some(id) = pack_id(original)
                    && absent(packs, original)?
                    && !absent(packs, &original.with_extension(PACK_INDEX_EXTENSION))?
                {
                    pending.push(id);
                }
            }
        }
        self.clear_stale_files(packs, stale_cutoff(), |name| {
            let path = Path::new(name);
            if path.extension().is_some_and(|extension| {
                extension == PACK_INDEX_EXTENSION || extension == PACK_REVERSE_INDEX_EXTENSION
            }) && pack_stem(path).is_some()
            {
                let data = path.with_extension(PACK_EXTENSION);
                // Git can leave the temporary and published names linked. Even a
                // shared pack keeps its sidecars. Recovery still requires isolation.
                return Ok(packs
                    .held()?
                    .open_regular_file(packs.path(), &data)?
                    .is_none()
                    && absent(packs, Path::new(&temporary_name(&data)))?);
            }
            Ok(name.to_str().is_some_and(is_temporary_pack))
        })?;
        if self.indexes.is_present() {
            let before_run = run_began_at
                .checked_sub(COARSEST_TIME_PRECISION)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            self.clear_stale_files(&self.indexes, stale_cutoff().max(before_run), |name| {
                Ok(is_scratch_index_file_name(name))
            })?;
        }
        self.verify()?;
        Ok(pending)
    }

    /// List all loose objects on explicit retry. During a sweep, also retire old
    /// temporary files and select isolated objects older than the cutoff.
    pub(super) fn loose_objects(&self, cutoff: Option<SystemTime>) -> io::Result<LooseObjects> {
        let mut loose = LooseObjects::default();
        let objects = &self.objects;
        for name in listed_entries(objects.held()?, objects.path())? {
            let name = name?;
            let Some(fan_out) = fan_out_name(&name)? else {
                continue;
            };
            let folder = objects.descendant(&objects.path().join(&name))?;
            if !folder.is_present() {
                continue;
            }
            if cutoff.is_some() {
                self.clear_stale_files(&folder, stale_cutoff(), |name| {
                    Ok(name
                        .to_str()
                        .is_some_and(|name| is_git_temporary(name, TEMPORARY_OBJECT_PREFIX)))
                })?;
            }
            let parent = folder.held()?;
            for entry in listed_entries(parent, folder.path())? {
                let name = entry?;
                let Some(object) = name
                    .to_str()
                    .and_then(|rest| GitObjectId::new(format!("{fan_out}{rest}")))
                else {
                    continue;
                };
                let Some((file, facts)) =
                    parent.open_regular_file(folder.path(), Path::new(&name))?
                else {
                    continue;
                };
                // Git may leave the published and temporary names linked after a crash.
                // Refuse that object even if it is too young for this pass.
                match facts.link_count {
                    0 => return Err(io::ErrorKind::InvalidData.into()),
                    1 => {}
                    _ => {
                        loose.shared.insert(object);
                        continue;
                    }
                }
                if let Some(cutoff) = cutoff
                    && file.metadata()?.modified()? > cutoff
                {
                    continue;
                }
                loose.isolated.push(object);
            }
            folder.verify()?;
        }
        self.verify()?;
        Ok(loose)
    }

    fn clear_stale_files(
        &self,
        folder: &StoredTree,
        cutoff: SystemTime,
        eligible: impl Fn(&OsStr) -> io::Result<bool>,
    ) -> io::Result<()> {
        let parent = folder.held()?;
        let mut shared = 0_usize;
        for entry in listed_entries(parent, folder.path())? {
            let name = entry?;
            let child = Path::new(&name);
            if name
                .to_str()
                .is_some_and(|name| StageSelection::Retirements.recognizes(name))
            {
                parent.remove_idle_stage(
                    folder.path(),
                    child,
                    StageSelection::Retirements,
                    |_, time| {
                        self.verify()?;
                        folder.verify()?;
                        Ok(time <= cutoff)
                    },
                )?;
                continue;
            }
            if !eligible(&name)? {
                continue;
            }
            // A live Git writer may hold an exclusive handle. Check the age before opening.
            let Some(entry) = entry_identity(&folder.path().join(child)).none_if_missing()? else {
                continue;
            };
            if entry.metadata.modified()? > cutoff {
                continue;
            }
            let file = match SelectedFile::open(folder, child) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(error) => {
                    // Git can stop after linking the object but before unlinking its
                    // temporary. Keep that name without blocking unrelated retries.
                    if error.kind() == io::ErrorKind::InvalidData
                        && name.to_str().is_some_and(|name| {
                            is_temporary_pack(name)
                                || is_git_temporary(name, TEMPORARY_OBJECT_PREFIX)
                        })
                        && let Some((_, facts)) = parent.open_regular_file(folder.path(), child)?
                        && facts.identity == entry.identity
                        && facts.link_count > 1
                    {
                        shared += 1;
                        continue;
                    }
                    return Err(error);
                }
            };
            if file.facts.identity != entry.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if file.file.metadata()?.modified()? <= cutoff {
                file.remove(folder, || {
                    self.verify()?;
                    if !eligible(&name)? {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok(())
                })?;
            }
        }
        folder.verify()?;
        if shared > 0 {
            tracing::debug!(shared, "kept stale Git temporaries with other names");
        }
        Ok(())
    }
}

fn absent(parent: &StoredTree, name: &Path) -> io::Result<bool> {
    Ok(SelectedFile::open(parent, name)?.is_none())
}

// Git's mkstemp templates end with six random letters or digits.
fn is_git_temporary(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn is_temporary_pack(name: &str) -> bool {
    ["tmp_pack_", "tmp_idx_", "tmp_rev_", "tmp_mtimes_"]
        .iter()
        .any(|prefix| is_git_temporary(name, prefix))
        || name
            .strip_prefix(".tmp-")
            .and_then(|suffix| suffix.split_once('-'))
            .is_some_and(|(pid, pack)| {
                let path = Path::new(pack);
                !pid.is_empty()
                    && pid.bytes().all(|byte| byte.is_ascii_digit())
                    && pack_stem(path).is_some()
                    && path.extension().is_some_and(|extension| {
                        extension == PACK_EXTENSION
                            || extension == PACK_INDEX_EXTENSION
                            || extension == PACK_REVERSE_INDEX_EXTENSION
                    })
            })
}

/// Only canonical Git data names can enter a reclaim.
pub(super) fn pack_id(path: &Path) -> Option<GitObjectId> {
    if path.extension()? != PACK_EXTENSION {
        return None;
    }
    pack_stem(path)
}

fn pack_stem(path: &Path) -> Option<GitObjectId> {
    let id = path
        .file_stem()?
        .to_str()?
        .strip_prefix(PACK_SEGMENT)?
        .strip_prefix('-')?;
    GitObjectId::new(id.to_owned())
}

/// Include entries through this time. Future timestamps are never stale.
pub(super) fn stale_cutoff() -> SystemTime {
    SystemTime::now()
        .checked_sub(STALE_LEFTOVER_AGE)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}
