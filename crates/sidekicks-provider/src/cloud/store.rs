//! Reads of the cloud projection. A task not yet listed supplies its submission to the poll,
//! but has no state to show.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, Row, named_params, params};
use serde::de::DeserializeOwned;
use sidekicks_contracts::cloud::{
    CloudEnvironment, CloudEnvironmentLabel, CloudEnvironmentListResponse,
    CloudTaskCheckpointedPayload, CloudTaskId, CloudTaskReported, CloudTaskRevision,
    CloudTaskState, CloudTaskSubmission, CloudTaskSubscribeFrame, CloudTaskView, CloudWork,
};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::wire::integer::count_bound;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::session_place::read_session_place;
use sidekicks_store::database::statement::place_value;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::events::session::ownership::writable_sql;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_workspace::project::records::session_project_sql;

use super::{CloudCommands, CloudOperation, CloudTarget};
use crate::driver::registry::ProviderRegistry;
use crate::installation::read_place_reading;

/// The task and frame, a submission receipt, two environment reads, two polling reads,
/// three recovery reads and Undo.
pub const CLOUD_STORE_STATEMENT_CAPACITY: usize = 11;

/// The checkpoints whose changes still belong to a session, including after partial Undo.
pub const ACTIVE_BRING_BACKS: &str =
    "SELECT session_id, json_extract(work, '$.bringBack.snapshotId') AS snapshot_id,
            retained_file_count
     FROM cloud_tasks WHERE bring_back_claim IS NULL AND retained_file_count > 0";

/// Pending versions may have been published but have no durable file result yet.
pub const PENDING_BRING_BACKS: &str =
    "SELECT session_id, bring_back_claim AS snapshot_id FROM cloud_tasks
     WHERE bring_back_claim IS NOT NULL";

/// Sessions that may have kept copies before the first patch checkpoint was committed.
pub const BRING_BACK_SESSIONS: &str =
    "SELECT session_id FROM cloud_tasks WHERE environment IS NOT NULL";

/// The event preceding admission of this daemon's writes. Earlier claims may need recovery.
#[derive(Clone, Copy)]
pub struct BringBackCutoff(i64);

/// One interrupted claim, paged without decoding other claims' plans.
#[derive(Clone)]
pub struct PendingBringBack {
    /// Take this session's transition before loading the plan.
    pub session_id: SessionId,
    revision: String,
}

static PROJECT_ENVIRONMENT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(coalesce(c.work,c.submission), '$.environment'),
                json_extract(coalesce(c.work,c.submission), '$.environmentId')
           FROM cloud_tasks c WHERE c.account_id = @account AND c.environment IS NOT NULL
           AND {} = {} ORDER BY c.submitted_at DESC, c.message_id DESC LIMIT 1",
        session_project_sql("c.session_id"),
        session_project_sql("@session"),
    )
});

/// The database reads needed by a cloud call.
#[derive(Clone)]
pub struct CloudStore {
    /// The daemon's read pool.
    pub reads: Arc<DatabaseReadPool>,
}

/// A failed projection read.
#[derive(Debug, thiserror::Error)]
pub enum CloudReadError {
    /// No connection could be obtained.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A stored task could not be read.
    #[error("the session's cloud work could not be read")]
    Database(#[from] rusqlite::Error),
    /// A checkpoint event disagrees with the claim in the task projection.
    #[error("the interrupted cloud patch does not match its task")]
    InconsistentClaim,
}

/// A task's account and the work to show, absent before the first report.
pub struct StoredTask {
    /// The account at submission, even after the lead switches.
    pub account: ProviderAccountId,
    /// The latest report.
    pub work: Option<CloudWork>,
    /// A checkpoint awaits its local file result, even if the provider reports ready.
    pub has_pending_bring_back: bool,
    /// The submission or most recent claim, even after Undo.
    pub revision: CloudTaskRevision,
}

/// The key of a single cloud list call.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PollGroup {
    /// The driver which submitted these tasks, independent of the current lead.
    pub provider: ProviderId,
    /// The installation serving this session, including its distribution.
    pub place: Option<Place>,
    /// The submitting account.
    pub account: ProviderAccountId,
    /// Only tasks in this environment are requested together.
    pub environment: CloudEnvironmentLabel,
}

