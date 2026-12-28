//! The sweep's walk of each session's orphaned copies and clones, those a crash or a failed step
//! left behind with no row naming them: in the session's copies folder, its large files' folder,
//! each of its folders on other volumes and the folders a backup's restore put its clones in,
//! every file of the store's naming that no row names is removed once it is an hour old. The
//! folders are listed with no lock; only the names' second read and the removal of what is still
//! unnamed run under the session's copies lock held exclusive, so no keeper is between keeping a
//! file and naming it and no edit waits out a listing. The first walk of a daemon run walks every
//! session with a checkpoint, registered volume or cloud task. Later walks take recently active
//! sessions and retry young orphans, unavailable volumes and failed writes or removals.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, StageSelection, is_path_gone,
    is_regular_write_stage, wsl,
};
use sidekicks_provider::cloud::store::BRING_BACK_SESSIONS;
use sidekicks_std::keyed_lock::read_write::KeyWriteHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::DATABASE_NOW_SQL;
use sidekicks_store::database::stored_column::text_column;
use tokio_util::sync::CancellationToken;

use super::{CheckpointSweep, CheckpointSweepCounts, CheckpointSweepError};
use crate::checkpoints::copies::{COPIES_LOCK, copies_folder, take_unnamed_keep_sessions};
use crate::checkpoints::distribution;
use crate::checkpoints::shadows::large_folder;
use crate::checkpoints::store::copy_hashes;
use crate::checkpoints::store::shadows::{VolumeFolder, cloned_shadow_ids, volume_folders};
use crate::checkpoints::volume_folders::{
    hold_registered_folder, is_clone_name, open_kept_candidate, remove_orphan,
    restored_clones_folder,
};

/// How long since its last change a file no row names waits before it is taken for an orphan.
/// Keepers also hold the copies lock through the write that names each file.
const ORPHAN_AGE: Duration = Duration::from_hours(1);

// Removal is opportunistic. Do not consume a foreground edit's copy deadline
// waiting for a congested writer. An unfinished walk retries next sweep.
const REMOVAL_FLUSH_BOUND: Duration = Duration::from_millis(100);

/// How far before the previous walk's start a session's last activity still has it walked, past
/// any lag between an activity's time and its row's write.
const ACTIVITY_GRACE: SignedDuration = SignedDuration::from_mins(5);

// The walk's start on the database clock, which every session's last activity is written by.
static WALK_START_SQL: LazyLock<String> = LazyLock::new(|| format!("SELECT {DATABASE_NOW_SQL}"));

// A cloud task or a registered volume can outlive a failed first capture.
// Leave purges to remove their own folders.
static WALKABLE_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT owners.session_id
           FROM (SELECT session_id FROM session_checkpoints
                 UNION ALL SELECT session_id FROM checkpoint_volume_folders) AS owners
           LEFT JOIN sessions ON sessions.id = owners.session_id
          WHERE sessions.state IS NULL OR sessions.state <> '{purging}'
          UNION
         SELECT id FROM sessions
          WHERE state <> '{purging}' AND id IN ({BRING_BACK_SESSIONS})",
        purging = <&'static str>::from(SessionState::PurgeRequested)
    )
});

// Probe the two owner indexes for each recently active session outside a purge.
static ACTIVE_WALKABLE_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sessions.id
  FROM sessions
 WHERE julianday(sessions.last_activity_at) >= julianday(?1)
   AND sessions.state <> '{}'
   AND (EXISTS (SELECT 1 FROM session_checkpoints WHERE session_id = sessions.id)
        OR EXISTS (SELECT 1 FROM checkpoint_volume_folders WHERE session_id = sessions.id))",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

// Explicit retries include failed keeps with no checkpoint or recent activity.
// Probe the one session in each index, excluding purges as on the first walk.
static IS_WALKABLE_SESSION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1
          WHERE (EXISTS (SELECT 1 FROM session_checkpoints WHERE session_id = ?1)
                 OR EXISTS (SELECT 1 FROM checkpoint_volume_folders WHERE session_id = ?1)
                 OR EXISTS (SELECT 1 FROM sessions
                             JOIN ({BRING_BACK_SESSIONS}) AS tasks ON tasks.session_id = sessions.id
                            WHERE sessions.id = ?1))
            AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = ?1 AND state = '{}')",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

