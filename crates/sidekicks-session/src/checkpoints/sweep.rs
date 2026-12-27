//! The checkpoint sweep: once at the daemon's start and every hour after, one pass removes each
//! folder a purge owes once its volume is back, reclaims each session's shadows nothing uses with
//! their clones, and passes over every capture folder of every session and workflow run, one per
//! owner and repository: packing what no ref of the repository reaches, packing again a capture
//! whose own pack failed, reclaiming a deleted run's objects and folding the packs; then it walks
//! each session due a walk for the copies and clones no row names. A session marked for its purge
//! is left to the purge. Each pass ends by reading the turn ends the last run left where the
//! start's read of them failed, and with one write of the runs' turn-end marks that moved.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::WallClock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::ScheduledJobOutcome;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, FailedAfterWork, JobBudget, JobWorkload, MeteredJobOutcome, metered_job,
};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::{session_storage_folder, workflow_run_folder};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workflow::runs::deletion::{RunRemovalReadError, retry_run_removals};
use sidekicks_workspace::folder::canonical_path::listed_folder_key;
use sidekicks_workspace::git::turn_snapshot::capture_folder::plain_capture_folder;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::git::turn_snapshot::repack::{
    CaptureFolderPass, CaptureFolderSweep, CapturePacking, PackingError, SnapshotPoint, SweepPoints,
};
use tokio_util::sync::CancellationToken;

use crate::checkpoints::command_windows::CommandWindows;
use crate::checkpoints::store::shadows::{
    delete_owed_folder_statement, owed_folders, sessions_with_unused_shadows,
};
use crate::checkpoints::sweep::orphans::OrphanWalks;
use crate::checkpoints::volume_folders::{VolumeFolderRemoval, remove_volume_folder};
use crate::run::checkout::read_workflow_run_session;
use crate::run::turn_capture::TurnCapture;

pub(super) mod forks;
pub(super) mod orphans;

/// How often the sweep runs after its first pass at the daemon's start.
pub const CHECKPOINT_SWEEP_INTERVAL: Duration = Duration::from_hours(1);

/// The statements the sweep prepares on a pooled connection: every owner's repositories, one
/// session's window points, the owed folders, the sessions holding unused shadows, and the orphans
/// walk's start, its sessions on a first walk, its active sessions, one marked session's check,
/// its copy hashes, cloned shadows and volume folders, the run owner check, wave trees
/// and the next page of deleted runs awaiting removal.
pub const CHECKPOINT_SWEEP_STATEMENT_CAPACITY: usize = 14;

/// A pair's row from a session run's context; the parts are read in this order, so a pair keeps
/// its first part's spelling and place.
const FROM_RUN_CONTEXT: i64 = 0;
/// A pair's row from a command window of a session.
const FROM_WINDOW: i64 = 1;
/// A pair's row from a workflow run's context.
const FROM_WORKFLOW_RUN: i64 = 2;

