//! A committed move carries captures under a new name within the same mount lineage. Each
//! step records the old common folder and both names before the move, so a restart can finish
//! without asking the old folder for permission. Only the newest move owns a pending chain.
//! Clearing its record and rewriting its rows commit together.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::data_folder::{read_workflow_run_folders, session_storage_root};
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::WriteError;

use super::write::{ReattachBindings, moved_sessions_guard, reattach_statements};
use super::{RepoMountReattachError, RepoMountReattachService};
use crate::git::turn_snapshot::capture_folder::carry::{CaptureCarry, CaptureMove};
use crate::git::turn_snapshot::capture_folder::{CAPTURES_SEGMENT, capture_folder_name};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::kept_index::remove_kept_indexes;
use crate::repo::mount::health::read_sessions_on_mount;
use crate::repo::mount::service::wire_root;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::service::{AttachedMount, WorkspaceServiceError};
use crate::trust_envelope::{components_equal, same_location};

/// A JSON array of the unfinished moves, oldest first.
pub(super) const CAPTURES_MOVED_FROM_METADATA_PATH: &str = "$.capturesMovedFrom";

/// The checkpoint store's part of a move. Its rows move in the mount transaction, while its
/// command windows follow the capture folders once every owner has been renamed.
#[derive(Clone, Copy)]
pub struct CheckpointRelocation {
    /// The common folder recorded on command windows.
    pub commands: CommonFolderColumn,
    /// Writes checkpoint paths under the new root or marks those left in the old one.
    pub statements: fn(&ProjectMove<'_>) -> Vec<WriteStatement>,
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
}

/// The run contexts' common folder, which a run's captures are found by; a context's captures are
/// of its workspace's mount's lineage.
pub const RUN_CONTEXT_COMMON_FOLDER: CommonFolderColumn = CommonFolderColumn {
    table: "run_execution_contexts",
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
static SELECT_UNCARRIED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}',
        metadata -> '{COMMON_DIR_METADATA_PATH}', lineage_id
   FROM repo_mounts
  WHERE json_extract(metadata, '{CAPTURES_MOVED_FROM_METADATA_PATH}') IS NOT NULL
  ORDER BY id"
    )
});

// The mount's record of its carry as its stored JSON, null once it is cleared or taken forward.
static SELECT_CARRY_RECORD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}'
   FROM repo_mounts
  WHERE id = @repo_mount_id"
    )
});

