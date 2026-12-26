//! A move records both capture names before any rename. A restart or a later
//! move can settle that record without reopening the original project. Clearing
//! the record, rewriting rows and reporting failed owners commit together.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use notify::Watcher;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::data_folder::{read_workflow_run_folders, session_storage_root};
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, json_list_binding, nullable_text_binding,
    text_binding,
};
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventEmitError};
use tokio_util::sync::CancellationToken;

use super::write::{ReattachBindings, moved_sessions_guard, reattach_statements};
use super::{RepoMountReattachError, RepoMountReattachService, ensure_requested};
use crate::git::turn_snapshot::capture_folder::carry::{
    CaptureCarry, CaptureMove, CaptureReservation, RelocationError, SettledMove,
};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::folder_work::CaptureHold;
use crate::repo::mount::health::read_sessions_on_mount;
use crate::repo::mount::service::wire_root;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::service::{AttachedMount, WorkspaceServiceError};
use crate::trust_envelope::same_location;

/// The capture names awaiting a rename on this mount.
pub(super) const CAPTURES_MOVED_FROM_METADATA_PATH: &str = "$.capturesMovedFrom";

/// An independent indication that a move awaits settlement even if its names are missing.
pub(super) const CAPTURE_ORIGIN: &str = "$.captureOrigin";

/// The checkpoint store's part of a move, committed with the corresponding carry outcome.
#[derive(Clone, Copy)]
pub struct CheckpointRelocation {
    /// The common folder recorded on command windows.
    pub commands: CommonFolderColumn,
    /// Writes checkpoint paths under the new root or marks those left in the old one.
    pub statements: fn(&ProjectMove<'_>) -> Vec<WriteStatement>,
    /// Keep successful moves and restore failed owners' original paths. None means all failed.
    pub settle: fn(RepoMountId, Option<&[SessionId]>) -> WriteStatement,
}

/// The mount lineage and roots a checkpoint move uses.
pub struct ProjectMove<'a> {
    /// The filesystem that owns both path spellings.
    pub place: Option<&'a Place>,
    /// The project's stable capture lineage.
    pub lineage_id: RepoMountId,
    /// The previous project root.
    pub from: &'a Path,
    /// The destination, absent if these checkpoints must stay behind.
    pub to: Option<&'a Path>,
    /// The instant of the move.
    pub at: &'a WireInstant,
    /// Limit an exclusion to the sessions whose individual rename failed.
    pub left_sessions: Option<&'a [SessionId]>,
}

/// A stored column holding the common git folder of the repository a capture was taken from, which
/// a move rewrites to the folder's new path in the rows of the moved mount's lineage.
#[derive(Clone, Copy, Debug)]
pub struct CommonFolderColumn {
    /// The table.
    pub table: &'static str,
    /// The column.
    pub column: &'static str,
    /// The SQL condition that keeps the table's rows whose captures are in the capture folders of
    /// the mount lineage `@lineage_id`; written beside the table, since this crate names no table
    /// of a crate above it.
    pub in_lineage: &'static str,
    /// The owner predicate excluding failed sessions and workflow runs from a rename.
    pub carried: &'static str,
}

/// The run contexts' common folder, which a run's captures are found by; a context's captures are
/// of its workspace's mount's lineage.
pub const RUN_CONTEXT_COMMON_FOLDER: CommonFolderColumn = CommonFolderColumn {
    table: "run_execution_contexts",
    carried: "run_id NOT IN (SELECT value FROM json_each(@left, '$.runs'))
              AND (session_id NOT IN (SELECT value FROM json_each(@left, '$.sessions'))
                   OR run_id IN (SELECT value FROM json_each(@left, '$.carriedRuns')))",
    column: "git_common_dir",
    in_lineage: "workspace_id IN (SELECT workspace.id FROM workspaces AS workspace
    JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
    WHERE mount.lineage_id = @lineage_id)",
};

// What a log line names the start's carries as.
const START_CARRY_OPERATION: &str = "carrying the moved projects' captures";

// The position of the carry's clear of its record, which refuses once a newer move took it.
const CLEAR_CARRY_STATEMENT: usize = 0;