// Every owner's repository, three parts, each leaving out an owner whose session is marked for its
// purge: a session run's, from its context; a window's; and a workflow run's, from its context.
// Released contexts stay in, since a capture folder outlives its run. The contexts come first, so a
// pair keeps their spelling and place over a window's. Each row names the lineage of the mount its
// checkout was on, whatever the mount's state, which its capture folder is named for: a context's
// workspace's mount, and the mount a window recorded.
static PAIRS_SQL: LazyLock<String> = LazyLock::new(|| {
    let purge_requested = <&'static str>::from(SessionState::PurgeRequested);
    let unmarked = |session: &str| {
        format!(
            "NOT EXISTS (SELECT 1 FROM sessions
                     WHERE sessions.id = {session} AND sessions.state = '{purge_requested}')"
        )
    };
    format!(
        "SELECT DISTINCT {FROM_RUN_CONTEXT} AS source, context.session_id, NULL, NULL,
       context.git_common_dir, mount.place, mount.lineage_id
  FROM run_execution_contexts AS context
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE NOT EXISTS (SELECT 1 FROM workflow_runs WHERE workflow_runs.id = context.run_id)
   AND {context_unmarked}
UNION
SELECT DISTINCT {FROM_WINDOW}, checkpoint.session_id, NULL, NULL, command.git_common_dir,
       sessions.place, mount.lineage_id
  FROM checkpoint_commands AS command
  JOIN session_checkpoints AS checkpoint ON checkpoint.checkpoint_id = command.checkpoint_id
  JOIN repo_mounts AS mount ON mount.id = command.repo_mount_id
  LEFT JOIN sessions ON sessions.id = checkpoint.session_id
 WHERE command.git_common_dir IS NOT NULL
   AND {window_unmarked}
UNION
SELECT DISTINCT {FROM_WORKFLOW_RUN}, run.session_id, version.definition_id, run.id,
       context.git_common_dir, mount.place, mount.lineage_id
  FROM workflow_runs AS run
  JOIN workflow_versions AS version ON version.id = run.workflow_version_id
  JOIN run_execution_contexts AS context ON context.run_id = run.id
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE {run_unmarked}
 ORDER BY source",
        context_unmarked = unmarked("context.session_id"),
        window_unmarked = unmarked("checkpoint.session_id"),
        run_unmarked = unmarked("run.session_id"),
    )
});

// One session's windows with a before-capture, both captures of each, and the lineage of the mount
// each recorded.
const WINDOW_POINTS_SQL: &str = "SELECT command.git_common_dir, command.commit_before,
       command.tree_before, command.head_before, command.commit_after, command.tree_after,
       command.head_after, mount.lineage_id
  FROM checkpoint_commands AS command
  JOIN session_checkpoints AS checkpoint ON checkpoint.checkpoint_id = command.checkpoint_id
  JOIN repo_mounts AS mount ON mount.id = command.repo_mount_id
 WHERE checkpoint.session_id = @sessionId AND command.git_common_dir IS NOT NULL";

// The workflow run's canceled waves have no refs. Each event records the tree it keeps.
const WAVE_TREES_SQL: &str = "SELECT DISTINCT json_extract(payload, '$.tree') AS tree
  FROM session_events
  WHERE session_id = @sessionId AND workflow_run_id = @runId AND type = @type
    AND json_extract(payload, '$.tree') IS NOT NULL
  ORDER BY tree";

/// What the sweep is built from.
pub struct CheckpointSweepDeps {
    /// The daemon's read pool, sized with [`CHECKPOINT_SWEEP_STATEMENT_CAPACITY`].
    pub reads: Arc<DatabaseReadPool>,
    /// The daemon's writer, which deletes the owed rows of the folders removed.
    pub writer: Arc<DatabaseWriter>,
    /// The packing every capture folder's pass goes through.
    pub packing: Arc<CapturePacking>,
    /// The daemon's data folder, which holds each owner's folder.
    pub data_folder: RemovalRoot,
    /// The wall clock each pass reads its time from.
    pub clock: Arc<dyn WallClock>,
    /// The command windows, whose reclaim takes a session's unused shadows and their clones.
    pub windows: Arc<CommandWindows>,
}

/// The checkpoint sweep, keeping, for each owner and repository its last pass kept, what that pass
/// found, so an idle folder is skipped, and what the orphans walk needs of the walk before it.
pub struct CheckpointSweep {
    deps: CheckpointSweepDeps,
    passes: Mutex<HashMap<PairKey, CaptureFolderPass>>,
    orphan_walks: OrphanWalks,
}

/// What one pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckpointSweepCounts {
    /// The owners' repositories the pass came to.
    pub pairs_examined: u64,
    /// The ones whose capture folder was swept, not skipped.
    pub pairs_swept: u64,
    /// The owed folders read.
    pub owed_folders_examined: u64,
    /// The sessions whose unused shadows were reclaimed.
    pub sessions_reclaimed: u64,
    /// The sessions the orphans walk walked.
    pub sessions_walked: u64,
    /// The files of the store's naming the orphans walk looked at.
    pub entries_examined: u64,
    /// The orphans it removed.
    pub entries_removed: u64,
}