// Clears the record only while it is the one the carry read: a newer move clears it from the
// ended mount as it takes it forward, so the older carry's write is then refused whole.
static CLEAR_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_remove(metadata, '{CAPTURES_MOVED_FROM_METADATA_PATH}')
  WHERE id = @repo_mount_id AND metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}' = @record"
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
    /// The mount's record of its carry did not read as its list of old common folders.
    #[error("a moved mount's record of its carry could not be read")]
    Record(#[source] serde_json::Error),
    /// An owner's folder could not be listed, a common folder resolved or a capture folder
    /// renamed; a capture folder already at the new name is never replaced.
    #[error("a moved mount's capture folder could not be carried")]
    Folder(#[source] io::Error),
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
pub struct UncarriedCaptures(Vec<(RepoMountId, CaptureCarry)>);

struct UncarriedMount {
    repo_mount_id: RepoMountId,
    moved_from: String,
    moved_to: Option<String>,
    lineage_id: RepoMountId,
}

// What a carry reads before it writes: the mount's record as its stored JSON, and each column's
// distinct stored common folders in the rows of the carry's lineage.
struct CarryRead {
    record: String,
    stored: Vec<(CommonFolderColumn, Vec<String>)>,
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// Commits the move and all its checkpoint effects. A failed carry has no record to try
    /// later. Its notices and the corresponding undo exclusions are part of this same write.
    pub(super) async fn write_move(
        &self,
        mount: &AttachedMount,
        bindings: &ReattachBindings,
    ) -> Result<Vec<StatementResult>, RepoMountReattachError> {
        let left_behind = bindings.old_common_dir.is_some() && bindings.capture_move.is_none();
        let mut statements = reattach_statements(bindings);
        if let Some(checkpoints) = self.checkpoints {
            let to = Path::new(&bindings.canonical_root);
            if left_behind || !same_location(mount.place.as_ref(), to, &mount.canonical_root) {
                statements.extend((checkpoints.statements)(&ProjectMove {
                    place: mount.place.as_ref(),
                    lineage_id: mount.lineage_id,
                    from: &mount.canonical_root,
                    to: (!left_behind).then_some(to),
                    at: &bindings.now,
                }));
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
                return match self
                    .events
                    .emit_captures_left_behind(&sessions, &path, statements)
                    .await
                {
                    Ok(results) => Ok(results),
                    Err(error) => match error.into_write_error() {
                        Ok(write) => Err(write.into()),
                        Err(append) => Err(WorkspaceServiceError::Append(append).into()),
                    },
                };
            }
        }
        Ok(self.writer.write(statements).await?)
    }

    /// Registers the moves a stop interrupted before anything opens captures. An unreadable
    /// record is discarded with its cause. A failed database read or write fails the start.
    pub async fn expect_moved_captures(&self) -> Result<UncarriedCaptures, CaptureCarryError> {
        let uncarried = self
            .reads
            .read(ReadLength::Short, read_uncarried_mounts)
            .await?;
        let mut carries = Vec::with_capacity(uncarried.len());
        for mount in uncarried {
            let repo_mount_id = mount.repo_mount_id;
            let moves = serde_json::from_str::<Vec<CaptureMove>>(&mount.moved_from);
            let folder =
                serde_json::from_str::<PathBuf>(mount.moved_to.as_deref().unwrap_or("null"));
            let record = moves.and_then(|steps| {
                folder.map(|to| CaptureCarry::from_moves(mount.lineage_id, &steps, to))
            });
            match record {
                Ok(Some(carry)) => {
                    self.packing
                        .carries()
                        .expect_record(repo_mount_id, carry.clone());
                    carries.push((repo_mount_id, carry));
                }
                invalid => {
                    tracing::warn!(
                        %repo_mount_id,
                        error = ?invalid,
                        "discarding an unreadable capture move record"
                    );
                    self.writer
                        .write(vec![clear_carry_statement(
                            repo_mount_id,
                            &mount.moved_from,
                        )])
                        .await?;
                }
            }
        }
        Ok(UncarriedCaptures(carries))
    }

    /// Carries the captures of every moved mount in `uncarried`, as a move carries them. Run at
    /// the start, after [`expect_moved_captures`](Self::expect_moved_captures). Every mount's carry
    /// runs, and the ones that failed are answered together, each keeping its record for the next
    /// start.
    pub async fn carry_moved_captures(
        &self,
        uncarried: UncarriedCaptures,
    ) -> Result<(), SettleFailures<UncarriedMountFailure>> {
        let mut outcomes = Vec::with_capacity(uncarried.0.len());
        for (repo_mount_id, carry) in uncarried.0 {
            outcomes.push(
                self.carry_captures(repo_mount_id, &carry)
                    .await
                    .map_err(|source| UncarriedMountFailure {
                        repo_mount_id,
                        source,
                    }),
            );
        }
        settle_all(outcomes, START_CARRY_OPERATION).map(drop)
    }

    /// Renames each owner's capture folder of the moved repository `carry` names from each of its
    /// old names, oldest first, or, for a carry that renames nothing, removes each one's kept
    /// indexes, then, in one write, clears the mount's record of the carry as it was read and
    /// rewrites every stored common folder of the carry's lineage's rows that names an old one,
    /// which ends it. Every owner's folder is walked, since a name of the lineage is found only in
    /// the folders of its owners, a run bound in its session's own workspace among them. A record
    /// already gone, or changed by the write's time, was taken forward by a newer move, whose carry
    /// covers this one: nothing is written and the carry stays pending. Fails as the listing, a
    /// rename, a read or the write fails, the record and the pending carry then kept.
    pub(super) async fn carry_captures(
        &self,
        repo_mount_id: RepoMountId,
        carry: &CaptureCarry,
    ) -> Result<(), CaptureCarryError> {
        let columns: Vec<_> = std::iter::once(RUN_CONTEXT_COMMON_FOLDER)
            .chain(self.checkpoints.map(|checkpoints| checkpoints.commands))
            .collect();
        let lineage_id = carry.lineage_id();
        let read = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_carry(connection, repo_mount_id, lineage_id, &columns)
            })
            .await?;
        let Some(CarryRead { record, stored }) = read else {
            return Ok(());
        };
        let moved_from: Vec<CaptureMove> =
            serde_json::from_str(&record).map_err(CaptureCarryError::Record)?;

        let (old_names, new_name) = (carry.old_names(), carry.new_name());
        let data_folder = self.data_folder.clone();
        let owners = joined(tokio::task::spawn_blocking(move || owner_folders(&data_folder)).await)
            .map_err(CaptureCarryError::Folder)?;
        for owner in owners {
            let captures = owner.join(CAPTURES_SEGMENT);
            if carry.is_rename() {
                // Oldest first: a carry of an earlier move still running renames to the next name.
                for old_name in old_names {
                    self.packing
                        .move_capture_folder(&captures.join(old_name), &captures.join(new_name))
                        .await
                        .map_err(CaptureCarryError::Folder)?;
                }
            } else {
                // The folder keeps its name; its kept indexes go, the moved checkout's among them.
                let folder = captures.join(new_name);
                let _hold = self.packing.hold_capture_folder(&folder).await;
                joined(tokio::task::spawn_blocking(move || remove_kept_indexes(&folder)).await)
                    .map_err(CaptureCarryError::Folder)?;
            }
        }

        let moved_to = carry.moved_to().to_string_lossy();
        let mut statements = vec![clear_carry_statement(repo_mount_id, &record)];
        for (column, spellings) in stored {
            let mut moved = Vec::new();
            for spelling in spellings {
                if names_old_folder(&spelling, &moved_from, carry).await {
                    moved.push(spelling);
                }
            }
            if !moved.is_empty() {
                statements.push(rewrite_statement(column, &moved, &moved_to, lineage_id));
            }
        }
        #[cfg(test)]
        self.carry_write_pause.pass().await;
        match self.writer.write(statements).await {
            Ok(_written) => {
                self.packing.carries().finish(carry);
                Ok(())
            }
            Err(refused) if refused.refused_statement_index() == Some(CLEAR_CARRY_STATEMENT) => {
                Ok(())
            }
            Err(failed) => Err(failed.into()),
        }
    }
}

