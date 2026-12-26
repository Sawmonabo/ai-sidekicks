//! A standalone delete records its original folders in the same transaction as
//! the deleted event. Projection replay cannot create permission to remove files.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rusqlite::types::Value;
use rusqlite::{Connection, Row, Transaction};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::wsl;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::removal::{RemovalRoot, RunFolderIdentity};
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::damage::is_database_damage_error;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, place_value};
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use sidekicks_workspace::wsl::distribution_place;
use tokio_util::sync::CancellationToken;

use super::{RUNS_PER_DELETE_WRITE, RunToDelete, SELECT_RUN_TO_DELETE};
use crate::wsl::Request;

static RECORD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO workflow_run_removals(workflow_run_id, session_id, definition_id, storage)
     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (
       {SELECT_RUN_TO_DELETE} WHERE run.id = ?1 AND run.session_id = ?2
       AND version.definition_id = ?3 AND run.workflow_version_id = ?5
       AND COALESCE(mount.place, session.place) IS ?6)
     ON CONFLICT(workflow_run_id) DO UPDATE SET storage = excluded.storage
       WHERE session_id = excluded.session_id AND definition_id = excluded.definition_id"
    )
});

const STILL_OWED: &str = "workflow_run_id = ?1 AND session_id = ?2 AND definition_id = ?3
    AND storage = ?4 AND NOT EXISTS (SELECT 1 FROM workflow_runs WHERE id = ?1)";

static CHECK: LazyLock<String> =
    LazyLock::new(|| format!("SELECT 1 FROM workflow_run_removals WHERE {STILL_OWED}"));
static FINISH: LazyLock<String> =
    LazyLock::new(|| format!("DELETE FROM workflow_run_removals WHERE {STILL_OWED}"));
static PROGRESS: LazyLock<String> =
    LazyLock::new(|| format!("UPDATE workflow_run_removals SET storage = ?5 WHERE {STILL_OWED}"));
static PURGING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SELECT_RUN_TO_DELETE} WHERE run.id = ?1 AND run.session_id = ?2
       AND version.definition_id = ?3 AND session.state = ?4
       AND json_extract(COALESCE(mount.place, session.place), '$.distro') IS ?5"
    )
});

/// A pass could not read the next page of deleted runs. Each failed
/// removal keeps its own row and leaves the rest of the page available.
#[derive(Debug, thiserror::Error)]
pub enum RunRemovalReadError {
    /// The read pool could not run the page's query.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// SQLite could not list the owed folders.
    #[error(transparent)]
    Read(#[from] rusqlite::Error),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Storage {
    pub(super) host: Option<RunFolderIdentity>,
    pub(super) guest: Option<(WslPlace, RunFolderIdentity)>,
}

/// Original folders under a run's capture drain. A standalone removal can
/// outlive both the session and the run. Session purge uses its own live selection.
pub struct RunFolderRemoval {
    pub(super) run: WorkflowRunId,
    pub(super) session: SessionId,
    pub(super) definition: WorkflowDefinitionId,
    pub(super) storage: Storage,
}

impl RunFolderRemoval {
    /// Select both disks under the session and run drains. Fail while guest writes
    /// remain unconfirmed or a folder's original identity cannot be established.
    pub async fn select(
        data: &RemovalRoot,
        packing: &CapturePacking,
        session: SessionId,
        definition: WorkflowDefinitionId,
        run: WorkflowRunId,
        place: Option<&Place>,
    ) -> io::Result<Self> {
        let relative = workflow_run_folder(Path::new(""), &definition, &run);
        wsl::confirm_writes(packing.spawner(), Some(&relative)).await?;
        let root = data.clone();
        let folder = data.path().join(relative);
        let host = run_on_blocking_thread(move || root.select(&folder)?.run_identity()).await?;
        let guest = if let Some(place) = distribution_place(place) {
            let request = Request::SelectFolder(definition, run);
            Some((
                place.clone(),
                wsl::request(packing.spawner(), place, &request).await?,
            ))
        } else {
            None
        };
        Ok(Self {
            run,
            definition,
            session,
            storage: Storage {
                host: Some(host),
                guest,
            },
        })
    }

    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            run: text_column(row, 0, |text| WorkflowRunId::new(&text))?,
            session: text_column(row, 1, |text| SessionId::new(&text))?,
            definition: text_column(row, 2, |text| WorkflowDefinitionId::new(&text))?,
            storage: text_column(row, 3, |text| {
                serde_json::from_str(&text).map_err(StoredJsonFault::from)
            })?,
        })
    }

    fn statement(
        &self,
        sql: &'static str,
        extra: impl IntoIterator<Item = Value>,
    ) -> WriteStatement {
        let values = [
            Value::Text(self.run.text().as_str().to_owned()),
            Value::Text(self.session.text().as_str().to_owned()),
            Value::Text(self.definition.text().as_str().to_owned()),
            Value::Text(
                serde_json::to_string(&self.storage).expect("directory identities serialize"),
            ),
        ];
        WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Positional(values.into_iter().chain(extra).collect()),
            expected_row_count: Some(1),
        }
    }

    /// A recovered live run can supersede a stale removal for the same owner.
    /// Refuse a changed session, version or disk before deleting any run rows.
    pub(super) fn record(&self, run: &RunToDelete) -> WriteStatement {
        self.statement(
            &RECORD,
            [
                Value::Text(run.workflow_version_id.text().as_str().to_owned()),
                place_value(run.place.as_ref()),
            ],
        )
    }

    /// Check through the writer so even a queued rebuild must finish first.
    pub(super) async fn check(&self, writer: &DatabaseWriter) -> io::Result<()> {
        writer
            .write(vec![self.statement(&CHECK, [])])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Confirm a purge's current owner before using its fresh selection.
    pub(super) async fn check_purge(&self, writer: &DatabaseWriter) -> io::Result<()> {
        let distro = self
            .storage
            .guest
            .as_ref()
            .map(|(place, _)| place.distro.as_str().to_owned());
        writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(&PURGING),
                bindings: StatementBindings::Positional(vec![
                    Value::Text(self.run.to_string()),
                    Value::Text(self.session.to_string()),
                    Value::Text(self.definition.to_string()),
                    Value::Text(<&'static str>::from(SessionState::PurgeRequested).to_owned()),
                    Value::from(distro),
                ]),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Keep only the outstanding proofs. A crash before this write retries
    /// the original selection and can confirm an already absent run.
    pub(super) async fn finish(
        &self,
        writer: &DatabaseWriter,
        host_removed: bool,
        guest_removed: bool,
    ) -> io::Result<()> {
        let statement = if host_removed && guest_removed {
            self.statement(&FINISH, [])
        } else if host_removed && self.storage.host.is_some()
            || guest_removed && self.storage.guest.is_some()
        {
            let outstanding = Storage {
                host: if host_removed {
                    None
                } else {
                    self.storage.host.clone()
                },
                guest: if guest_removed {
                    None
                } else {
                    self.storage.guest.clone()
                },
            };
            let storage =
                serde_json::to_string(&outstanding).expect("directory identities serialize");
            self.statement(&PROGRESS, [Value::Text(storage)])
        } else {
            return Ok(());
        };
        writer
            .write(vec![statement])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }
}

/// Select captures only for runs in this backup generation. A projected
/// live run takes precedence over any older deletion awaiting cleanup.
pub fn live_run_captures(
    store: &Connection,
) -> rusqlite::Result<Vec<(WorkflowDefinitionId, WorkflowRunId)>> {
    let mut statement = store.prepare(
        "SELECT version.definition_id, run.id FROM workflow_runs AS run
            JOIN workflow_versions AS version ON version.id = run.workflow_version_id",
    )?;
    statement
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| WorkflowDefinitionId::new(&text))?,
                text_column(row, 1, |text| WorkflowRunId::new(&text))?,
            ))
        })?
        .collect()
}