/// Why a part of a pass failed; every other part still ran.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointSweepError {
    /// A page of deleted workflow runs awaiting removal could not be read.
    #[error(transparent)]
    RunRemovals(#[from] RunRemovalReadError),
    /// The read pool did not run a read.
    #[error("the read pool did not run a checkpoint sweep's read")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused a read, or a stored value did not read as its type.
    #[error("a checkpoint sweep's read failed")]
    Read(#[from] rusqlite::Error),
    /// The owed rows' delete was not kept.
    #[error("the owed folders' rows could not be deleted")]
    Write(#[from] WriteError),
}

/// One owner's capture folder for one repository: the owner's folder, the mount lineage the folder
/// is named for, and the repository's common git folder by its canonical path, so every spelling of
/// one repository is one pair and two lineages at one folder are two.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PairKey {
    owner_folder: PathBuf,
    lineage_id: RepoMountId,
    common_folder: PathBuf,
}

/// One pair as a pass sweeps it.
struct Pair {
    key: PairKey,
    /// The first stored spelling of the common git folder, handed to git.
    common_folder: PathBuf,
    /// Where git runs for the repository.
    place: Option<Place>,
    /// The owner is checked again under admission after the listing.
    session_id: SessionId,
    workflow_run: Option<(WorkflowDefinitionId, WorkflowRunId)>,
    /// Every spelling of the common git folder the session's windows recorded.
    window_spellings: HashSet<String>,
    /// The spellings the session's windows recorded that no longer resolve, so their points may
    /// lie in this pair's folder or in another of the session's.
    unplaced_spellings: HashSet<String>,
}

/// One row of the pairs' read.
struct PairRow {
    source: i64,
    session_id: SessionId,
    workflow_run: Option<(WorkflowDefinitionId, WorkflowRunId)>,
    common_folder: Option<String>,
    place: Option<Place>,
    lineage_id: RepoMountId,
}

/// What a sweep pass counts its work in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointSweepWorkUnit {
    /// An owner's repository the pass came to.
    PairExamined,
    /// One whose capture folder was swept.
    PairSwept,
    /// An owed folder read.
    OwedFolderExamined,
    /// A session whose unused shadows were reclaimed.
    SessionReclaimed,
    /// A session the orphans walk walked.
    SessionWalked,
    /// A file the orphans walk looked at.
    EntryExamined,
    /// An orphan removed.
    EntryRemoved,
}

/// A pass's processor time on the daemon's own threads: 2 ms per pair examined, 20 ms more per
/// pair swept, 2 ms per owed folder, 5 ms per session reclaimed, and for the orphans walk 0.5 ms
/// per session walked, 5 µs per file looked at and 1 ms per orphan removed; git's own time is its
/// own. A later walk's session read is one pass over the sessions with a probe of each one's
/// checkpoints, plus one probe per session marked again; only a daemon run's first walk reads every
/// checkpoint row. A session's exclusive copies hold covers only its names' second read and its
/// orphans' removal, taken only when its listing found one. A start pass over 2,000 sessions of
/// 100 entries walks in 2 s.
const CHECKPOINT_SWEEP_BUDGET: JobBudget<CheckpointSweepWorkUnit> = JobBudget::new(&[
    BudgetTerm {
        figure: Duration::from_millis(2),
        per: 1,
        unit: CheckpointSweepWorkUnit::PairExamined,
    },
    BudgetTerm {
        figure: Duration::from_millis(20),
        per: 1,
        unit: CheckpointSweepWorkUnit::PairSwept,
    },
    BudgetTerm {
        figure: Duration::from_millis(2),
        per: 1,
        unit: CheckpointSweepWorkUnit::OwedFolderExamined,
    },
    BudgetTerm {
        figure: Duration::from_millis(5),
        per: 1,
        unit: CheckpointSweepWorkUnit::SessionReclaimed,
    },
    BudgetTerm {
        figure: Duration::from_micros(500),
        per: 1,
        unit: CheckpointSweepWorkUnit::SessionWalked,
    },
    BudgetTerm {
        figure: Duration::from_micros(5),
        per: 1,
        unit: CheckpointSweepWorkUnit::EntryExamined,
    },
    BudgetTerm {
        figure: Duration::from_millis(1),
        per: 1,
        unit: CheckpointSweepWorkUnit::EntryRemoved,
    },
]);