// The clear of the mount's record of its carry, which holds only while it is still `record`, as
// read.
fn clear_carry_statement(repo_mount_id: RepoMountId, record: &str) -> WriteStatement {
    WriteStatement {
        sql: CLEAR_CARRY_SQL.as_str().into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
            text_binding("@record", record),
        ]),
        expected_row_count: Some(1),
    }
}

// Whether the stored common folder `spelling` names one of `carry`'s old folders: by the record's
// own spelling `moved_from` first, else by its capture folder name in the carry's lineage. A
// spelling that does not resolve is another repository's folder the daemon cannot reach, so it is
// passed over with a log line.
async fn names_old_folder(
    spelling: &str,
    moved_from: &[CaptureMove],
    carry: &CaptureCarry,
) -> bool {
    let folder = Path::new(spelling);
    if moved_from
        .iter()
        .any(|step| components_equal(folder, &step.from))
    {
        return true;
    }
    if components_equal(folder, carry.moved_to()) {
        return false;
    }
    match capture_folder_name(carry.lineage_id(), folder).await {
        Ok(name) => carry.old_names().contains(&name),
        Err(unresolved) => {
            tracing::warn!(
                folder = %spelling,
                error = &unresolved as &(dyn Error + 'static),
                "a stored common folder could not be resolved, so a moved project's carry passes \
                 it over"
            );
            false
        }
    }
}

// Every owner's folder in the data folder: each session's storage folder and each workflow run's
// folder. Blocking.
fn owner_folders(data_folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut owners = Vec::new();
    if let Some(entries) = std::fs::read_dir(session_storage_root(data_folder)).none_if_missing()? {
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                owners.push(entry.path());
            }
        }
    }
    owners.extend(
        read_workflow_run_folders(data_folder)?
            .into_iter()
            .map(|run| run.folder),
    );
    Ok(owners)
}

fn read_uncarried_mounts(
    connection: &Connection,
) -> Result<Vec<UncarriedMount>, CaptureCarryError> {
    Ok(connection
        .prepare_cached(&SELECT_UNCARRIED_SQL)?
        .query_map([], |row| {
            Ok(UncarriedMount {
                repo_mount_id: text_column(row, 0, |text| RepoMountId::new(&text))?,
                moved_from: row.get(1)?,
                moved_to: row.get(2)?,
                lineage_id: text_column(row, 3, |text| RepoMountId::new(&text))?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

// The mount's record and the stored common folders of the rows of the lineage `lineage_id`, or
// `None` once its record is gone.
fn read_carry(
    connection: &Connection,
    repo_mount_id: RepoMountId,
    lineage_id: RepoMountId,
    columns: &[CommonFolderColumn],
) -> Result<Option<CarryRead>, CaptureCarryError> {
    let record: Option<String> = connection
        .prepare_cached(&SELECT_CARRY_RECORD_SQL)?
        .query_row(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(record) = record else {
        return Ok(None);
    };
    Ok(Some(CarryRead {
        record,
        stored: read_stored_common_folders(connection, lineage_id, columns)?,
    }))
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
) -> WriteStatement {
    let CommonFolderColumn {
        table,
        column: name,
        in_lineage,
    } = column;
    WriteStatement {
        sql: format!(
            "UPDATE {table} SET {name} = @moved_to
  WHERE {name} IN (SELECT value FROM json_each(@moved)) AND {in_lineage}"
        )
        .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@moved_to", moved_to),
            text_binding(
                "@moved",
                &serde_json::Value::from(moved.to_vec()).to_string(),
            ),
            text_binding("@lineage_id", lineage_id.text().as_str()),
        ]),
        expected_row_count: None,
    }
}