// A move still to finish belongs to its last mount even if it has since been detached.
const RECOVERABLE: &str = "mount.id <> mount.lineage_id AND EXISTS (
    SELECT 1 FROM repo_mounts older
     WHERE older.lineage_id=mount.lineage_id AND older.rowid < mount.rowid)
    AND NOT EXISTS (
    SELECT 1 FROM repo_mounts newer
     WHERE newer.lineage_id=mount.lineage_id AND newer.rowid > mount.rowid)";

static SELECT_UNCARRIED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, lineage_id, {RECOVERABLE} FROM repo_mounts AS mount
          WHERE metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}' IS NOT NULL
             OR metadata -> '{CAPTURE_ORIGIN}' IS NOT NULL ORDER BY id"
    )
});

// A move takes the next row in its lineage. Read the time and previous root
// from those rows even if either part of the capture metadata is unreadable.
static SELECT_CARRY_RECORD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT coalesce(mount.metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}', 'null'),
                mount.metadata -> '{COMMON_DIR_METADATA_PATH}', mount.place,
                previous.canonical_root, mount.attached_at,
                previous.metadata -> '{COMMON_DIR_METADATA_PATH}',
                mount.metadata -> '{CAPTURE_ORIGIN}',
                mount.metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}' IS NULL
                  AND coalesce(mount.metadata ->> '{CAPTURE_ORIGIN}.freshFrom' = previous.id, 0)
           FROM repo_mounts AS mount
           JOIN repo_mounts AS previous ON previous.rowid = (
                SELECT older.rowid FROM repo_mounts AS older
                 WHERE older.lineage_id = mount.lineage_id AND older.rowid < mount.rowid
                 ORDER BY older.rowid DESC LIMIT 1)
          WHERE mount.id = @repo_mount_id AND mount.lineage_id = @lineage_id
            AND {RECOVERABLE}
            AND (mount.metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}' IS NOT NULL
              OR mount.metadata -> '{CAPTURE_ORIGIN}' IS NOT NULL)"
    )
});

// A workspace moved here already existed when the new mount was attached.
// Include later archives, but never a new session, a workflow's workspace or a purge.
static SELECT_MOVED_SESSIONS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT session.id
           FROM repo_mounts AS mount
           JOIN workspaces AS workspace ON workspace.repo_mount_id = mount.id
           JOIN sessions AS session ON session.id = workspace.session_id
          WHERE mount.id = @repo_mount_id AND workspace.workflow_run_id IS NULL
            AND workspace.created_at <= mount.attached_at AND session.state <> '{}'
          ORDER BY session.id",
        <&'static str>::from(SessionState::PurgeRequested)
    )
});

// A concurrent recovery can have settled the move. Refuse the whole write then.
static CLEAR_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_remove(metadata, '{CAPTURES_MOVED_FROM_METADATA_PATH}',
                               '{CAPTURE_ORIGIN}')
  WHERE id = @repo_mount_id
    AND (metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}' IS NOT NULL
         OR metadata -> '{CAPTURE_ORIGIN}' IS NOT NULL)
    AND coalesce(metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}', 'null') = @record
    AND metadata -> '{CAPTURE_ORIGIN}' IS @origin"
    )
});