/// The job the daemon's start schedules: one sweep pass per run, metered against its processor
/// budget, then `turn_capture`'s read of the turn ends the last run left where the start's read of
/// them failed, and one write of its marks that moved, both cut by the job's stop. Fails when a
/// part's read or write failed, after every part ran.
pub fn checkpoint_sweep_job(
    sweep: Arc<CheckpointSweep>,
    turn_capture: Arc<TurnCapture>,
) -> impl FnMut(CancellationToken) -> BoxFuture<'static, ScheduledJobOutcome> + Send + 'static {
    metered_job(
        CHECKPOINT_SWEEP_BUDGET,
        Box::new(move |stop| {
            let sweep = Arc::clone(&sweep);
            let turn_capture = Arc::clone(&turn_capture);
            async move {
                let outcome = run_metered_pass(&sweep, &stop).await;
                let turn_ends = stop.run_until_cancelled(async {
                    turn_capture.settle_last_run_again().await;
                    turn_capture.write_marks().await;
                });
                if turn_ends.await.is_none() {
                    tracing::debug!("the sweep's stop cut its pass over the runs' turn ends");
                }
                outcome
            }
            .boxed()
        }),
    )
}

// One metered pass: its workload is what it examined, none when it examined nothing.
async fn run_metered_pass(
    sweep: &CheckpointSweep,
    stop: &CancellationToken,
) -> MeteredJobOutcome<CheckpointSweepWorkUnit> {
    let (counts, failure) = sweep.run_pass(stop).await;
    if counts.pairs_examined == 0
        && counts.owed_folders_examined == 0
        && counts.sessions_reclaimed == 0
        && counts.sessions_walked == 0
    {
        return failure.map_or(Ok(None), |failure| Err(failure.into()));
    }
    if counts.pairs_swept > 0
        || counts.owed_folders_examined > 0
        || counts.sessions_reclaimed > 0
        || counts.entries_removed > 0
    {
        tracing::info!(
            pairs_examined = counts.pairs_examined,
            pairs_swept = counts.pairs_swept,
            owed_folders_examined = counts.owed_folders_examined,
            sessions_reclaimed = counts.sessions_reclaimed,
            sessions_walked = counts.sessions_walked,
            entries_removed = counts.entries_removed,
            "the checkpoint sweep passed over the capture folders"
        );
    }
    let mut workload =
        JobWorkload::of(CheckpointSweepWorkUnit::PairExamined, counts.pairs_examined);
    workload.add(CheckpointSweepWorkUnit::PairSwept, counts.pairs_swept);
    workload.add(
        CheckpointSweepWorkUnit::OwedFolderExamined,
        counts.owed_folders_examined,
    );
    workload.add(
        CheckpointSweepWorkUnit::SessionReclaimed,
        counts.sessions_reclaimed,
    );
    workload.add(
        CheckpointSweepWorkUnit::SessionWalked,
        counts.sessions_walked,
    );
    workload.add(
        CheckpointSweepWorkUnit::EntryExamined,
        counts.entries_examined,
    );
    workload.add(
        CheckpointSweepWorkUnit::EntryRemoved,
        counts.entries_removed,
    );
    match failure {
        None => Ok(Some(workload)),
        Some(failure) => Err(FailedAfterWork {
            workload,
            failure: failure.into(),
        }
        .into()),
    }
}

impl CheckpointSweep {
    /// The sweep over `deps`, with no pass kept.
    pub fn new(deps: CheckpointSweepDeps) -> Self {
        Self {
            deps,
            passes: Mutex::new(HashMap::new()),
            orphan_walks: OrphanWalks::default(),
        }
    }

