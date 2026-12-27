//! Only the first three destinations are sent. Count everything in the same snapshot,
//! including background calls that would be lost even after their run has ended.

use std::error::Error;
use std::sync::LazyLock;

use rusqlite::Row;
use sidekicks_contracts::daemon::idle_restart::{DaemonWorkTitle, WORK_TITLE_LIMIT};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{GOING_RUN_STATUSES, WorkflowRunStatus};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::attention::read::SessionName;
use sidekicks_session::run::held_tool_calls::open_background_calls_sql;
use sidekicks_session::run::transitions::RUN_TERMINAL_STATES_SQL;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::recovery::ProjectionCursorState;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{closed_word, text_column};

/// The events that can add work since the last snapshot. Session and workflow projections
/// commit with these events, including starts from the scheduler and from a provider.
pub(super) fn starts_work(event: SessionEventType) -> bool {
    matches!(
        event,
        SessionEventType::AgentRunStarting
            | SessionEventType::AgentRunRunning
            | SessionEventType::AgentRunWaitingForApproval
            | SessionEventType::AgentRunWaitingForInput
            | SessionEventType::AgentRunPausing
            | SessionEventType::AgentToolCallBackgrounded
            | SessionEventType::WorkflowRunStarted
            | SessionEventType::WorkflowRunResumed
    )
}

/// The partial-index terms cover all live rows. Parked workflow decisions and queued,
/// paused or interrupted agent runs need no process and survive a restart.
static WORK_SQL: LazyLock<String> = LazyLock::new(|| {
    let parked = sql_list_of([RunState::Queued, RunState::Paused].map(<&'static str>::from));
    let going = sql_list_of(GOING_RUN_STATUSES.map(<&'static str>::from));
    let waiting = <&'static str>::from(WorkflowRunStatus::Waiting);
    let current = <&'static str>::from(ProjectionCursorState::Current);
    format!(
        "WITH working(session_id) AS (
           SELECT session_id FROM runs
           WHERE state NOT IN ({terminal}) AND state NOT IN ({parked})
           UNION SELECT session_id FROM ({calls}) WHERE survives_restart IS NOT 1
         ), destinations(id, name, shape) AS (
           SELECT s.id, s.name, s.shape FROM working JOIN sessions s ON s.id = working.session_id
           WHERE NOT EXISTS (SELECT 1 FROM projection_cursors
                             WHERE session_id = s.id AND state <> '{current}')
           UNION ALL
           SELECT run.id, json_extract(version.definition_body, '$.name'), NULL
           FROM workflow_runs run JOIN workflow_versions version ON version.id = run.workflow_version_id
           WHERE run.status IN ({going}) AND run.status <> '{waiting}'
         )
         SELECT id, name, shape, count(*) OVER () FROM destinations
         ORDER BY shape IS NULL, id LIMIT {WORK_TITLE_LIMIT}",
        terminal = *RUN_TERMINAL_STATES_SQL, calls = open_background_calls_sql()
    )
});

pub(super) struct Destinations {
    pub(super) titles: BoundedVec<DaemonWorkTitle, 0, WORK_TITLE_LIMIT>,
    pub(super) more_count: SafeInt<0>,
}

type ReadFailure = Box<dyn Error + Send + Sync>;

pub(super) async fn read(pool: &DatabaseReadPool) -> Result<Destinations, HandlerError> {
    pool.read(ReadLength::Short, |connection| {
        let mut statement = connection.prepare(&WORK_SQL)?;
        let mut rows = statement.query([])?;
        let mut titles = Vec::new();
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count = row.get::<_, usize>(3)?;
            titles.push(title(row)?);
        }
        Ok::<_, ReadFailure>(Destinations {
            more_count: SafeInt::from_usize(count.saturating_sub(titles.len())),
            titles: BoundedVec::new(titles).expect("the query limits the destinations"),
        })
    })
    .await
    .map_err(HandlerError::Internal)
}

fn title(row: &Row<'_>) -> Result<DaemonWorkTitle, ReadFailure> {
    if matches!(row.get_ref(2)?, rusqlite::types::ValueRef::Null) {
        Ok(DaemonWorkTitle::Workflow {
            workflow_run_id: text_column(row, 0, |id| WorkflowRunId::new(&id))?,
            title: text_column(row, 1, closed_word)?,
        })
    } else {
        Ok(DaemonWorkTitle::Session {
            session_id: text_column(row, 0, |id| SessionId::new(&id))?,
            title: FreeFormText::new(SessionName::of_row(row, 1)?.display_name().into_string())?,
        })
    }
}