/// What the sweep keeps from one orphans walk to the next.
#[derive(Default)]
pub(super) struct OrphanWalks {
    memory: Mutex<WalkMemory>,
    // Holds a session's walk between its listing and its lock, for a test that names a copy then.
    #[cfg(test)]
    lock_pause: sidekicks_std::pause_point::PausePoint,
}

/// The previous whole walk's start and the sessions to walk again whatever their activity.
#[derive(Default)]
struct WalkMemory {
    /// `None` until a walk of this daemon run went through, so the next walks every session.
    previous_walk_start: Option<Timestamp>,
    /// The sessions a walk marked for a file too young to go, or whose walk failed, and those a
    /// keeper's row write failed for.
    walk_again: HashSet<SessionId>,
}

/// One session's listing, made with no lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct SessionListing {
    /// The files of the store's naming looked at, named or not.
    entries_examined: u64,
    /// The unnamed files old enough to go, as the listing found them.
    candidates: Vec<OrphanCandidate>,
    /// Whether an orphan was too young to go, or a step failed and was passed over.
    should_walk_again: bool,
}

/// A file the listing found unnamed and an hour old.
#[derive(Debug, Serialize, Deserialize)]
pub(in crate::checkpoints) struct OrphanCandidate {
    path: PathBuf,
    place: PlaceNaming,
    parent: DirectoryIdentity,
    identity: EntryIdentity,
    /// The exact change time that met the age limit when listed.
    changed_at: SystemTime,
}

/// How a place's files are named by the rows.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum PlaceNaming {
    /// The copies folder: a copy by its hash, or a copy's temporary.
    Copy,
    /// A folder of clones, each named by its shadow's id.
    Clone,
    /// A restored clone folder never hosts precision probes.
    Restored,
    /// A clone in a registered volume folder.
    Volume,
}

/// The removal of a session's candidates, under its copies lock.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct SessionRemoval {
    /// The orphans removed.
    entries_removed: u64,
    /// Whether a removal failed and was passed over.
    has_failed: bool,
}

/// The names a session's rows hold.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct KeptNames {
    /// The hash of every copy a version names.
    copies: HashSet<String>,
    /// The id of every shadow that kept a clone.
    clones: HashSet<String>,
    /// The session's own folders on other volumes.
    volume_folders: Vec<VolumeFolder>,
}

impl KeptNames {
    // Copies and restored clones always live with the store. Only volume clones travel.
    fn take_volume_names(&mut self) -> Option<(WslPlace, Self)> {
        let Place::Wsl(distribution) = self.volume_folders.first()?.place.as_ref()? else {
            return None;
        };
        Some((
            distribution.clone(),
            Self {
                copies: HashSet::new(),
                clones: self.clones.clone(),
                volume_folders: std::mem::take(&mut self.volume_folders),
            },
        ))
    }
}