    /// One pass: the owed folders, the unused shadows, every owner's capture folders, then the
    /// orphans walk, each part run whatever the one before it answered, its blocking work and
    /// reads charged to the meter of the metered run whose task calls, if any. A pass `stop` cuts
    /// answers its counts so far. The admitted worker keeps its owner until the pass finishes
    /// or the daemon cuts folder work. Returns the first read or write failure with the counts
    /// after all parts ran. A failed pair is logged and the pass goes on.
    pub async fn run_pass(
        &self,
        stop: &CancellationToken,
    ) -> (CheckpointSweepCounts, Option<CheckpointSweepError>) {
        let mut counts = CheckpointSweepCounts::default();
        let owed = self.remove_owed_folders(stop, &mut counts).await;
        let forks = self.remove_forks(stop, &mut counts).await;
        let runs = retry_run_removals(
            &self.deps.reads,
            &self.deps.writer,
            &self.deps.packing,
            &self.deps.data_folder,
            stop,
            &mut counts.owed_folders_examined,
        )
        .await
        .map_err(CheckpointSweepError::from);
        let shadows = self.reclaim_unused_shadows(stop, &mut counts).await;
        let pairs = self.sweep_pairs(stop, &mut counts).await;
        let orphans = self.walk_orphans(stop, &mut counts).await;
        (
            counts,
            owed.and(forks)
                .and(runs)
                .and(shadows)
                .and(pairs)
                .and(orphans)
                .err(),
        )
    }