/// Replace the backup's deletion authority with the destination's own proofs.
/// Preserve the exact bytes and partial progress only for runs absent in both
/// generations. A damaged local registry cannot authorize further removals.
pub fn restore_local_removals(
    staged: &Transaction<'_>,
    local: Option<&Connection>,
) -> rusqlite::Result<()> {
    fn read_local<T>(result: rusqlite::Result<T>) -> rusqlite::Result<Option<T>> {
        match result {
            Err(error) if is_database_damage_error(&error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "some local workflow removals could not be read from the damaged registry"
                );
                Ok(None)
            }
            other => other.map(Some),
        }
    }
    staged.execute("DELETE FROM workflow_run_removals", [])?;
    let Some(local) = local else { return Ok(()) };
    let mut insert = staged.prepare(
        "INSERT INTO workflow_run_removals
        (workflow_run_id, session_id, definition_id, storage)
        SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM workflow_runs WHERE id = ?1)",
    )?;
    let Some(mut statement) = read_local(local.prepare(
        "SELECT workflow_run_id, session_id, definition_id, storage
            FROM workflow_run_removals AS owed WHERE NOT EXISTS (
                SELECT 1 FROM workflow_runs WHERE id = owed.workflow_run_id)",
    ))?
    else {
        return Ok(());
    };
    let Some(mut rows) = read_local(statement.query([]))? else {
        return Ok(());
    };
    while let Some(Some(row)) = read_local(rows.next())? {
        insert.execute((
            row.get_ref(0)?.as_str()?,
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
            row.get_ref(3)?.as_str()?,
        ))?;
    }
    Ok(())
}

/// Retry each owed run once per checkpoint pass without starting a distribution.
/// Count every row examined. A page read failure stops only this part of the pass.
pub async fn retry_run_removals(
    reads: &DatabaseReadPool,
    writer: &Arc<DatabaseWriter>,
    packing: &Arc<CapturePacking>,
    data: &RemovalRoot,
    stop: &CancellationToken,
    examined: &mut u64,
) -> Result<(), RunRemovalReadError> {
    let mut after = String::new();
    while !stop.is_cancelled() {
        let page = reads
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare_cached(
                    "SELECT workflow_run_id, session_id, definition_id, storage
                 FROM workflow_run_removals AS owed WHERE workflow_run_id > ?1
                 AND NOT EXISTS (SELECT 1 FROM workflow_runs WHERE id = owed.workflow_run_id)
                 ORDER BY workflow_run_id LIMIT ?2",
                )?;
                let entries = statement.query_map((after, RUNS_PER_DELETE_WRITE), |row| {
                    Ok((row.get::<_, String>(0)?, RunFolderRemoval::read(row)))
                })?;
                Ok::<_, RunRemovalReadError>(entries.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let last = page.len() < RUNS_PER_DELETE_WRITE;
        let Some((id, _)) = page.last() else { break };
        after = id.clone();
        for (_, entry) in page {
            if stop.is_cancelled() {
                return Ok(());
            }
            *examined = examined.saturating_add(1);
            let owed = match entry {
                Ok(owed) => owed,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a deleted workflow run's folder record could not be read"
                    );
                    continue;
                }
            };
            let run = owed.run;
            let retry = owed.retry(data, packing, writer);
            let Some(result) = stop.run_until_cancelled(retry).await else {
                return Ok(());
            };
            if let Err(error) = result {
                tracing::warn!(
                    %run, error = &error as &(dyn Error + 'static),
                    "a deleted workflow run's folder is still awaiting removal"
                );
            }
        }
        if last {
            break;
        }
    }
    Ok(())
}