impl CheckpointSweep {
    /// Never queue later edits behind a long close. A canceled keeper can still
    /// have a queued birth or a guest write. Settle those before rereading names.
    pub(super) async fn hold_for_removal(
        &self,
        session: SessionId,
    ) -> Option<KeyWriteHold<'static, SessionId>> {
        let hold = COPIES_LOCK.try_write(session)?;
        tokio::time::timeout(REMOVAL_FLUSH_BOUND, self.deps.writer.flush())
            .await
            .ok()?;
        let owner = session_storage_folder(Path::new(""), &session);
        wsl::check_writes(self.deps.packing.git().spawner(), Some(&owner)).ok()?;
        Some(hold)
    }

    /// Walks each session due a walk for its orphans, counting each walked session and its files
    /// into `counts`. A walk `stop` cuts leaves the previous walk's start, so the next walk takes
    /// every session this one did not reach. Fails with the first read that failed, once every
    /// session was walked; a session whose read or walk failed is walked again next time.
    pub(super) async fn walk_orphans(
        &self,
        stop: &CancellationToken,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<(), CheckpointSweepError> {
        let (previous_walk_start, walk_again) = {
            let mut memory = lock(&self.orphan_walks.memory);
            memory.walk_again.extend(take_unnamed_keep_sessions());
            (memory.previous_walk_start, memory.walk_again.clone())
        };
        let active_since = previous_walk_start
            .map(|start| start.checked_sub(ACTIVITY_GRACE).unwrap_or(Timestamp::MIN));
        let (walk_start, due) = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                read_due_sessions(reader, active_since, &walk_again)
                    .map_err(CheckpointSweepError::from)
            })
            .await?;
        let mut next_walk_again = HashSet::new();
        let mut is_whole = true;
        let mut failure = None;
        for session_id in due {
            if stop.is_cancelled() {
                is_whole = false;
                break;
            }
            match self.walk_session_orphans(session_id, counts).await {
                Ok(should_walk_again) => {
                    if should_walk_again {
                        next_walk_again.insert(session_id);
                    }
                }
                Err(error) => {
                    next_walk_again.insert(session_id);
                    failure.get_or_insert(error);
                }
            }
        }
        let mut memory = lock(&self.orphan_walks.memory);
        if is_whole {
            memory.previous_walk_start = Some(walk_start);
            memory.walk_again = next_walk_again;
        } else {
            memory.walk_again.extend(next_walk_again);
        }
        failure.map_or(Ok(()), Err)
    }

    // Lists `session_id`'s places with no lock, then, when the listing found an orphan, takes its
    // copies lock exclusive where no one holds it, reads its names again and removes each one
    // still unnamed; answers whether to walk the session again. Fails when its names do not read;
    // a failed step is logged and the session walked again, and so is one whose lock a close or an
    // edit holds, so no edit waits behind the walk.
    async fn walk_session_orphans(
        &self,
        session_id: SessionId,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<bool, CheckpointSweepError> {
        // A timed-out guest may finish writing after its caller returns. Keep the
        // session due until the receipt settles, even if there is nothing to list yet.
        let spawner = self.deps.packing.git().spawner();
        let owner = session_storage_folder(Path::new(""), &session_id);
        if wsl::check_writes(spawner, Some(&owner)).is_err() {
            return Ok(true);
        }
        let mut names = self.read_kept_names(session_id).await?;
        let remote = names.take_volume_names();
        let data = self.deps.data_folder.clone();
        let now = self.deps.clock.now();
        let listed = run_blocking(move || list_session(session_id, &data, &names, now)).await;
        let listing = match listed {
            Ok(listing) => listing,
            Err(ended) => {
                counts.sessions_walked += 1;
                tracing::warn!(
                    %session_id,
                    error = &ended as &(dyn Error + 'static),
                    "a session's orphans walk ended before it finished"
                );
                return Ok(true);
            }
        };
        counts.sessions_walked += 1;
        counts.entries_examined += listing.entries_examined;
        let clones = if let Some((distribution, volumes)) = remote {
            match distribution::list_clones(spawner, &distribution, session_id, volumes, now).await
            {
                Ok(Some(clones)) => clones,
                outcome => {
                    if let Err(error) = outcome {
                        tracing::warn!(
                            %session_id,
                            error = &error as &(dyn Error + 'static),
                            "the distribution's clone folders could not be listed"
                        );
                    }
                    SessionListing {
                        should_walk_again: true,
                        ..SessionListing::default()
                    }
                }
            }
        } else {
            SessionListing::default()
        };
        counts.entries_examined += clones.entries_examined;
        let again = listing.should_walk_again || clones.should_walk_again;
        if listing.candidates.is_empty() && clones.candidates.is_empty() {
            return Ok(again);
        }
        #[cfg(test)]
        self.orphan_walks.lock_pause.pass().await;
        let Some(hold) = self.hold_for_removal(session_id).await else {
            return Ok(true);
        };
        let mut names = self.read_kept_names(session_id).await?;
        let remote = names.take_volume_names();
        let data = self.deps.data_folder.clone();
        let candidates = listing.candidates;
        // Cancellation of the walk cannot release a stage to a keeper while
        // the disk worker is still removing it.
        let hold = Arc::new(hold);
        let removing = hold.clone();
        let removed = self
            .deps
            .packing
            .folder_work()
            .run_blocking(move || {
                let _hold = removing;
                remove_unnamed(session_id, candidates, &names, Some(&data))
            })
            .await;
        let mut retry_remote = false;
        if !clones.candidates.is_empty()
            && let Some((distribution, volumes)) = remote
        {
            match distribution::remove_clones(
                spawner,
                &distribution,
                session_id,
                volumes,
                clones.candidates,
            )
            .await
            {
                Ok(Some(removal)) => {
                    counts.entries_removed += removal.entries_removed;
                    retry_remote = removal.has_failed;
                }
                Ok(None) => retry_remote = true,
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        error = &error as &(dyn Error + 'static),
                        "the distribution's orphaned clones could not be removed"
                    );
                    retry_remote = true;
                }
            }
        }
        drop(hold);
        let removal = removed.unwrap_or_else(|ended| {
            tracing::warn!(
                %session_id,
                error = &ended as &(dyn Error + 'static),
                "a session's orphans removal ended before it finished"
            );
            SessionRemoval {
                entries_removed: 0,
                has_failed: true,
            }
        });
        counts.entries_removed += removal.entries_removed;
        Ok(again || removal.has_failed || retry_remote)
    }

    // The names `session_id`'s rows hold.
    async fn read_kept_names(
        &self,
        session_id: SessionId,
    ) -> Result<KeptNames, CheckpointSweepError> {
        self.deps
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, CheckpointSweepError>(KeptNames {
                    copies: copy_hashes(reader, session_id)?,
                    clones: cloned_shadow_ids(reader, session_id)?,
                    volume_folders: volume_folders(reader, session_id)?,
                })
            })
            .await
    }
}