/// Why a moved mount's captures were not carried; what was renamed stays renamed, and the next
/// start's carry finishes the rest.
#[derive(Debug, thiserror::Error)]
pub enum CaptureCarryError {
    /// A read did not reach the database.
    #[error("the moved mounts' rows did not reach the database")]
    Read(#[from] DatabaseReadError),
    /// A stored row did not read as its type.
    #[error("a moved mount's row could not be read")]
    Row(#[from] rusqlite::Error),
    /// A stopped worker or guest has not confirmed the final disk location.
    #[error("the capture move has not been confirmed")]
    Unconfirmed(#[source] io::Error),
    /// The exclusion and its notices could not be committed.
    #[error("the earlier captures could not be reported")]
    Notice(#[from] SessionEventEmitError),
    /// The rewritten rows were not kept.
    #[error("a moved mount's rewritten rows were not kept")]
    Write(#[from] WriteError),
}

/// One moved mount whose carry failed, its record kept for the next start.
#[derive(Debug, thiserror::Error)]
#[error("repo mount {repo_mount_id}'s captures were not carried to its new folder")]
pub struct UncarriedMountFailure {
    /// The mount.
    pub repo_mount_id: RepoMountId,
    /// Why.
    #[source]
    pub source: CaptureCarryError,
}

/// The carries of the moved mounts a stop left, held pending by
/// [`expect_moved_captures`](RepoMountReattachService::expect_moved_captures) and run by
/// [`carry_moved_captures`](RepoMountReattachService::carry_moved_captures).
#[derive(Debug)]
pub struct UncarriedCaptures(Vec<(RepoMountId, RepoMountId, CaptureReservation)>);

struct CarryRead {
    mount: RepoMountId,
    record: String,
    origin: Option<String>,
    fresh: bool,
    common: Option<String>,
    place: Option<Place>,
    old_common: Option<String>,
    previous: FilesystemPath,
    at: WireInstant,
    sessions: Vec<SessionId>,
    stored: Vec<(CommonFolderColumn, Vec<String>)>,
}

enum Owner {
    Session(SessionId),
    Workflow(WorkflowRunId),
}

#[derive(Default, serde::Serialize)]
struct LeftBehind {
    sessions: Vec<SessionId>,
    runs: Vec<WorkflowRunId>,
    #[serde(rename = "carriedRuns")]
    carried_runs: Vec<WorkflowRunId>,
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// Record the names for a carry, or settle a move without one immediately.
    /// The exclusion and its notices always commit in the same write.
    pub(super) async fn write_move(
        &self,
        mount: &AttachedMount,
        bindings: &ReattachBindings,
        cancellation: &CancellationToken,
    ) -> Result<Vec<StatementResult>, RepoMountReattachError> {
        let left_behind = bindings.old_common_dir.is_some() && bindings.capture_move.is_none();
        let mut statements = reattach_statements(bindings);
        if let Some(checkpoints) = self.checkpoints {
            let to = Path::new(&bindings.canonical_root);
            if bindings.old_common_dir.is_some()
                || !same_location(mount.place.as_ref(), to, &mount.canonical_root)
            {
                statements.extend((checkpoints.statements)(&ProjectMove {
                    place: mount.place.as_ref(),
                    lineage_id: mount.lineage_id,
                    from: &mount.canonical_root,
                    to: (!left_behind).then_some(to),
                    at: &bindings.now,
                    left_sessions: None,
                }));
                if bindings.old_common_dir.is_none() {
                    statements.push((checkpoints.settle)(mount.lineage_id, Some(&[])));
                }
            }
        }
        if left_behind {
            let repo_mount_id = mount.id;
            let sessions = self
                .reads
                .read(ReadLength::Short, move |connection| {
                    read_sessions_on_mount(connection, repo_mount_id)
                        .map_err(RepoMountReattachError::from)
                })
                .await?;
            statements.push(moved_sessions_guard(bindings.new_repo_mount_id, &sessions));
            if !sessions.is_empty() {
                let path = wire_root(&mount.canonical_root)?;
                ensure_requested(cancellation)?;
                return match self
                    .events
                    .emit_captures_left_behind(&sessions, &path, statements, Some(cancellation))
                    .await
                {
                    Ok(results) => Ok(results),
                    Err(SessionEventEmitError::Append(SessionEventAppendError::Append(
                        EventAppendError::Canceled,
                    ))) => Err(RepoMountReattachError::Canceled),
                    Err(error) => match error.into_write_error() {
                        Ok(write) => Err(write.into()),
                        Err(append) => Err(WorkspaceServiceError::Append(append).into()),
                    },
                };
            }
        }
        ensure_requested(cancellation)?;
        Ok(self.writer.write(statements).await?)
    }

    /// Reserve each interrupted move before recovery opens any capture folder.
    /// A database read failure stops startup. Each record is decoded independently.
    pub async fn expect_moved_captures(&self) -> Result<UncarriedCaptures, CaptureCarryError> {
        let mounts = self
            .reads
            .read(ReadLength::Short, read_uncarried_mounts)
            .await?;
        Ok(UncarriedCaptures(
            mounts
                .into_iter()
                .filter_map(|(mount, lineage, recoverable)| {
                    if !recoverable {
                        tracing::warn!(
                            %mount,
                            %lineage,
                            "ignoring a capture move outside the current lineage step"
                        );
                        return None;
                    }
                    let reservation = self.packing.carries().reserve(lineage);
                    self.packing.carries().pending(lineage);
                    Some((mount, lineage, reservation))
                })
                .collect(),
        ))
    }

    /// Finish every reserved move. An unconfirmed file or database write stays pending.
    pub async fn carry_moved_captures(
        &self,
        uncarried: UncarriedCaptures,
    ) -> Result<(), SettleFailures<UncarriedMountFailure>> {
        let mut outcomes = Vec::with_capacity(uncarried.0.len());
        for (repo_mount_id, lineage, _reservation) in uncarried.0 {
            outcomes.push(
                self.carry_captures(repo_mount_id, lineage)
                    .await
                    .map_err(|source| UncarriedMountFailure {
                        repo_mount_id,
                        source,
                    }),
            );
        }
        settle_all(outcomes, START_CARRY_OPERATION).map(drop)
    }

    // Serialize the read, disk work and guarded settlement. A retry must not
    // move a store a first attempt has just decided to leave in place.
    pub(super) async fn carry_captures(
        &self,
        repo_mount_id: RepoMountId,
        lineage_id: RepoMountId,
    ) -> Result<(), CaptureCarryError> {
        #[cfg(test)]
        self.carry_write_pause.pass().await;
        let _hold = self.capture_moves.acquire(lineage_id).await;
        let columns: Vec<_> = std::iter::once(RUN_CONTEXT_COMMON_FOLDER)
            .chain(self.checkpoints.map(|checkpoints| checkpoints.commands))
            .collect();
        let read = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_carry(connection, repo_mount_id, lineage_id, &columns)
            })
            .await?;
        let Some(read) = read else { return Ok(()) };
        let movement = ProjectMove {
            place: read.place.as_ref(),
            lineage_id,
            from: Path::new(read.previous.as_str()),
            to: None,
            at: &read.at,
            left_sessions: None,
        };
        let mut statements = vec![clear_carry_statement(&read)];
        let (left, settled) = match self.relocate(&read, lineage_id, &mut statements).await {
            Ok((left, settled)) => (left, Some(settled)),
            Err(RelocationError::Unconfirmed(error)) => {
                return Err(CaptureCarryError::Unconfirmed(error));
            }
            Err(RelocationError::Failed(error)) if read.fresh => {
                return Err(CaptureCarryError::Unconfirmed(error));
            }
            Err(RelocationError::Failed(error)) => {
                tracing::warn!(
                    %repo_mount_id,
                    error = &error as &(dyn Error + 'static),
                    "the project's earlier captures stay in the original folder"
                );
                (LeftBehind::default(), None)
            }
        };
        if !read.fresh
            && let Some(checkpoints) = self.checkpoints
        {
            if settled.is_none() || !left.sessions.is_empty() {
                statements.extend((checkpoints.statements)(&ProjectMove {
                    to: None,
                    left_sessions: settled.as_ref().map(|_| left.sessions.as_slice()),
                    ..movement
                }));
            }
            statements.push((checkpoints.settle)(
                lineage_id,
                settled.as_ref().map(|_| left.sessions.as_slice()),
            ));
        }
        let mut sessions = read.sessions;
        if settled.is_some() {
            sessions.retain(|session| left.sessions.contains(session));
        }
        if sessions.is_empty() {
            if let Err(error) = self.writer.write(statements).await {
                if error.refused_statement_index() == Some(CLEAR_CARRY_STATEMENT) {
                    return Ok(());
                }
                return Err(error.into());
            }
        } else if let Err(error) = self
            .events
            .emit_captures_left_behind(&sessions, &read.previous, statements, None)
            .await
        {
            if error.refused_statement_index() == Some(CLEAR_CARRY_STATEMENT) {
                return Ok(());
            }
            return Err(error.into());
        }
        let location = settled.or_else(|| {
            Some(SettledMove {
                place: read.place,
                to: serde_json::from_str(read.common.as_deref()?).ok()?,
                owners: Vec::new(),
            })
        });
        self.packing.carries().record(lineage_id, location);
        Ok(())
    }

    async fn relocate(
        &self,
        read: &CarryRead,
        lineage_id: RepoMountId,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<(LeftBehind, SettledMove), RelocationError> {
        let to: PathBuf = serde_json::from_str(read.common.as_deref().unwrap_or("null"))
            .map_err(io::Error::from)?;
        let place = read.place.as_ref();
        let mut left = LeftBehind::default();
        let mut settled = SettledMove {
            place: read.place.clone(),
            to,
            owners: Vec::new(),
        };
        let data = self.data_folder.clone();
        let owners = joined(tokio::task::spawn_blocking(move || owner_folders(&data)).await)
            .map_err(RelocationError::Unconfirmed)?;
        if read.fresh {
            // The original write already reported any refusal. No prior
            // common folder or checkpoint is reassigned by this step.
            let old: Option<PathBuf> =
                serde_json::from_str(read.old_common.as_deref().unwrap_or("null"))
                    .map_err(io::Error::from)?;
            if !old
                .as_deref()
                .is_some_and(|old| same_location(place, old, &settled.to))
            {
                for (_, folder) in owners {
                    CaptureCarry::prepare_fresh(
                        &self.packing,
                        &self.data_folder,
                        &folder,
                        lineage_id,
                        place,
                        &settled.to,
                    )
                    .await
                    .map_err(RelocationError::Unconfirmed)?;
                }
            }
            return Ok((left, settled));
        }
        let moves: [CaptureMove; 1] =
            serde_json::from_str(&read.record).map_err(io::Error::from)?;
        let old: PathBuf = serde_json::from_str(read.old_common.as_deref().unwrap_or("null"))
            .map_err(io::Error::from)?;
        let carry = Arc::new(
            CaptureCarry::from_move(
                read.mount,
                lineage_id,
                place,
                &moves[0],
                &old,
                settled.to.clone(),
            )
            .ok_or_else(|| io::Error::other("the capture move has invalid names"))?,
        );
        for (owner, folder) in owners {
            let moved = match CaptureHold::owner(&self.data_folder, &folder) {
                Ok(hold) => {
                    let packing = Arc::clone(&self.packing);
                    let carry = Arc::clone(&carry);
                    let place = read.place.clone();
                    let path = folder.clone();
                    self.packing
                        .folder_work()
                        .finish_capture(Arc::clone(&hold), async move {
                            carry.relocate(&packing, place.as_ref(), &path).await
                        })
                        .await
                        .map_err(RelocationError::Unconfirmed)?
                        .map(|found| found.then_some(hold))
                }
                Err(error) => Err(RelocationError::Failed(error)),
            };
            match moved {
                Err(RelocationError::Unconfirmed(error)) => {
                    return Err(RelocationError::Unconfirmed(error));
                }
                Err(RelocationError::Failed(error)) => {
                    tracing::warn!(
                        %lineage_id,
                        folder = %folder.display(),
                        error = &error as &(dyn Error + 'static),
                        "leaving this owner's earlier captures in place"
                    );
                    match owner {
                        Owner::Session(session) => left.sessions.push(session),
                        Owner::Workflow(run) => left.runs.push(run),
                    }
                }
                Ok(hold) => {
                    if let Some(hold) = hold {
                        settled.owners.push((folder, hold));
                    }
                    if let Owner::Workflow(run) = owner {
                        left.carried_runs.push(run);
                    }
                }
            }
        }
        for (column, spellings) in &read.stored {
            // These anchors were canonical when recorded. A symlink now
            // standing at an older location must not reassign earlier points.
            let moved: Vec<_> = spellings
                .iter()
                .filter(|spelling| same_location(place, Path::new(spelling), &old))
                .cloned()
                .collect();
            if !moved.is_empty() {
                statements.push(rewrite_statement(
                    *column,
                    &moved,
                    &carry.moved_to().to_string_lossy(),
                    lineage_id,
                    &left,
                ));
            }
        }
        Ok((left, settled))
    }
}

// The clear of the mount's record of its carry, which holds only while it is still `record`, as
// read.
fn clear_carry_statement(read: &CarryRead) -> WriteStatement {
    WriteStatement {
        sql: CLEAR_CARRY_SQL.as_str().into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@repo_mount_id", read.mount.text().as_str()),
            text_binding("@record", &read.record),
            nullable_text_binding("@origin", read.origin.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}

// Every owner's folder in the data folder: each session's storage folder and each workflow run's
// folder. Blocking.
fn owner_folders(data_folder: &Path) -> io::Result<Vec<(Owner, PathBuf)>> {
    let mut owners = Vec::new();
    if let Some(entries) = std::fs::read_dir(session_storage_root(data_folder)).none_if_missing()? {
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir()
                && let Some(name) = name.to_str()
                && let Ok(session) = SessionId::new(name)
            {
                owners.push((Owner::Session(session), entry.path()));
            }
        }
    }
    owners.extend(
        read_workflow_run_folders(data_folder)?
            .into_iter()
            .filter_map(|run| {
                WorkflowRunId::new(&run.run)
                    .ok()
                    .map(|id| (Owner::Workflow(id), run.folder))
            }),
    );
    Ok(owners)
}

fn read_uncarried_mounts(
    connection: &Connection,
) -> Result<Vec<(RepoMountId, RepoMountId, bool)>, CaptureCarryError> {
    Ok(connection
        .prepare_cached(&SELECT_UNCARRIED_SQL)?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| RepoMountId::new(&text))?,
                text_column(row, 1, |text| RepoMountId::new(&text))?,
                row.get(2)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_carry(
    connection: &Connection,
    repo_mount_id: RepoMountId,
    lineage_id: RepoMountId,
    columns: &[CommonFolderColumn],
) -> Result<Option<CarryRead>, CaptureCarryError> {
    let id = repo_mount_id.text();
    let lineage = lineage_id.text();
    let read = connection
        .prepare_cached(&SELECT_CARRY_RECORD_SQL)?
        .query_row(
            named_params! {
                "@repo_mount_id": id.as_str(),
                "@lineage_id": lineage.as_str(),
            },
            |row| {
                Ok(CarryRead {
                    mount: repo_mount_id,
                    record: row.get(0)?,
                    common: row.get(1)?,
                    place: place_column(row, 2)?,
                    previous: text_column(row, 3, FilesystemPath::new)?,
                    at: text_column(row, 4, WireInstant::try_from)?,
                    old_common: row.get(5)?,
                    origin: row.get(6)?,
                    fresh: row.get(7)?,
                    sessions: Vec::new(),
                    stored: Vec::new(),
                })
            },
        )
        .optional()?;
    let Some(mut read) = read else {
        return Ok(None);
    };
    if read.fresh {
        return Ok(Some(read));
    }
    read.sessions = connection
        .prepare_cached(&SELECT_MOVED_SESSIONS)?
        .query_map(named_params! { "@repo_mount_id": id.as_str() }, |row| {
            text_column(row, 0, |text| SessionId::new(&text))
        })?
        .collect::<rusqlite::Result<_>>()?;
    read.stored = read_stored_common_folders(connection, lineage_id, columns)?;
    Ok(Some(read))
}

// Each column's distinct stored common folders in the rows of the lineage `lineage_id`.
fn read_stored_common_folders(
    connection: &Connection,
    lineage_id: RepoMountId,
    columns: &[CommonFolderColumn],
) -> Result<Vec<(CommonFolderColumn, Vec<String>)>, CaptureCarryError> {
    let mut stored = Vec::with_capacity(columns.len());
    for column in columns {
        let CommonFolderColumn {
            table,
            column: name,
            in_lineage,
            ..
        } = *column;
        let spellings = connection
            .prepare_cached(&format!(
                "SELECT DISTINCT {name} FROM {table} WHERE {name} IS NOT NULL AND {in_lineage}"
            ))?
            .query_map(
                named_params! { "@lineage_id": lineage_id.text().as_str() },
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        stored.push((*column, spellings));
    }
    Ok(stored)
}

// Rewrites `column` from each of `moved` to `moved_to` in the rows of the lineage `lineage_id`.
fn rewrite_statement(
    column: CommonFolderColumn,
    moved: &[String],
    moved_to: &str,
    lineage_id: RepoMountId,
    left: &LeftBehind,
) -> WriteStatement {
    let CommonFolderColumn {
        table,
        column: name,
        in_lineage,
        carried,
    } = column;
    WriteStatement {
        sql: format!(
            "UPDATE {table} SET {name} = @moved_to
  WHERE {name} IN (SELECT value FROM json_each(@moved)) AND {in_lineage} AND {carried}"
        )
        .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@moved_to", moved_to),
            text_binding(
                "@left",
                &serde_json::to_string(left).expect("owner IDs are text"),
            ),
            json_list_binding("@moved", &moved),
            text_binding("@lineage_id", lineage_id.text().as_str()),
        ]),
        expected_row_count: None,
    }
}