    // Removes each owed folder whose volume is back and deletes its rows in one write; a folder on
    // an absent volume, or one whose removal failed, keeps its row.
    async fn remove_owed_folders(
        &self,
        stop: &CancellationToken,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<(), CheckpointSweepError> {
        let folders = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                owed_folders(reader).map_err(CheckpointSweepError::from)
            })
            .await?;
        counts.owed_folders_examined = u64::try_from(folders.len()).unwrap_or(u64::MAX);
        let mut deletes = Vec::new();
        for folder in folders {
            if stop.is_cancelled() {
                break;
            }
            // A fork registers a clone folder as owed before first use. Its
            // birth takes ownership in one transaction. Never act on a stale
            // listing that raced that handoff, including a delayed sweep.
            let Some(_exclusive) = self.hold_for_removal(folder.session_id).await else {
                continue;
            };
            let listed = folder.clone();
            if !self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    super::store::shadows::still_owed(reader, &listed)
                        .map_err(CheckpointSweepError::from)
                })
                .await?
            {
                continue;
            }
            let removed = if let Some(Place::Wsl(distribution)) = folder.place.as_ref() {
                Ok(super::distribution::remove_owed(
                    self.deps.packing.git().spawner(),
                    distribution,
                    &folder,
                )
                .await)
            } else {
                let removed_folder = folder.clone();
                self.deps
                    .packing
                    .folder_work()
                    .run_blocking(move || remove_volume_folder(&removed_folder))
                    .await
            };
            match removed {
                Ok(Ok(VolumeFolderRemoval::Removed)) => {
                    deletes.push(delete_owed_folder_statement(&folder));
                }
                Ok(Ok(VolumeFolderRemoval::VolumeAbsent)) => {}
                Ok(Err(error)) => tracing::warn!(
                    folder = folder.folder.as_str(),
                    error = &error as &(dyn Error + 'static),
                    "an owed folder could not be removed"
                ),
                Err(error) => tracing::warn!(
                    folder = folder.folder.as_str(),
                    error = &error as &(dyn Error + 'static),
                    "an owed folder's removal ended before it finished"
                ),
            }
        }
        // A folder removed before a failed write reads as removed at the next pass.
        if !deletes.is_empty() {
            self.deps.writer.write(deletes).await?;
        }
        Ok(())
    }

    // Reclaims the unused shadows of each session holding one, through the windows' reclaim.
    async fn reclaim_unused_shadows(
        &self,
        stop: &CancellationToken,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<(), CheckpointSweepError> {
        let sessions = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                sessions_with_unused_shadows(reader).map_err(CheckpointSweepError::from)
            })
            .await?;
        for session_id in sessions {
            if stop.is_cancelled() {
                break;
            }
            if self.deps.windows.reclaim_unused_shadows(session_id).await {
                counts.sessions_reclaimed += 1;
            }
        }
        Ok(())
    }

    // Passes over every pair the store names, keeping each pass that ran or skipped and only the
    // pairs this listing named.
    async fn sweep_pairs(
        &self,
        stop: &CancellationToken,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<(), CheckpointSweepError> {
        let pairs = self.read_pairs().await?;
        let listed: HashSet<PairKey> = pairs.iter().map(|pair| pair.key.clone()).collect();
        let mut session_windows = HashMap::new();
        let mut failure = None;
        for pair in pairs {
            if stop.is_cancelled() {
                break;
            }
            counts.pairs_examined += 1;
            let hold = match CaptureHold::session_if_present(
                &self.deps.reads,
                self.deps.data_folder.path(),
                pair.session_id,
            )
            .await
            {
                Ok(Some(hold)) => hold,
                result => {
                    if let Err(error) = result {
                        tracing::warn!(
                            session_id = %pair.session_id,
                            error = &error as &(dyn Error + 'static),
                            "could not admit capture maintenance"
                        );
                    }
                    lock(&self.passes).remove(&pair.key);
                    continue;
                }
            };
            let run_hold = if let Some((definition, run)) = pair.workflow_run {
                let Ok(run_hold) =
                    CaptureHold::owner(self.deps.data_folder.path(), &pair.key.owner_folder)
                else {
                    lock(&self.passes).remove(&pair.key);
                    continue;
                };
                let owner = self
                    .deps
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        read_workflow_run_session(reader, run, definition)
                            .map_err(CheckpointSweepError::from)
                    })
                    .await;
                if !matches!(owner, Ok(Some(id)) if id == pair.session_id) {
                    if let Err(error) = owner {
                        failure.get_or_insert(error);
                    }
                    lock(&self.passes).remove(&pair.key);
                    continue;
                }
                Some(run_hold)
            } else {
                None
            };
            let sweep_points = match self.read_sweep_points(&pair, &mut session_windows).await {
                Ok(read) => read,
                // Without the recorded points a pass could drop a capture, so none runs.
                Err(error) => {
                    lock(&self.passes).remove(&pair.key);
                    failure.get_or_insert(error);
                    continue;
                }
            };
            let last = lock(&self.passes).get(&pair.key).cloned();
            let packing = Arc::clone(&self.deps.packing);
            let root = self.deps.data_folder.clone();
            let owner = pair.key.owner_folder.clone();
            let common = pair.common_folder.clone();
            let now = self.deps.clock.now();
            let pass = self
                .deps
                .packing
                .folder_work()
                .finish_capture(hold, async move {
                    let _run = run_hold;
                    let owner = packing
                        .folder_work()
                        .run_blocking(move || root.select(&owner))
                        .await
                        .map_err(|error| PackingError::Folder(error.into()))?
                        .map_err(PackingError::Folder)?;
                    packing
                        .sweep_capture_folder(
                            pair.place.as_ref(),
                            &owner,
                            &common,
                            pair.key.lineage_id,
                            last.as_ref(),
                            sweep_points,
                            now,
                        )
                        .await
                });
            let swept = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                result = pass => result.unwrap_or_else(|error|Err(PackingError::Folder(error))),
            };
            let mut passes = lock(&self.passes);
            match swept {
                Ok(CaptureFolderSweep::Swept(pass)) => {
                    counts.pairs_swept += 1;
                    passes.insert(pair.key, pass);
                }
                Ok(CaptureFolderSweep::Skipped(pass)) => {
                    passes.insert(pair.key, pass);
                }
                Ok(CaptureFolderSweep::Absent | CaptureFolderSweep::RepositoryGone) => {
                    passes.remove(&pair.key);
                }
                Err(error) => {
                    tracing::warn!(
                        owner_folder = %pair.key.owner_folder.display(),
                        common_folder = %pair.common_folder.display(),
                        error = &error as &(dyn Error + 'static),
                        "a capture folder's sweep failed"
                    );
                    passes.remove(&pair.key);
                }
            }
        }
        lock(&self.passes).retain(|key, _| listed.contains(key));
        failure.map_or(Ok(()), Err)
    }

    // Every owner's repository, one pair per owner and repository by its canonical common git
    // folder; a row whose folder does not resolve is logged and left out.
    async fn read_pairs(&self) -> Result<Vec<Pair>, CheckpointSweepError> {
        let rows = self
            .deps
            .reads
            .read(ReadLength::Long, move |reader| {
                read_pair_rows(reader).map_err(CheckpointSweepError::from)
            })
            .await?;
        let mut canonical: HashMap<(Option<Place>, String), Option<PathBuf>> = HashMap::new();
        let mut pairs: Vec<Pair> = Vec::new();
        let mut positions: HashMap<PairKey, usize> = HashMap::new();
        let mut unplaced: HashMap<SessionId, HashSet<String>> = HashMap::new();
        for row in rows {
            let owner_folder = match &row.workflow_run {
                Some((definition, run)) => {
                    workflow_run_folder(self.deps.data_folder.path(), definition, run)
                }
                None => session_storage_folder(self.deps.data_folder.path(), &row.session_id),
            };
            let place = row.place.as_ref();
            if let Some(Place::Wsl(distribution)) = place
                && !sidekicks_platforms::wsl::is_live(
                    self.deps.packing.git().spawner(),
                    distribution,
                )
            {
                continue;
            }
            let plain = plain_capture_folder(&owner_folder, row.lineage_id);
            let spelling = row
                .common_folder
                .unwrap_or_else(|| plain.to_string_lossy().into_owned());
            let common_place = place.filter(|_| Path::new(&spelling) != plain);
            let lookup = (row.place.clone(), spelling.clone());
            if !canonical.contains_key(&lookup) {
                let resolved = match listed_folder_key(
                    self.deps.packing.git(),
                    common_place,
                    Path::new(&spelling),
                )
                .await
                {
                    Ok(resolved) => Some(resolved),
                    Err(error) => {
                        tracing::warn!(
                            common_folder = spelling.as_str(),
                            error = &error as &(dyn Error + 'static),
                            "a recorded repository's git folder does not resolve"
                        );
                        None
                    }
                };
                canonical.insert(lookup.clone(), resolved);
            }
            let common_folder = canonical.get(&lookup).cloned().flatten();
            let Some(common_folder) = common_folder else {
                if row.source == FROM_WINDOW {
                    unplaced.entry(row.session_id).or_default().insert(spelling);
                }
                continue;
            };
            let key = PairKey {
                owner_folder,
                lineage_id: row.lineage_id,
                common_folder,
            };
            let position = *positions.entry(key.clone()).or_insert_with(|| {
                pairs.push(Pair {
                    key,
                    common_folder: PathBuf::from(&spelling),
                    place: row.place.clone(),
                    session_id: row.session_id,
                    workflow_run: row.workflow_run,
                    window_spellings: HashSet::new(),
                    unplaced_spellings: HashSet::new(),
                });
                pairs.len() - 1
            });
            let pair = &mut pairs[position];
            if row.source == FROM_WINDOW {
                pair.window_spellings.insert(spelling);
            }
        }
        for pair in &mut pairs {
            if pair.workflow_run.is_none()
                && let Some(spellings) = unplaced.get(&pair.session_id)
            {
                pair.unplaced_spellings.clone_from(spellings);
            }
        }
        Ok(pairs)
    }

    // The points of `pair`'s session's windows on its repository and lineage, each window's
    // before-capture and, once taken, its after-capture, the commit of every point of the session's
    // windows whatever repository their rows spell, which the reclaim keeps, and the points of the
    // windows whose spelling no longer resolves; each session's windows are read once a pass, into
    // `session_windows`. A workflow run instead keeps its own canceled wave trees.
    async fn read_sweep_points(
        &self,
        pair: &Pair,
        session_windows: &mut HashMap<SessionId, Vec<WindowPointRow>>,
    ) -> Result<SweepPoints, CheckpointSweepError> {
        let session_id = pair.session_id;
        if let Some((_, run)) = pair.workflow_run {
            // A wave has no ref. Its event names the tree on this run's bound checkout.
            return self
                .deps
                .reads
                .read(ReadLength::Long, move |reader| {
                    let event = SessionEventType::WorkflowParallelJoinBranchesCanceled;
                    let wave_trees = reader
                        .prepare_cached(WAVE_TREES_SQL)?
                        .query_map(
                            named_params! {
                                "@sessionId": session_id.text().as_str(),
                                "@runId": run.text().as_str(),
                                "@type": event.as_str(),
                            },
                            |row| text_column(row, 0, closed_word::<GitObjectId>),
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(SweepPoints {
                        wave_trees,
                        ..SweepPoints::default()
                    })
                })
                .await;
        }
        let rows = match session_windows.entry(session_id) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => {
                let rows = self
                    .deps
                    .reads
                    .read(ReadLength::Long, move |reader| {
                        read_window_point_rows(reader, session_id)
                            .map_err(CheckpointSweepError::from)
                    })
                    .await?;
                unread.insert(rows)
            }
        };
        let points_spelled = |spellings: &HashSet<String>, is_own_lineage: bool| {
            rows.iter()
                .filter(|(spelling, lineage_id, _)| {
                    spellings.contains(spelling)
                        && (!is_own_lineage || *lineage_id == pair.key.lineage_id)
                })
                .flat_map(|(_, _, points)| points.iter().cloned())
                .collect::<Vec<SnapshotPoint>>()
        };
        Ok(SweepPoints {
            points: points_spelled(&pair.window_spellings, true),
            kept_commits: rows
                .iter()
                .flat_map(|(_, _, points)| points.iter().map(|point| point.commit.clone()))
                .collect(),
            unplaced_points: points_spelled(&pair.unplaced_spellings, false),
            wave_trees: Vec::new(),
        })
    }
}

