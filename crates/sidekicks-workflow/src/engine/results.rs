//! A run's results posted into the session that asks for them: `workflow.results.posted`,
//! naming that session, the run and the run's summary line, whichever session the run lives in.
//! The ending of a run a chat or an agent asked for posts it in the ending's own write; the results
//! post handler posts it for `/workflow results` and the agent's tool, refused for a run there is
//! none of and for one that has not finished.

use super::WorkflowEngine;
use super::ports::StepPayloadArtifacts;
use super::tick::run_status::{KEPT_SUMMARY_SQL, kept_indices};
use futures::FutureExt as _;
use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{WorkflowName, WorkflowVersionId};
use sidekicks_contracts::workflow::definition::item::{WorkflowBinaryRef, WorkflowStepError};
use sidekicks_contracts::workflow::run::control::{
    WorkflowResultsPost, WorkflowResultsPostResponse,
};
use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::closed_word;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_contracts::workflow::run::events::{
    WorkflowResultsPostedPayload, WorkflowRunResumedPayload,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::schema::session_directory::session_exists_statement;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;

use crate::not_found::WorkflowNotFound;
use crate::runs::record::finished_run_condition;

// The position in a post's write of the statement that refuses the write when no row has the run.
const RESULTS_RUN_CHECK_STATEMENT_INDEX: usize = 0;

// The position in a post's write of the statement that refuses the write unless the run has
// finished.
const RESULTS_FINISHED_CHECK_STATEMENT_INDEX: usize = 1;

// Check the receiving session before creating its file references.
const RECIPIENT_CHECK_STATEMENT_INDEX: usize = 2;

// Only a provider's stable request id identifies a replay. Refuse a different target or a
// damaged receipt before recognizing a matching post. Both checks precede any file copies.
const CONFLICT_INDEX: usize = 3;
const REPLAY_INDEX: usize = 4;

static PRIOR_POST: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM session_events AS post
      WHERE post.session_id = @session AND post.type = '{}'
        AND post.correlation_id = @key AND post.causation_id IS NULL",
        SessionEventType::WorkflowResultsPosted.as_str()
    )
});

static CONFLICTING_POST: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND CASE WHEN {} THEN
          json_extract(post.payload, '$.workflowRunId') IS NOT @workflow_run_id
          OR json_extract(post.payload, '$.sessionId') IS NOT @session
          OR json_extract(post.payload, '$.automatic') IS NOT 0
        ELSE 1 END",
        PRIOR_POST.as_str(),
        outside_skipped_ranges_sql("post"),
    )
});

// Matches the run while a row has it, so a post's write refuses a run there is none of, deleted
// ones included.
const RUN_ROW_SQL: &str = "SELECT id FROM workflow_runs WHERE id = @workflow_run_id";