// The walk's start and the sessions due a walk: every known copy or clone owner when
// `active_since` is `None`, else those active since it and those of `walk_again`, none marked for
// its purge.
fn read_due_sessions(
    reader: &Connection,
    active_since: Option<Timestamp>,
    walk_again: &HashSet<SessionId>,
) -> rusqlite::Result<(Timestamp, BTreeSet<SessionId>)> {
    let walk_start = reader
        .prepare_cached(&WALK_START_SQL)?
        .query_row([], |row| {
            text_column(row, 0, |text| text.parse::<Timestamp>())
        })?;
    let session_of = |row: &rusqlite::Row<'_>| text_column(row, 0, |text| SessionId::new(&text));
    let Some(since) = active_since else {
        let sessions = reader
            .prepare_cached(&WALKABLE_SESSIONS_SQL)?
            .query_map([], session_of)?
            .collect::<rusqlite::Result<_>>()?;
        return Ok((walk_start, sessions));
    };
    let mut sessions: BTreeSet<SessionId> = reader
        .prepare_cached(&ACTIVE_WALKABLE_SESSIONS_SQL)?
        .query_map(params![since.to_string()], session_of)?
        .collect::<rusqlite::Result<_>>()?;
    let mut is_walkable = reader.prepare_cached(&IS_WALKABLE_SESSION_SQL)?;
    for session_id in walk_again {
        if !sessions.contains(session_id)
            && is_walkable
                .query_row(params![session_id.text().as_str()], |_| Ok(()))
                .optional()?
                .is_some()
        {
            sessions.insert(*session_id);
        }
    }
    Ok((walk_start, sessions))
}

/// List copies and clones from the selected session alone. Every path below
/// the store is opened through its trusted root, including restored volumes.
fn list_session(
    session_id: SessionId,
    data: &RemovalRoot,
    names: &KeptNames,
    now: SystemTime,
) -> SessionListing {
    let owner = session_storage_folder(data.path(), &session_id);
    let restored_folder = restored_clones_folder(data.path(), &session_id);
    let mut listing = SessionListing::default();
    let list = |folder: &Path, place: PlaceNaming, listing: &mut SessionListing| {
        let start = listing.candidates.len();
        let result = data.select(folder).and_then(|selected| {
            if selected.is_present() {
                list_folder(
                    session_id,
                    folder,
                    selected.held()?,
                    place,
                    names,
                    now,
                    listing,
                )?;
                selected.verify()?;
            }
            Ok(())
        });
        if let Err(failure) = result {
            listing.candidates.truncate(start);
            log_unread(session_id, folder, &failure);
            listing.should_walk_again = true;
        }
    };
    list(&copies_folder(&owner), PlaceNaming::Copy, &mut listing);
    list(&large_folder(&owner), PlaceNaming::Clone, &mut listing);
    list_volumes(session_id, names, now, &mut listing);
    match restored_volume_folders(data, &restored_folder) {
        Ok(folders) => {
            for folder in folders {
                list(&folder, PlaceNaming::Restored, &mut listing);
            }
        }
        Err(failure) => {
            log_unread(session_id, &restored_folder, &failure);
            listing.should_walk_again = true;
        }
    }
    listing
}