/// The tasks still waiting for a report or a result.
pub struct PendingTask {
    /// The provider's task id.
    pub id: CloudTaskId,
    /// Where to append the result.
    pub session_id: SessionId,
    /// The details required by the first and subsequent reports.
    pub submission: CloudTaskSubmission,
    /// Whether no state has been seen yet.
    pub unlisted: bool,
}

impl CloudStore {
    /// Authorize a command only in the work's own place. The driver rechecks the resolved
    /// program before launch. A missing reading or missing action never starts a process.
    pub async fn target(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        account: ProviderAccountId,
        operation: CloudOperation,
    ) -> Result<Option<CloudTarget>, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let place = command_place(reader, &session_id)?;
                let Some(reading) = read_place_reading(reader, &provider, place.as_ref())? else {
                    return Ok(None);
                };
                let (Some(command), Some(commands)) = (reading.target, reading.cloud_commands)
                else {
                    return Ok(None);
                };
                let distribution = match place {
                    Some(Place::Wsl(guest)) => Some(guest),
                    None | Some(Place::Windows(_)) => None,
                };
                Ok(commands.supports(operation).then_some(CloudTarget {
                    session_id,
                    account,
                    command,
                    distribution,
                    commands,
                }))
            })
            .await
    }

    /// The task and its account, or none for an unknown id. Fails on a database read error.
    pub async fn task(&self, id: CloudTaskId) -> Result<Option<StoredTask>, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(
                        "SELECT account_id, work, bring_back_claim IS NOT NULL, revision
                         FROM cloud_tasks WHERE task_id = ?",
                    )?
                    .query_row([id.as_str()], |row| {
                        Ok(StoredTask {
                            account: text_column(row, 0, closed_word)?,
                            work: sidekicks_store::database::stored_column::optional_text_column(
                                row,
                                1,
                                |text| serde_json::from_str(&text),
                            )?,
                            has_pending_bring_back: row.get(2)?,
                            revision: text_column(row, 3, CloudTaskRevision::new)?,
                        })
                    })
                    .optional()?)
            })
            .await
    }

    /// The startup pass records its attempt before admitting new work. Its daemon-scoped
    /// row survives session purges and its declared rowid survives vacuum. Fails if absent
    /// or unreadable, leaving any interrupted claims in place.
    pub async fn bring_back_cutoff(&self) -> Result<BringBackCutoff, CloudReadError> {
        self.reads
            .read(ReadLength::Short, |reader| {
                Ok(reader
                    .prepare_cached(
                        "SELECT rowid FROM session_events WHERE session_id = ? AND type = ?
                         ORDER BY sequence DESC LIMIT 1",
                    )?
                    .query_row(
                        [
                            DAEMON_SCOPE_SENTINEL_SESSION_ID.text().as_str(),
                            SessionEventType::DaemonRecoveryAttempted.as_str(),
                        ],
                        |row| row.get(0).map(BringBackCutoff),
                    )?)
            })
            .await
    }

    /// One page of local interrupted applications at startup or for a released session.
    /// Fails on a database read error.
    pub async fn pending_bring_backs(
        &self,
        cutoff: BringBackCutoff,
        after: Option<PendingBringBack>,
        session: Option<SessionId>,
    ) -> Result<Vec<PendingBringBack>, CloudReadError> {
        static CLAIMS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT c.revision, c.session_id FROM cloud_tasks c
                 JOIN session_events e ON e.id = c.revision AND e.session_id = c.session_id
                 WHERE c.bring_back_claim IS NOT NULL AND c.revision > ?1
                   AND e.rowid < ?2 AND e.type = ?3
                   AND (?4 IS NULL OR c.session_id = ?4) AND {}
                 ORDER BY c.revision LIMIT 32",
                writable_sql("c.session_id")
            )
        });
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(&CLAIMS)?
                    .query_map(
                        params![
                            after.map_or_else(String::new, |id| id.revision),
                            cutoff.0,
                            SessionEventType::CloudTaskCheckpointed.as_str(),
                            session.map(|id| id.to_string()),
                        ],
                        |row| {
                            Ok(PendingBringBack {
                                revision: row.get(0)?,
                                session_id: text_column(row, 1, |text| SessionId::new(&text))?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    /// Load a single plan while it still owns its task and checkpoint. A bad event fails
    /// only this read. Skip damaged sessions and sessions purged since paging.
    pub async fn pending_bring_back(
        &self,
        id: PendingBringBack,
        read_bound: Arc<DamagedFromSequenceReader>,
    ) -> Result<Option<CloudTaskCheckpointedPayload>, CloudReadError> {
        static PLAN: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT c.session_id, e.payload, c.work, c.bring_back_claim, c.task_id
                 FROM cloud_tasks c JOIN session_events e ON e.id = c.revision
                 WHERE c.revision = ? AND c.session_id = ? AND c.bring_back_claim IS NOT NULL
                   AND e.session_id = c.session_id AND {} AND {}",
                writable_sql("c.session_id"),
                outside_skipped_ranges_sql("e")
            )
        });
        self.reads
            .read(ReadLength::Short, move |reader| {
                let mut plan = reader.prepare_cached(&PLAN)?;
                let mut rows = plan.query([id.revision, id.session_id.to_string()])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let session = text_column(row, 0, |text| SessionId::new(&text))?;
                if read_bound(&session).is_some() {
                    return Ok(None);
                }
                let claim: CloudTaskCheckpointedPayload = json_column(row, 1)?;
                if claim.task.session_id != session
                    || claim.task != json_column::<CloudTaskReported>(row, 2)?
                    || claim.snapshot_id.as_str() != row.get::<_, String>(3)?
                    || claim.task.task_id.as_str() != row.get::<_, String>(4)?
                    || claim.task.state != CloudTaskState::Ready
                    || claim.task.bring_back.is_some()
                    || claim.attempt.get() > claim.task.attempts.get()
                    || claim.planned_paths.is_empty()
                {
                    return Err(CloudReadError::InconsistentClaim);
                }
                Ok(Some(claim))
            })
            .await
    }

    /// The complete reported set in send order. Fails on a database read error.
    pub async fn frame(
        &self,
        session_id: SessionId,
        providers: Arc<ProviderRegistry>,
    ) -> Result<CloudTaskSubscribeFrame, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let place = command_place(reader, &session_id)?;
                let mut available: HashMap<ProviderId, Option<CloudCommands>> = HashMap::new();
                let tasks = reader
                    .prepare_cached(
                        "SELECT work, revision, bring_back_claim IS NOT NULL FROM cloud_tasks
                    WHERE session_id = ? AND work IS NOT NULL ORDER BY submitted_at, message_id",
                    )?
                    .query_map([session_id.text().as_str()], |row| {
                        let task: CloudWork = json_column(row, 0)?;
                        let provider = match &task {
                            CloudWork::Task(task) => &task.provider,
                            CloudWork::Session(task) => &task.provider,
                            CloudWork::FailedTask(task) => &task.provider,
                        };
                        let commands = match available.entry(provider.clone()) {
                            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let registered = providers.drivers().any(|(id, driver)| {
                                    id == provider && driver.cloud_tasks().is_some()
                                });
                                *entry.insert(if registered {
                                    read_place_reading(reader, provider, place.as_ref())?
                                        .and_then(|row| row.cloud_commands)
                                } else {
                                    None
                                })
                            }
                        };
                        let pending: bool = row.get(2)?;
                        let supports = |action| commands.is_some_and(|set| set.supports(action));
                        let can_read_diff = matches!(&task, CloudWork::Task(report)
                            if report.state == CloudTaskState::Ready)
                            && supports(CloudOperation::Diff);
                        let can_bring_back = !pending
                            && match &task {
                                CloudWork::Task(report) => {
                                    can_read_diff && report.bring_back.is_none()
                                }
                                CloudWork::Session(_) => supports(CloudOperation::Pull),
                                CloudWork::FailedTask(_) => false,
                            };
                        Ok(CloudTaskView {
                            task,
                            revision: text_column(row, 1, CloudTaskRevision::new)?,
                            can_read_diff,
                            can_bring_back,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(CloudTaskSubscribeFrame { session_id, tasks })
            })
            .await
    }

    /// The last choice in this project and the prior choices on the same account.
    /// Fails on a read error.
    pub async fn environments(
        &self,
        session: SessionId,
        account: ProviderAccountId,
    ) -> Result<CloudEnvironmentListResponse, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let project_environment = reader
                    .prepare_cached(&PROJECT_ENVIRONMENT)?
                    .query_row(
                        named_params! {
                            "@account": account.as_str(),
                            "@session": session.text().as_str(),
                        },
                        environment,
                    )?
                    .optional()?;
                let environments = reader
                    .prepare_cached(
                        "SELECT DISTINCT json_extract(coalesce(work,submission), '$.environment'),
                                 json_extract(coalesce(work,submission), '$.environmentId')
                         FROM cloud_tasks WHERE account_id = ? AND environment IS NOT NULL
                         ORDER BY 1,2",
                    )?
                    .query_map([account.as_str()], environment)?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(CloudEnvironmentListResponse {
                    project_environment,
                    environments,
                })
            })
            .await
    }

    /// The poll jobs to resume at startup or after a session becomes writable again.
    /// Fails when the projection cannot be read.
    pub async fn groups(
        &self,
        session: Option<SessionId>,
    ) -> Result<Vec<PollGroup>, CloudReadError> {
        static GROUPS: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT DISTINCT c.account_id, c.environment, s.place,
                    json_extract(coalesce(c.submission, c.work), '$.provider')
                 FROM cloud_tasks c JOIN sessions s ON s.id = c.session_id
                 WHERE (c.state IS NULL OR c.state = 'pending')
                    AND c.environment IS NOT NULL AND (?1 IS NULL OR c.session_id = ?1)
                    AND {}",
                writable_sql("c.session_id")
            )
        });
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(&GROUPS)?
                    .query_map([session.map(|id| id.to_string())], |row| {
                        Ok(PollGroup {
                            account: text_column(row, 0, closed_word)?,
                            environment: text_column(row, 1, CloudEnvironmentLabel::new)?,
                            place: place_column(row, 2)?,
                            provider: text_column(row, 3, closed_word)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    /// Tasks requiring a list on this tick. Fails when the projection cannot be read.
    pub async fn pending(&self, group: PollGroup) -> Result<Vec<PendingTask>, CloudReadError> {
        static PENDING: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT c.task_id, c.session_id, c.work IS NULL,
                    coalesce(c.submission, json_remove(c.work, '$.state', '$.bringBack',
                        '$.taskId', '$.sessionId', '$.kind'))
                 FROM cloud_tasks c JOIN sessions s ON s.id = c.session_id
                 WHERE c.account_id = ? AND c.environment = ? AND s.place IS ?
                    AND json_extract(coalesce(c.submission, c.work), '$.provider') = ?
                    AND (c.state IS NULL OR c.state = 'pending') AND {}",
                writable_sql("c.session_id")
            )
        });
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(&PENDING)?
                    .query_map(
                        params![
                            group.account.as_str(),
                            group.environment.as_str(),
                            place_value(group.place.as_ref()),
                            group.provider.as_str(),
                        ],
                        |row| {
                            Ok(PendingTask {
                                id: text_column(row, 0, closed_word)?,
                                session_id: text_column(row, 1, |text| SessionId::new(&text))?,
                                unlisted: row.get(2)?,
                                submission: json_column(row, 3)?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }
}

fn environment(row: &Row<'_>) -> rusqlite::Result<CloudEnvironment> {
    Ok(CloudEnvironment {
        label: text_column(row, 0, CloudEnvironmentLabel::new)?,
        id: optional_text_column(row, 1, CloudEnvironmentLabel::new)?,
    })
}

// Native checks share one row even when the session carries the Windows display label.
fn command_place(reader: &Connection, session: &SessionId) -> rusqlite::Result<Option<Place>> {
    Ok(read_session_place(reader, session)?.filter(|place| matches!(place, Place::Wsl(_))))
}

/// Only a current local result can authorize Undo, including after a partial restore.
/// Once the file plan is known it must cover all the versions that result retained.
/// Fails if the cloud projection cannot be read.
pub fn can_undo_bring_back(
    reader: &Connection,
    session: SessionId,
    snapshot: &SnapshotId,
    planned_files: Option<usize>,
) -> rusqlite::Result<bool> {
    static CAN_UNDO: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT EXISTS (SELECT 1 FROM ({ACTIVE_BRING_BACKS})
                 WHERE session_id = ?1 AND snapshot_id = ?2
                   AND (?3 IS NULL OR retained_file_count = ?3))"
        )
    });
    reader.prepare_cached(&CAN_UNDO)?.query_row(
        params![
            session.text().as_str(),
            snapshot.as_str(),
            planned_files.map(count_bound)
        ],
        |row| row.get(0),
    )
}

fn json_column<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    text_column(row, index, |text| serde_json::from_str(&text))
}