// Matches the run only while it has finished, so a post's write refuses a run still going or
// parked: a finished run never goes back to going.
static FINISHED_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run.id FROM workflow_runs AS run WHERE run.id = @workflow_run_id AND {}",
        finished_run_condition("run")
    )
});
/// Why a run's results were not posted; nothing was appended.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowResultsPostError {
    /// No run has the id (`workflow.run.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// The session requesting the post has gone away.
    #[error("The session {0} no longer exists.")]
    RecipientMissing(SessionId),
    /// The provider reused the request id but the retained post does not match.
    #[error("This request already posted results and cannot be reused.")]
    ReusedRequest,
    /// The run is still going or parked (`workflow.invalidTransition`).
    #[error("Workflow run {workflow_run_id} has not finished, so it has no results to post.")]
    Unfinished {
        /// The run asked for.
        workflow_run_id: WorkflowRunId,
    },
    /// The run or its saved outputs could not be read.
    #[error("the workflow results could not be read")]
    Read(#[from] rusqlite::Error),
    /// No reader could be borrowed.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The results event broke one of its type's checks.
    #[error("the run's results event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The event log did not keep the post's write.
    #[error("the run's results were not posted")]
    Append(#[from] SessionEventAppendError),
}

/// Posts finished runs' results into the sessions that ask, appending through the event log.
pub(crate) struct WorkflowResultsPoster {
    pool: Arc<DatabaseReadPool>,
    artifacts: Arc<dyn StepPayloadArtifacts>,
    appender: SessionEventAppender,
}

/// Whether the ending of a run started in `mode` posts its results into the session that asked:
/// a chat's and an agent's runs do, a retry does as the run it retries would by `retried_mode`,
/// and every other run does not.
pub(crate) fn run_posts_results(
    mode: WorkflowRunMode,
    retried_mode: Option<WorkflowRunMode>,
) -> bool {
    match mode {
        WorkflowRunMode::Chat | WorkflowRunMode::Agent => true,
        WorkflowRunMode::Retry => {
            retried_mode.is_some_and(|retried| run_posts_results(retried, None))
        }
        WorkflowRunMode::Manual
        | WorkflowRunMode::Trigger
        | WorkflowRunMode::Webhook
        | WorkflowRunMode::SubWorkflow => false,
    }
}

/// The facts behind both a run's last event and a later request for its results.
pub(crate) struct RunResults {
    /// The version that owns these results, even after a later save.
    pub(crate) version_id: WorkflowVersionId,
    run_id: WorkflowRunId,
    name: WorkflowName,
    started_at: WireInstant,
    finished_at: Option<WireInstant>,
    status: WorkflowRunStatus,
    summary: Option<NonEmptyText>,
    files: Vec<WorkflowBinaryRef>,
}

impl RunResults {
    /// Reads the pinned name, summary, status and file metadata from a single snapshot.
    pub(crate) async fn read(
        pool: &DatabaseReadPool,
        artifacts: Arc<dyn StepPayloadArtifacts>,
        run_id: WorkflowRunId,
        resumed: Option<&WorkflowRunResumedPayload>,
    ) -> Result<Self, WorkflowResultsPostError> {
        let repair = resumed.and_then(|event| {
            Some((
                event.repinned_to_workflow_version_id?,
                kept_indices(&event.kept_steps),
            ))
        });
        pool.read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let mut result = Self::from_snapshot(&snapshot, &*artifacts, run_id)?.ok_or(
                WorkflowNotFound::Run {
                    workflow_run_id: run_id,
                },
            )?;
            if let Some((version, kept)) = repair {
                // A repair can end the walk immediately, before its new pin is committed.
                let sql = format!(
                    "SELECT json_extract(version.definition_body, '$.name'), {}
                     FROM workflow_runs AS run JOIN workflow_versions AS version
                       ON version.id = @version WHERE run.id = @id",
                    *KEPT_SUMMARY_SQL
                );
                (result.name, result.summary) = snapshot.query_row(
                    &sql,
                    named_params! { "@id": run_id.text().as_str(), "@version": version.text().as_str(), "@kept": kept },
                    |row| Ok((text_column(row, 0, closed_word)?, optional_text_column(row, 1, closed_word)?)),
                )?;
                result.version_id = version;
            }
            snapshot.commit()?;
            Ok::<_, WorkflowResultsPostError>(result)
        })
        .await
    }

    /// Reads the same facts within a cancel's snapshot.
    pub(crate) fn from_snapshot(
        snapshot: &rusqlite::Connection,
        artifacts: &dyn StepPayloadArtifacts,
        run_id: WorkflowRunId,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(mut result) = snapshot
            .query_row(
                "SELECT version.id, json_extract(version.definition_body, '$.name'),
                    run.started_at, run.finished_at, run.status,
                    COALESCE(run.summary, CASE WHEN run.finished_at IS NOT NULL
                        THEN json_extract(run.error_json, '$.message') END)
                 FROM workflow_runs AS run JOIN workflow_versions AS version
                   ON version.id = run.workflow_version_id WHERE run.id = ?1",
                [run_id.text().as_str()],
                |row| {
                    Ok(Self {
                        version_id: text_column(row, 0, |id| WorkflowVersionId::new(&id))?,
                        run_id,
                        name: text_column(row, 1, closed_word)?,
                        started_at: text_column(row, 2, WireInstant::try_from)?,
                        finished_at: optional_text_column(row, 3, WireInstant::try_from)?,
                        status: text_column(row, 4, closed_word)?,
                        summary: optional_text_column(row, 5, closed_word)?,
                        files: Vec::new(),
                    })
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        result.files = artifacts.saved_outputs(snapshot, run_id)?;
        Ok(Some(result))
    }

    /// The end event and this post share a write, so the row still holds the preceding status.
    pub(crate) fn at_end(
        mut self,
        session: SessionId,
        status: WorkflowRunStatus,
        at: &WireInstant,
        error: Option<&WorkflowStepError>,
        latest_summary: Option<NonEmptyText>,
    ) -> SessionEvent {
        self.status = status;
        self.summary = latest_summary.or(self.summary);
        if self.summary.is_none() {
            self.summary = error.map(|cause| match cause {
                WorkflowStepError::Uncoded(error) => error.message.clone(),
                WorkflowStepError::Coded(error) => error.message.clone(),
                WorkflowStepError::AgentResolution(error) => error.message.clone(),
            });
        }
        self.event(session, at, true)
    }

    fn event(self, session_id: SessionId, at: &WireInstant, automatic: bool) -> SessionEvent {
        let start = self
            .started_at
            .unix_millisecond()
            .expect("a stored start is an instant");
        let end = at.unix_millisecond().expect("a run ends at an instant");
        let elapsed = u64::try_from(end - start).unwrap_or(0);
        SessionEvent::WorkflowResultsPosted(WorkflowResultsPostedPayload {
            session_id,
            workflow_run_id: self.run_id,
            name: self.name,
            status: self.status,
            duration_ms: SafeInt::new(elapsed).expect("a run fits a safe duration"),
            summary: self.summary,
            files: self.files,
            automatic,
            historical: None,
        })
    }
}

impl WorkflowResultsPoster {
    /// The poster over the engine's shared stores.
    pub(crate) fn new(
        event_log: Arc<EventLogService>,
        pool: Arc<DatabaseReadPool>,
        artifacts: Arc<dyn StepPayloadArtifacts>,
    ) -> Self {
        Self {
            pool,
            artifacts,
            appender: SessionEventAppender::new(event_log, SESSION_EVENT_VERSION.clone()),
        }
    }

    /// Reads a finished run for an explicit post. A parked failure has no finish time.
    pub(crate) async fn finished(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> Result<RunResults, HandlerError> {
        let source = RunResults::read(
            &self.pool,
            Arc::clone(&self.artifacts),
            workflow_run_id,
            None,
        )
        .await?;
        if source.finished_at.is_none() {
            return Err(WorkflowResultsPostError::Unfinished { workflow_run_id }.into());
        }
        Ok(source)
    }

    /// Writes an explicit post and the receiving session's file references together.
    /// The guards refuse a run deleted after the read or still waiting for its end.
    pub(crate) async fn post(
        &self,
        mut source: RunResults,
        session_id: SessionId,
        native_key: Option<&ClientUuid>,
        cancel_before_queue: Option<AppendCancellation>,
    ) -> Result<(), WorkflowResultsPostError> {
        let workflow_run_id = source.run_id;
        let at = source
            .finished_at
            .take()
            .ok_or(WorkflowResultsPostError::Unfinished { workflow_run_id })?;
        let files = self.artifacts.post_files(&mut source.files, session_id);
        let draft =
            SessionEventDraft::of_session(session_id, &source.event(session_id, &at, false))?;
        let run_check = |sql: &'static str| WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![text_binding(
                "@workflow_run_id",
                workflow_run_id.text().as_str(),
            )]),
            expected_row_count: Some(1),
        };
        let mut transactional_prelude = vec![
            run_check(RUN_ROW_SQL),
            run_check(FINISHED_RUN_SQL.as_str()),
            session_exists_statement(&session_id),
        ];
        let correlation_id = native_key.map(|key| {
            let bindings = vec![
                text_binding("@session", session_id.text().as_str()),
                text_binding("@key", key.as_str()),
            ];
            let mut target = bindings.clone();
            target.push(text_binding(
                "@workflow_run_id",
                workflow_run_id.text().as_str(),
            ));
            transactional_prelude.extend([
                WriteStatement {
                    sql: Cow::Borrowed(CONFLICTING_POST.as_str()),
                    bindings: StatementBindings::Named(target),
                    expected_row_count: Some(0),
                },
                WriteStatement {
                    sql: Cow::Borrowed(PRIOR_POST.as_str()),
                    bindings: StatementBindings::Named(bindings),
                    expected_row_count: Some(0),
                },
            ]);
            FreeFormText::new(key.as_str().to_owned())
                .expect("a native request UUID fits an event correlation")
        });
        transactional_prelude.extend(files);
        let linkage = SessionEventLinkage {
            cancel_before_queue,
            correlation_id,
            transactional_prelude,
            ..SessionEventLinkage::default()
        };
        match self.appender.append(draft, linkage).await {
            Ok(_) => Ok(()),
            Err(append) => match append.refused_statement_index() {
                Some(RESULTS_RUN_CHECK_STATEMENT_INDEX) => {
                    Err(WorkflowNotFound::Run { workflow_run_id }.into())
                }
                Some(RESULTS_FINISHED_CHECK_STATEMENT_INDEX) => {
                    Err(WorkflowResultsPostError::Unfinished { workflow_run_id })
                }
                Some(RECIPIENT_CHECK_STATEMENT_INDEX) => {
                    Err(WorkflowResultsPostError::RecipientMissing(session_id))
                }
                Some(CONFLICT_INDEX) if native_key.is_some() => {
                    Err(WorkflowResultsPostError::ReusedRequest)
                }
                Some(REPLAY_INDEX) if native_key.is_some() => Ok(()),
                _ => Err(append.into()),
            },
        }
    }
}