/// Lists registered volumes on their owning machine. An unavailable disk remains due.
pub(in crate::checkpoints) fn list_volumes(
    session_id: SessionId,
    names: &KeptNames,
    now: SystemTime,
    listing: &mut SessionListing,
) {
    for volume_folder in &names.volume_folders {
        let folder = Path::new(volume_folder.folder.as_str());
        let start = listing.candidates.len();
        let mut list = || -> io::Result<()> {
            let Some(held) = hold_registered_folder(session_id, volume_folder)? else {
                return Ok(());
            };
            list_folder(
                session_id,
                folder,
                &held,
                PlaceNaming::Volume,
                names,
                now,
                listing,
            )
        };
        if let Err(failure) = list() {
            listing.candidates.truncate(start);
            if failure.kind() != io::ErrorKind::NotConnected {
                log_unread(session_id, folder, &failure);
            }
            listing.should_walk_again = true;
        }
    }
}

/// A distribution may remove only candidates from its registered volumes.
pub(in crate::checkpoints) fn remove_clones(
    session_id: SessionId,
    names: &KeptNames,
    candidates: Vec<OrphanCandidate>,
) -> io::Result<SessionRemoval> {
    if !candidates
        .iter()
        .all(|candidate| matches!(candidate.place, PlaceNaming::Volume))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(remove_unnamed(session_id, candidates, names, None))
}

// A restore can leave several folders for one volume, one per registration.
fn restored_volume_folders(data: &RemovalRoot, restored_folder: &Path) -> io::Result<Vec<PathBuf>> {
    let selected = data.select(restored_folder)?;
    if !selected.is_present() {
        return Ok(Vec::new());
    }
    let parent = DirectoryIdentity::read(restored_folder)?;
    selected.held()?.require_identity(restored_folder, parent)?;
    let entries = HeldFolder::open_stored(data.path(), restored_folder)?;
    entries.require_identity(restored_folder, parent)?;
    let mut folders = Vec::new();
    for name in entries.entry_names()? {
        let name = name?;
        if name
            .to_str()
            .is_some_and(|id| Sha256Hex::new(id.to_owned()).is_some())
        {
            folders.push(restored_folder.join(name));
        }
    }
    selected.verify()?;
    Ok(folders)
}

// Lists each regular file of `folder` that `place` reads as the store's and `names` leaves
// unnamed once it last changed at least `ORPHAN_AGE` before `now`; a name not of the store's
// naming is passed over, a link is never followed, and an entry that does not read is logged and
// passed over. Fails when the folder itself does not list.
fn list_folder(
    session_id: SessionId,
    folder: &Path,
    held: &HeldFolder,
    place: PlaceNaming,
    names: &KeptNames,
    now: SystemTime,
    listing: &mut SessionListing,
) -> io::Result<()> {
    let parent = DirectoryIdentity::read(folder)?;
    held.require_identity(folder, parent)?;
    // The iterator consumes its own descriptor. Keep the first open folder
    // through child selection and verify both identify the listed directory.
    let entries = HeldFolder::open_stored(folder, folder)?;
    entries.require_identity(folder, parent)?;
    for entry in entries.entry_names()? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(failure) => {
                log_unread(session_id, folder, &failure);
                listing.should_walk_again = true;
                continue;
            }
        };
        let Some(is_named) = place.is_named(names, entry.as_os_str()) else {
            continue;
        };
        listing.entries_examined += 1;
        if is_named {
            continue;
        }
        let path = folder.join(&entry);
        let opened = if is_stage(&entry) {
            held.open_copy_stage(folder, Path::new(&entry), place.stages())
        } else {
            open_kept_candidate(held, folder, Path::new(&entry), place.has_probes())
        };
        let listed = match opened {
            Ok(listed) => listed,
            Err(gone) if is_path_gone(&gone) => None,
            Err(failure) => {
                log_unread(session_id, &path, &failure);
                listing.should_walk_again = true;
                None
            }
        };
        if let Some((identity, changed_at)) = listed {
            if now
                .duration_since(changed_at)
                .is_ok_and(|age| age >= ORPHAN_AGE)
            {
                listing.candidates.push(OrphanCandidate {
                    path,
                    place,
                    parent,
                    identity,
                    changed_at,
                });
            } else {
                listing.should_walk_again = true;
            }
        }
    }
    held.require_identity(folder, parent)
}