// A window's recorded common git folder, the lineage of the mount it recorded, and its points.
type WindowPointRow = (String, RepoMountId, Vec<SnapshotPoint>);

// The rows of the pairs' read, in its order.
fn read_pair_rows(reader: &Connection) -> rusqlite::Result<Vec<PairRow>> {
    reader
        .prepare_cached(&PAIRS_SQL)?
        .query_map([], |row| {
            let definition_id =
                optional_text_column(row, 2, |text| WorkflowDefinitionId::new(&text))?;
            let workflow_run_id = optional_text_column(row, 3, |text| WorkflowRunId::new(&text))?;
            Ok(PairRow {
                source: row.get(0)?,
                session_id: text_column(row, 1, |text| SessionId::new(&text))?,
                workflow_run: definition_id.zip(workflow_run_id),
                common_folder: row.get(4)?,
                place: place_column(row, 5)?,
                lineage_id: text_column(row, 6, |text| RepoMountId::new(&text))?,
            })
        })?
        .collect()
}

// Each of `session_id`'s windows with a before-capture: its recorded common git folder, its mount's
// lineage and its points.
fn read_window_point_rows(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<WindowPointRow>> {
    reader
        .prepare_cached(WINDOW_POINTS_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| {
                let object = |index| optional_text_column(row, index, closed_word::<GitObjectId>);
                let mut points = Vec::with_capacity(2);
                for [commit, tree, base] in [[1, 2, 3], [4, 5, 6]] {
                    if let (Some(commit), Some(tree)) = (object(commit)?, object(tree)?) {
                        points.push(SnapshotPoint {
                            commit,
                            tree,
                            base: object(base)?,
                        });
                    }
                }
                let lineage_id = text_column(row, 7, |text| RepoMountId::new(&text))?;
                Ok((row.get(0)?, lineage_id, points))
            },
        )?
        .collect()
}

#[cfg(test)]
mod tests;