impl From<WorkflowResultsPostError> for HandlerError {
    /// A run not found or unfinished answers its refusal; any other failure is a fault in the
    /// daemon.
    fn from(error: WorkflowResultsPostError) -> Self {
        match error {
            WorkflowResultsPostError::Append(SessionEventAppendError::Append(
                EventAppendError::Canceled,
            )) => Self::Refused(crate::agent_tools::expired()),
            WorkflowResultsPostError::RecipientMissing(session) => {
                Self::Refused(session_not_found(&session))
            }
            WorkflowResultsPostError::NotFound(not_found) => Self::Refused(not_found.into()),
            refused @ (WorkflowResultsPostError::Unfinished { .. }
            | WorkflowResultsPostError::ReusedRequest) => Self::Refused(DomainError::new(
                refused.to_string(),
                RefusalCode::WorkflowInvalidTransition,
            )),
            fault @ (WorkflowResultsPostError::Draft(_)
            | WorkflowResultsPostError::Append(_)
            | WorkflowResultsPostError::Read(_)
            | WorkflowResultsPostError::Pool(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// Registers the results post, refusing a duplicate registration.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    engine: &Arc<WorkflowEngine>,
) -> Result<(), RegistrationError> {
    let engine = Arc::clone(engine);
    builder.register::<WorkflowResultsPost, _>(move |request, context| {
        let engine = Arc::clone(&engine);
        async move {
            let workflow_run_id = request.workflow_run_id;
            let results = engine.poster.finished(workflow_run_id).await?;
            engine
                .poster
                .post(
                    results,
                    request.session_id,
                    None,
                    Some(context.cancellation.into()),
                )
                .await
                .map_err(|error| {
                    if matches!(
                        error,
                        WorkflowResultsPostError::Append(SessionEventAppendError::Append(
                            EventAppendError::Canceled,
                        ))
                    ) {
                        HandlerError::Canceled
                    } else {
                        HandlerError::from(error)
                    }
                })?;
            Ok(WorkflowResultsPostResponse {
                workflow_run_id,
                posted: True::default(),
            })
        }
        .boxed()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::engine::ports::kept_payloads::KeptPayloads;
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::workflow::run::id::WorkflowRunId;
    use sidekicks_contracts::workflow::run::status::WorkflowRunStatus;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use sidekicks_store::events::log_service::{
        EVENT_LOG_STATEMENT_CAPACITY, EventLogService, EventLogServiceDependencies,
    };
    use sidekicks_store::events::session::followers::SessionEventFollowers;

    use super::WorkflowResultsPoster;
    use crate::test_rows::{insert_run, insert_workflow_version};
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_ipc::registry::HandlerError;

    const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e50";
    const VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e51";
    const RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d0001";
    const ASKING_SESSION_ID: &str = "00000000-0000-7000-8000-000000000002";
    const STARTED: &str = "2026-10-01T00:00:00.000Z";
    const ENDED: &str = "2026-10-02T00:00:00.000Z";

    /// The poster over a test database holding the event and workflow tables and one workflow
    /// version, with a connection the test writes and reads rows through.
    async fn open_poster(database: &TestDatabase) -> (WorkflowResultsPoster, Connection) {
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens the test database"),
        );
        let pool = Arc::new(DatabaseReadPool::new(
            database.path(),
            EVENT_LOG_STATEMENT_CAPACITY,
        ));
        let event_log = Arc::new(EventLogService::new(EventLogServiceDependencies {
            writer,
            pool: Arc::clone(&pool),
            followers: Arc::new(SessionEventFollowers::default()),
            projection_statements: None,
            refuse_session_write: None,
            read_damaged_from_sequence: None,
        }));
        let rows = database.reader();
        insert_workflow_version(&rows, DEFINITION_ID, VERSION_ID, "Nightly");
        insert_session_row(&rows, ASKING_SESSION_ID, None, None);
        (
            WorkflowResultsPoster::new(event_log, pool, Arc::new(KeptPayloads::default())),
            rows,
        )
    }

    fn run_id() -> WorkflowRunId {
        WorkflowRunId::new(RUN_ID).expect("the test's run id")
    }

    fn asking_session_id() -> SessionId {
        SessionId::new(ASKING_SESSION_ID).expect("the test's session id")
    }

    // Every results event in the log, with the session whose log holds it, in sequence order.
    fn posted_events(rows: &Connection) -> Vec<(String, Value)> {
        let mut statement = rows
            .prepare(
                "SELECT session_id, payload FROM session_events
                 WHERE type = 'workflow.results.posted' ORDER BY session_id, sequence",
            )
            .expect("the test reads the log");
        statement
            .query_map([], |row| {
                let payload: String = row.get(1)?;
                Ok((
                    row.get(0)?,
                    serde_json::from_str(&payload).expect("a payload is JSON"),
                ))
            })
            .expect("the test reads the log")
            .collect::<rusqlite::Result<_>>()
            .expect("the log reads")
    }

    #[tokio::test]
    async fn a_failed_run_posts_into_the_asking_sessions_log_only_after_it_ends() {
        let database = TestDatabase::new(crate::schema::schema_parts());
        let (poster, rows) = open_poster(&database).await;
        insert_run(
            &rows,
            RUN_ID,
            VERSION_ID,
            WorkflowRunStatus::Failed,
            STARTED,
            None,
        );

        let refused = poster.finished(run_id()).await;
        assert!(matches!(
            refused,
            Err(HandlerError::Refused(reason)) if reason.code == RefusalCode::WorkflowInvalidTransition
        ));
        assert_eq!(posted_events(&rows), [] as [(String, Value); 0]);

        let summary = "One step failed.";
        rows.execute(
            "UPDATE workflow_runs SET finished_at = ?1, summary = ?3 WHERE id = ?2",
            [ENDED, RUN_ID, summary],
        )
        .expect("the run ends");
        let results = poster
            .finished(run_id())
            .await
            .expect("the run has results");
        poster
            .post(results, asking_session_id(), None, None)
            .await
            .expect("a finished run's results post");

        assert_eq!(
            posted_events(&rows),
            vec![(
                ASKING_SESSION_ID.to_owned(),
                json!({
                    "sessionId": ASKING_SESSION_ID,
                    "workflowRunId": RUN_ID,
                    "summary": summary,
                    "name": "Nightly",
                    "durationMs": 86_400_000,
                    "automatic": false,
                    "status": "failed",
                    "files": [],
                }),
            )]
        );
    }
}