// Removes each of `candidates` that `names`, read again under the session's copies lock, still
// leaves unnamed; a removal that fails is logged and passed over.
fn remove_unnamed(
    session_id: SessionId,
    candidates: Vec<OrphanCandidate>,
    names: &KeptNames,
    data: Option<&RemovalRoot>,
) -> SessionRemoval {
    let mut removal = SessionRemoval::default();
    let mut volumes: HashMap<_, _> = names
        .volume_folders
        .iter()
        .map(|row| (Path::new(row.folder.as_str()), (row, None)))
        .collect();
    for candidate in candidates {
        let Some(name) = candidate.path.file_name() else {
            continue;
        };
        if candidate.place.is_named(names, name) != Some(false) {
            continue;
        }
        let mut remove = || -> io::Result<()> {
            let parent = candidate.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let local = match candidate.place {
                PlaceNaming::Volume => None,
                PlaceNaming::Copy | PlaceNaming::Clone | PlaceNaming::Restored => {
                    Some(data.ok_or(io::ErrorKind::InvalidData)?.select(parent)?)
                }
            };
            let held = if let Some(selected) = &local {
                selected.held()?
            } else {
                let (volume, held) = volumes.get_mut(parent).ok_or(io::ErrorKind::InvalidData)?;
                let held = match held {
                    Some(held) => held,
                    None => held.insert(
                        hold_registered_folder(session_id, volume)?
                            .ok_or(io::ErrorKind::NotFound)?,
                    ),
                };
                &*held
            };
            held.require_identity(parent, candidate.parent)?;
            let unchanged = |identity, changed_at| {
                if let Some(selected) = &local {
                    selected.verify()?;
                }
                Ok(identity == candidate.identity && changed_at == candidate.changed_at)
            };
            if is_stage(name) {
                if !held.remove_idle_stage(
                    parent,
                    Path::new(name),
                    candidate.place.stages(),
                    unchanged,
                )? {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                Ok(())
            } else {
                remove_orphan(
                    held,
                    parent,
                    Path::new(name),
                    candidate.place.has_probes(),
                    unchanged,
                )
            }
        };
        match remove() {
            Ok(()) => removal.entries_removed += 1,
            Err(gone) if is_path_gone(&gone) && data.is_none_or(|root| root.verify().is_ok()) => {}
            Err(failure) => {
                tracing::warn!(
                    %session_id,
                    path = %candidate.path.display(),
                    error = &failure as &(dyn Error + 'static),
                    "an orphaned copy or clone could not be removed"
                );
                removal.has_failed = true;
            }
        }
    }
    removal
}

// Logs a place or an entry of a session's walk that did not read.
fn log_unread(session_id: SessionId, path: &Path, failure: &io::Error) {
    tracing::error!(
        %session_id,
        path = %path.display(),
        error = failure as &(dyn Error + 'static),
        "a place of a session's orphans walk could not be read, so it was passed over"
    );
}

fn is_stage(name: &OsStr) -> bool {
    name.to_str().is_some_and(is_regular_write_stage)
}

impl PlaceNaming {
    fn has_probes(self) -> bool {
        matches!(self, Self::Clone | Self::Volume)
    }

    fn stages(self) -> StageSelection<'static> {
        if matches!(self, Self::Copy) {
            StageSelection::Copies
        } else {
            StageSelection::Retirements
        }
    }

    // Whether `names` names the file `name` of a place of this naming: `None` for a name not of
    // the store's naming, `Some(false)` for an unnamed one, a copy's temporary included.
    fn is_named(self, names: &KeptNames, name: &OsStr) -> Option<bool> {
        // Every removal can leave a retirement. Only the copies folder
        // also reserves ordinary write payloads for an interrupted keeper.
        if is_stage(name) {
            return Some(false);
        }
        match self {
            Self::Copy => {
                let name = name.to_str()?;
                Sha256Hex::new(name.to_owned())
                    .is_some()
                    .then(|| names.copies.contains(name))
            }
            Self::Clone | Self::Restored | Self::Volume => {
                let name = name.to_str()?;
                is_clone_name(name).then(|| names.clones.contains(name))
            }
        }
    }
}

#[cfg(test)]
mod tests;
