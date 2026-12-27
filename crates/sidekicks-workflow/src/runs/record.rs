//! A run and its steps as their rows store them, and the mapping from those rows. A run's read and
//! the runs list share the run's mapping; the run read alone carries the steps.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::agent::definition::AgentResolvedConfiguration;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{ComposedText, NonEmptyText};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowContentHash, WorkflowDefinitionId, WorkflowNodeId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowStepError;
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowApprovalPurpose;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{
    GOING_RUN_STATUSES, WorkflowRunStatus, WorkflowStepStatus, WorkflowWaitCause,
};
use sidekicks_contracts::workflow::run::step::events::WorkflowStepPublication;
use sidekicks_contracts::workflow::run::step::record::{
    WorkflowCost, WorkflowPayloadRef, WorkflowStepProcessExit, WorkflowStepQuestion,
    WorkflowStepResolution, WorkflowStepResolutionKind, WorkflowStepReviewPause,
    WorkflowStepSource,
};
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowMissedFire, WorkflowRunMode, WorkflowStartedBy, WorkflowTriggerKind,
};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_workspace::run_setup_gates::execution_root::context::{
    archive_run_workspace_statement, release_run_context_statement,
};

use crate::runs::spent_account::SpentAccountColumns;

/// The queue openings of first-class workflow steps. An attached helper can carry the
/// very same step key, but its parent is an agent. Only a workflow parent identifies
/// the opening whose configuration and descendants belong to this execution.
pub fn queued_steps_sql() -> String {
    format!(
        "SELECT workflow.id AS workflow_run_id, workflow.session_id, agent.run_id,
                step.node_id, step.attempt, step.execution_index, queued.sequence, queued.payload
           FROM workflow_runs AS workflow
           JOIN runs AS agent ON agent.parent_run_id = workflow.id
                             AND agent.session_id = workflow.session_id
           JOIN session_events AS queued ON queued.session_id = agent.session_id
                             AND queued.run_id = agent.run_id
                             AND queued.type = 'agent.run.queued'
                             AND json_extract(queued.payload, '$.workflow.step.workflowRunId') IS NOT NULL
                             AND json_extract(queued.payload, '$.workflow.step.workflowRunId') = workflow.id
           JOIN workflow_steps AS step ON step.workflow_run_id = workflow.id
                             AND step.node_id = json_extract(queued.payload, '$.workflow.step.nodeId')
                             AND step.attempt = json_extract(queued.payload, '$.workflow.step.attempt')
                             AND step.execution_index = json_extract(queued.payload, '$.workflow.step.executionIndex')
          WHERE {}",
        outside_skipped_ranges_sql("queued"),
    )
}

/// The current snapshot epoch of `workflow_runs AS run`, zero until its first resume.
pub(crate) const RUN_EPOCH_SQL: &str = "COALESCE((
    SELECT json_extract(payload, '$.epoch') FROM session_events
    WHERE session_id = run.session_id AND workflow_run_id = run.id
      AND type = 'workflow.run.resumed'
    ORDER BY sequence DESC LIMIT 1), 0)";

/// One scalar read of a retained start in its own session. All arguments are SQL expressions.
pub(crate) fn run_start_sql(column: &str, session: &str, run: &str) -> String {
    format!(
        "(SELECT {column} FROM session_events AS event
            WHERE event.session_id = {session} AND event.workflow_run_id = {run}
              AND event.type = 'workflow.run.started' AND {}
            ORDER BY event.sequence LIMIT 1)",
        outside_skipped_ranges_sql("event"),
    )
}

/// A retry retains its original mode on its own start, even after an earlier run is removed.
/// If that fact was absent, follow retained predecessors in this session only. UNION closes
/// cycles in damaged data. Unknown origins grant no automatic post.
pub(crate) static FIRST_NON_RETRY_MODE_SQL: LazyLock<String> = LazyLock::new(|| {
    let retry = <&'static str>::from(WorkflowRunMode::Retry);
    let recorded = run_start_sql(
        "json_extract(event.payload, '$.retriedMode')",
        "item.session_id",
        "item.id",
    );
    let origin = format!(
        "CASE WHEN item.mode = '{retry}' THEN COALESCE({recorded}, item.mode) ELSE item.mode END"
    );
    format!(
        "(WITH RECURSIVE retried(session_id, mode, retried_run_id) AS (
         SELECT item.session_id, {origin}, item.retried_run_id
           FROM workflow_runs AS item WHERE item.id = @run_id
       UNION
         SELECT item.session_id, {origin}, item.retried_run_id
           FROM workflow_runs AS item JOIN retried
             ON item.id = retried.retried_run_id AND item.session_id = retried.session_id
          WHERE retried.mode = '{retry}')
     SELECT mode FROM retried WHERE mode <> '{retry}' LIMIT 1)"
    )
});

/// One run as its row stores it. `finished_at` once present is when the run ended, and `error`
/// says why a failed, canceled or crashed run ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredWorkflowRun {
    /// The run.
    pub(crate) workflow_run_id: WorkflowRunId,
    /// The session it lives in.
    pub(crate) session_id: SessionId,
    /// The workflow it came from.
    pub(crate) definition_id: WorkflowDefinitionId,
    /// The version it pins.
    pub(crate) workflow_version_id: WorkflowVersionId,
    /// Where it stands.
    pub(crate) status: WorkflowRunStatus,
    /// How it was started.
    pub(crate) mode: WorkflowRunMode,
    /// The kind of trigger node that started it.
    pub(crate) trigger_kind: WorkflowTriggerKind,
    /// The missed occurrence recorded on the run's trigger.
    pub(crate) missed_fire: Option<WorkflowMissedFire>,
    /// The node a node run targets and what it covers; `None` on a whole run.
    pub(crate) node_run: Option<WorkflowNodeRun>,
    /// Who or what started it.
    pub(crate) started_by: WorkflowStartedBy,
    /// Its Keep mark.
    pub(crate) keep: bool,
    /// When it started.
    pub(crate) started_at: WireInstant,
    /// When it ended; absent while it has not.
    pub(crate) finished_at: Option<WireInstant>,
    /// Why it ended failed, canceled or crashed.
    pub(crate) error: Option<WorkflowStepError>,
    /// Its one summary line; absent until a `Write a summary` step writes one.
    pub(crate) summary: Option<NonEmptyText>,
}

/// One step as its row stores it. The wait members are present only while the step is `waiting`,
/// because the table clears them in the statement that moves a step out of `waiting`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredWorkflowStep {
    /// The run.
    pub(crate) workflow_run_id: WorkflowRunId,
    /// The node it ran.
    pub(crate) node_id: WorkflowNodeId,
    /// Which attempt, from 1.
    pub(crate) attempt: SafeInt<1>,
    /// Which execution of the node, increasing through the run.
    pub(crate) execution_index: SafeInt<0>,
    /// Per input slot, the feed that fed it, or `None` for a slot nothing fed.
    pub(crate) source: Vec<Option<WorkflowStepSource>>,
    /// The run's pin when this execution was readied.
    pub(crate) workflow_version_id: WorkflowVersionId,
    /// Whether a later repair has kept this execution in the walk.
    pub(crate) is_active: bool,
    /// The version whose step originally produced this reused output.
    pub(crate) reused_version_id: Option<WorkflowVersionId>,
    /// The hash of the pinned output, including one given by a reused step.
    pub(crate) pin_hash: Option<WorkflowContentHash>,
    /// The agent step's actual permission level where it differs from the workflow's.
    pub(crate) permission_level: Option<PermissionLevel>,
    /// Where it stands.
    pub(crate) status: WorkflowStepStatus,
    /// When it started.
    pub(crate) started_at: WireInstant,
    /// When it settled; absent while it has not.
    pub(crate) finished_at: Option<WireInstant>,
    /// The input it ran on.
    pub(crate) input_ref: WorkflowPayloadRef,
    /// The output it produced.
    pub(crate) output_ref: WorkflowPayloadRef,
    /// Its log.
    pub(crate) log_ref: WorkflowPayloadRef,
    /// What it cost and the account that paid; absent where no provider was billed.
    pub(crate) cost: Option<WorkflowCost>,
    /// Its error; present only on a failed step.
    pub(crate) error: Option<WorkflowStepError>,
    /// Non-fatal hints it attached.
    pub(crate) advisories: Option<Vec<ComposedText>>,
    /// What a waiting step waits on.
    pub(crate) wait_cause: Option<WorkflowWaitCause>,
    /// The spent account an `account` wait waits on.
    pub(crate) wait_account_id: Option<ProviderAccountId>,
    /// That account's stored columns; absent where the account has been removed since the wait
    /// began.
    pub(crate) wait_account: Option<SpentAccountColumns>,
    /// The instant an `account` wait resumes itself, where one is armed.
    pub(crate) resume_at: Option<WireInstant>,
    /// The instant a wait on a person gives up, where its `Timeout` set one.
    pub(crate) wait_deadline_at: Option<WireInstant>,
    /// The prompt evaluated for this wait and, for an approval, the action it covers.
    pub(crate) person_prompt: Option<(ComposedText, Option<WorkflowApprovalPurpose>)>,
    /// The number of items on each output, from the engine's settlement.
    pub(crate) output_item_counts: Vec<SafeInt<0>>,
    /// The configuration the queue admitted for this agent attempt.
    pub(crate) resolved_configuration: Option<AgentResolvedConfiguration>,
    /// The child started by this attempt.
    pub(crate) child_workflow_run_id: Option<WorkflowRunId>,
    /// How long memory admission held this step.
    pub(crate) total_memory_wait_ms: SafeInt<0>,
    /// The approval pause's snapshot or capture error.
    pub(crate) review_pause: Option<WorkflowStepReviewPause>,
    /// The failed command's exit, when a process ended on its own.
    pub(crate) process_exit: Option<WorkflowStepProcessExit>,
    /// The open reply card, once posted.
    pub(crate) question: Option<WorkflowStepQuestion>,
    /// The person's answer that settled the step.
    pub(crate) resolution: Option<WorkflowStepResolution>,
}

/// The statuses of a run still going, as a SQL list for `status IN (...)`. Written out rather than
/// bound, so a read can use the runs table's partial index over the same statuses.
pub(crate) static GOING_RUN_STATUSES_SQL: LazyLock<String> =
    LazyLock::new(|| sql_list_of(GOING_RUN_STATUSES.map(<&'static str>::from)));

/// The SQL condition on the runs table read as `alias` that holds for a run parked on a failed or
/// stopped step, waiting on Resume: it has not ended, so it can still be resumed or canceled.
pub(crate) fn parked_run_condition(alias: &str) -> String {
    let failed = <&'static str>::from(WorkflowRunStatus::Failed);
    let stopped = <&'static str>::from(WorkflowRunStatus::Stopped);
    format!("({alias}.status IN ('{failed}', '{stopped}') AND {alias}.finished_at IS NULL)")
}

/// The SQL condition on the runs table read as `alias` that holds for a finished run: one neither
/// going nor parked on a failed or stopped step, so it can no longer be resumed or canceled.
pub fn finished_run_condition(alias: &str) -> String {
    format!(
        "({alias}.status NOT IN ({going}) AND NOT {parked})",
        going = *GOING_RUN_STATUSES_SQL,
        parked = parked_run_condition(alias),
    )
}

/// The unfinished descendants of the run identified by the SQL expression `root`.
/// A caller that did not wait may already have finished. Walk through it, but only
/// return the runs a cancel or resume can still reach.
pub(crate) fn unfinished_descendants_sql(root: &str) -> String {
    format!(
        "WITH RECURSIVE family(id) AS (
        SELECT {root} UNION
        SELECT child.id FROM family
          JOIN workflow_runs AS child ON child.parent_step_json IS NOT NULL
            AND json_extract(child.parent_step_json, '$.workflowRunId') = family.id
    )
    SELECT member.id FROM family JOIN workflow_runs AS member ON member.id = family.id
    WHERE member.id <> {root} AND NOT {finished}",
        finished = finished_run_condition("member")
    )
}

/// The SQL condition that holds while the question of the chain whose first run's id is the SQL
/// expression `root` waits. A held trigger has no run or step until the question is approved.
pub fn chain_question_waiting_condition(root: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM workflow_runs AS first_run
    WHERE first_run.id = {root} AND first_run.chain_run_count IS NOT NULL
      AND first_run.chain_kept_going = 0)
    AND NOT EXISTS (SELECT 1 FROM workflow_gate_resolutions AS answer
    WHERE answer.workflow_run_id = {root} AND answer.node_id IS NULL)
    AND {})",
        chain_starts_held_condition(root)
    )
}

/// A start held by a step or by a trigger. The first such start blocks every later join,
/// including one that arrives after the person raised the configured threshold.
pub(crate) fn chain_starts_held_condition(root: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM workflow_runs AS chain_run
    JOIN workflow_steps AS chain_step ON chain_step.workflow_run_id = chain_run.id
    WHERE chain_run.chain_root_run_id = {root}
      AND chain_step.status = '{waiting}' AND chain_step.wait_cause = '{chain}')
    OR {held})",
        held = crate::triggers::QueuedStarts::Held.for_chain(root),
        waiting = <&'static str>::from(WorkflowStepStatus::Waiting),
        chain = <&'static str>::from(WorkflowWaitCause::Chain),
    )
}

// Ends a run not yet finished: its status, end and error, and its open wait on people closed by
// adding the whole milliseconds from that wait's start to the end, never fewer than 0. The stored
// instants carry whole milliseconds, so the rounded difference is exact.
static END_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workflow_runs AS run
  SET status = @status, finished_at = @finished_at, error_json = @error_json,
      person_wait_ms = person_wait_ms + COALESCE(MAX(0, CAST(ROUND(
        (unixepoch(@finished_at, 'subsec') - unixepoch(person_wait_since, 'subsec')) * 1000
      ) AS INTEGER)), 0),
      person_wait_since = NULL
  WHERE run.id = @workflow_run_id AND NOT {finished}",
        finished = finished_run_condition("run"),
    )
});

/// Each completed summary replaces the preceding one, in event order, including during replay.
pub(crate) fn summary_statement(
    workflow_run_id: WorkflowRunId,
    publication: Option<&WorkflowStepPublication>,
) -> Option<WriteStatement> {
    let WorkflowStepPublication::Summary { text } = publication? else {
        return None;
    };
    Some(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE workflow_runs SET summary = @summary WHERE id = @workflow_run_id",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@summary", text.as_str()),
            text_binding("@workflow_run_id", workflow_run_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    })
}

/// The statements that end run `workflow_run_id`: first its row, `status`, ended at `finished_at`
/// with `error`, its open wait on people closed into its total, expecting one row, so the write is
/// refused, changing nothing, for a run that has already finished or that no row answers to; then
/// its execution context released and the workspace it owns archived at the same instant, each
/// changing no row for a run with none.
pub(crate) fn end_run_statements(
    workflow_run_id: WorkflowRunId,
    status: WorkflowRunStatus,
    finished_at: &WireInstant,
    error: Option<&WorkflowStepError>,
) -> [WriteStatement; 3] {
    let run_id = workflow_run_id.text();
    [
        end_run_row_statement(workflow_run_id, status, finished_at, error),
        release_run_context_statement(run_id.as_str(), finished_at),
        archive_run_workspace_statement(run_id.as_str(), finished_at),
    ]
}

/// The first of [`end_run_statements`], the run's own row, which a rebuild of the runs writes from
/// the run's ending event alone: its execution context and its workspace are no projection.
pub(crate) fn end_run_row_statement(
    workflow_run_id: WorkflowRunId,
    status: WorkflowRunStatus,
    finished_at: &WireInstant,
    error: Option<&WorkflowStepError>,
) -> WriteStatement {
    let error_json = error.map(|error| {
        serde_json::to_string(error).expect("a step error writes as JSON, holding only text")
    });
    WriteStatement {
        sql: Cow::Borrowed(END_RUN_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@status", <&'static str>::from(status)),
            text_binding("@finished_at", finished_at.as_str()),
            nullable_text_binding("@error_json", error_json.as_deref()),
            text_binding("@workflow_run_id", workflow_run_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// How far a run has come: still going, parked on a failed or stopped step, or finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunProgress {
    /// New, running or waiting.
    Going,
    /// Parked on a failed or stopped step, waiting on Resume; it has not ended.
    Parked,
    /// Ended, so it can no longer be resumed or canceled.
    Finished,
}

/// A run's status and end as its row stores them, read to tell how far it has come.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredRunProgress {
    /// Where it stands.
    pub(crate) status: WorkflowRunStatus,
    /// When it ended; absent while it has not.
    pub(crate) finished_at: Option<WireInstant>,
}

impl StoredRunProgress {
    /// How far the run has come, as [`finished_run_condition`] and
    /// [`parked_run_condition`] tell it in SQL.
    pub(crate) fn progress(&self) -> RunProgress {
        if GOING_RUN_STATUSES.contains(&self.status) {
            RunProgress::Going
        } else if matches!(
            self.status,
            WorkflowRunStatus::Failed | WorkflowRunStatus::Stopped
        ) && self.finished_at.is_none()
        {
            RunProgress::Parked
        } else {
            RunProgress::Finished
        }
    }
}

const RUN_PROGRESS_SQL: &str =
    "SELECT status, finished_at FROM workflow_runs WHERE id = @workflow_run_id";

/// The progress of run `workflow_run_id`, `None` where no row answers to it. Fails with
/// `rusqlite::Error::FromSqlConversionFailure` for a stored value that does not read as its type.
pub(crate) fn read_run_progress(
    connection: &Connection,
    workflow_run_id: WorkflowRunId,
) -> rusqlite::Result<Option<StoredRunProgress>> {
    connection
        .prepare_cached(RUN_PROGRESS_SQL)?
        .query_row(
            named_params! { "@workflow_run_id": workflow_run_id.text().as_str() },
            |row| {
                Ok(StoredRunProgress {
                    status: text_column(row, 0, closed_word)?,
                    finished_at: optional_text_column(row, 1, WireInstant::try_from)?,
                })
            },
        )
        .optional()
}

/// Where a request's instant falls among the stored instants, which compare as text in their one
/// stored form: before every one, at a stored-form text, or after every one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredInstantBound {
    /// Before the year 0000, which no stored instant precedes.
    BeforeEvery,
    /// The instant in the stored form, so it compares with the stored instants as text.
    At(WireInstant),
    /// Past the last instant a timestamp holds, which every stored instant precedes.
    AfterEvery,
}

/// `instant` placed among the stored instants: a request's instant may carry an offset or another
/// fraction length, which would compare wrongly as written. It is rounded up to the millisecond the
/// stored instants keep, so a stored instant is before it, or at or after it, exactly when it is
/// so against the rounded text.
pub fn stored_instant_bound(instant: &WireInstant) -> StoredInstantBound {
    let Some(timestamp) = millisecond_ceiling(instant) else {
        // The instant's pattern holds only days of the calendar, so the text failed to read or
        // round for an offset that carries it past the last timestamp.
        return StoredInstantBound::AfterEvery;
    };
    WireInstant::from_timestamp(timestamp)
        .map_or(StoredInstantBound::BeforeEvery, StoredInstantBound::At)
}

// `instant` rounded up to the millisecond, `None` past the last timestamp: its millisecond, and
// the next one when any fraction digit past the third is not zero, a digit past the ninth that the
// timestamp drops included.
fn millisecond_ceiling(instant: &WireInstant) -> Option<jiff::Timestamp> {
    let millisecond = instant
        .timestamp()?
        .round(
            jiff::TimestampRound::new()
                .smallest(jiff::Unit::Millisecond)
                .mode(jiff::RoundMode::Floor),
        )
        .ok()?;
    let text = instant.as_str();
    let fraction = text.find('.').map_or("", |dot| &text[dot + 1..]);
    let is_past_millisecond = fraction
        .bytes()
        .take_while(u8::is_ascii_digit)
        .skip(3)
        .any(|digit| digit != b'0');
    if is_past_millisecond {
        millisecond
            .checked_add(jiff::SignedDuration::from_millis(1))
            .ok()
    } else {
        Some(millisecond)
    }
}

/// The select-list that reads a run's columns from `workflow_runs AS run` joined to its pinned
/// `workflow_versions AS version`, as [`stored_run_from_row`] reads them.
pub(crate) const RUN_COLUMNS: &str = "run.id AS run_id, run.session_id AS run_session_id,
  version.definition_id AS run_definition_id, run.workflow_version_id AS run_workflow_version_id,
  run.status AS run_status, run.mode AS run_mode,
  json_extract(run.trigger_json, '$.kind') AS run_trigger_kind, run.node_run_json AS run_node_run,
  json_extract(run.trigger_json, '$.missedFire') AS run_missed_fire,
  run.started_by AS run_started_by,
  run.started_at AS run_started_at, run.finished_at AS run_finished_at,
  run.error_json AS run_error_json, run.summary AS run_summary, run.kept AS run_kept";

/// A chat command's progress row is its start event. Its position is assigned only at append.
/// Select it beside one run or a page of results, never over the whole set being counted.
pub(crate) static CHAT_ORIGIN: LazyLock<String> = LazyLock::new(|| {
    let chat = <&'static str>::from(WorkflowRunMode::Chat);
    format!(
        "CASE WHEN run.mode = '{chat}' THEN {} END AS chat_origin",
        run_start_sql("event.sequence", "run.session_id", "run.id")
    )
});

/// The run [`RUN_COLUMNS`] and [`CHAT_ORIGIN`] read on `row`. Fails with
/// `rusqlite::Error::FromSqlConversionFailure` for a stored value that does not read as its type.
pub(crate) fn stored_run_from_row(row: &Row<'_>) -> rusqlite::Result<StoredWorkflowRun> {
    let session_id = text_column(row, column(row, "run_session_id")?, |text| {
        SessionId::new(&text)
    })?;
    let mut started_by = json_column(row, "run_started_by")?;
    if let WorkflowStartedBy::Chat {
        session_id: source,
        message_anchor_cursor,
    } = &mut started_by
        && *source == session_id
        && message_anchor_cursor.is_none()
    {
        let index = column(row, "chat_origin")?;
        if let Some(sequence) = row.get::<_, Option<i64>>(index)? {
            *message_anchor_cursor = Some(encode_event_cursor(sequence).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })?);
        }
    }
    Ok(StoredWorkflowRun {
        workflow_run_id: text_column(row, column(row, "run_id")?, |text| {
            WorkflowRunId::new(&text)
        })?,
        session_id,
        definition_id: text_column(row, column(row, "run_definition_id")?, |text| {
            WorkflowDefinitionId::new(&text)
        })?,
        workflow_version_id: text_column(row, column(row, "run_workflow_version_id")?, |text| {
            WorkflowVersionId::new(&text)
        })?,
        status: text_column(row, column(row, "run_status")?, closed_word)?,
        mode: text_column(row, column(row, "run_mode")?, closed_word)?,
        trigger_kind: text_column(row, column(row, "run_trigger_kind")?, closed_word)?,
        missed_fire: optional_json_column(row, "run_missed_fire")?,
        node_run: optional_json_column(row, "run_node_run")?,
        started_by,
        keep: row.get(column(row, "run_kept")?)?,
        started_at: text_column(row, column(row, "run_started_at")?, WireInstant::try_from)?,
        finished_at: optional_text_column(
            row,
            column(row, "run_finished_at")?,
            WireInstant::try_from,
        )?,
        error: optional_json_column(row, "run_error_json")?,
        summary: optional_text_column(row, column(row, "run_summary")?, closed_word)?,
    })
}

/// The select-list that reads a step's own columns from `workflow_steps AS step`, as
/// [`stored_step_from_row`] reads them beside the spent account's columns.
pub(crate) const STEP_COLUMNS: &str = "step.node_id AS step_node_id,
  step.attempt AS step_attempt, step.execution_index AS step_execution_index,
  step.source_json AS step_source_json, step.status AS step_status,
  step.workflow_version_id AS step_version_id, step.is_active AS step_is_active,
  json_extract(step.reused_from_json, '$.workflowVersionId') AS step_reused_version_id,
  step.pin_hash AS step_pin_hash,
  step.permission_level AS step_permission_level,
  step.wait_cause AS step_wait_cause, step.resume_at AS step_resume_at,
  step.wait_account_id AS step_wait_account_id, step.wait_deadline_at AS step_wait_deadline_at,
  step.started_at AS step_started_at, step.finished_at AS step_finished_at,
  step.input_ref AS step_input_ref, step.output_ref AS step_output_ref,
  step.log_ref AS step_log_ref, step.error_json AS step_error_json,
  step.advisories_json AS step_advisories_json, step.output_item_counts_json,
  step.total_memory_wait_ms, step.process_exit_json, step.declined_at, step.decline_reason";

/// The step of run `workflow_run_id` that [`STEP_COLUMNS`] and the spent account's columns read on
/// `row`. Fails with `rusqlite::Error::FromSqlConversionFailure` for a stored value that does not
/// read as its type.
pub(crate) fn stored_step_from_row(
    workflow_run_id: WorkflowRunId,
    row: &Row<'_>,
    cost: Option<WorkflowCost>,
) -> rusqlite::Result<StoredWorkflowStep> {
    Ok(StoredWorkflowStep {
        workflow_run_id,
        node_id: text_column(row, column(row, "step_node_id")?, closed_word)?,
        attempt: safe_int_column(row, column(row, "step_attempt")?)?,
        execution_index: safe_int_column(row, column(row, "step_execution_index")?)?,
        source: json_column(row, "step_source_json")?,
        workflow_version_id: text_column(row, column(row, "step_version_id")?, |text| {
            WorkflowVersionId::new(&text)
        })?,
        is_active: row.get(column(row, "step_is_active")?)?,
        reused_version_id: optional_text_column(
            row,
            column(row, "step_reused_version_id")?,
            |text| WorkflowVersionId::new(&text),
        )?,
        pin_hash: optional_text_column(row, column(row, "step_pin_hash")?, closed_word)?,
        permission_level: optional_text_column(
            row,
            column(row, "step_permission_level")?,
            closed_word,
        )?,
        status: text_column(row, column(row, "step_status")?, closed_word)?,
        started_at: text_column(row, column(row, "step_started_at")?, WireInstant::try_from)?,
        finished_at: optional_text_column(
            row,
            column(row, "step_finished_at")?,
            WireInstant::try_from,
        )?,
        input_ref: json_column(row, "step_input_ref")?,
        output_ref: json_column(row, "step_output_ref")?,
        log_ref: json_column(row, "step_log_ref")?,
        cost,
        error: optional_json_column(row, "step_error_json")?,
        advisories: optional_json_column(row, "step_advisories_json")?,
        wait_cause: optional_text_column(row, column(row, "step_wait_cause")?, closed_word)?,
        wait_account_id: optional_text_column(
            row,
            column(row, "step_wait_account_id")?,
            closed_word,
        )?,
        wait_account: SpentAccountColumns::read(row)?,
        resume_at: optional_text_column(
            row,
            column(row, "step_resume_at")?,
            WireInstant::try_from,
        )?,
        wait_deadline_at: optional_text_column(
            row,
            column(row, "step_wait_deadline_at")?,
            WireInstant::try_from,
        )?,
        output_item_counts: json_column(row, "output_item_counts_json")?,
        total_memory_wait_ms: safe_int_column(row, column(row, "total_memory_wait_ms")?)?,
        resolved_configuration: optional_json_column(row, "resolved_configuration")?,
        child_workflow_run_id: optional_text_column(row, column(row, "child_run_id")?, |text| {
            WorkflowRunId::new(&text)
        })?,
        process_exit: optional_json_column(row, "process_exit_json")?,
        review_pause: optional_json_column(row, "review_pause_json")?,
        person_prompt: optional_json_column(row, "person_prompt")?,
        question: optional_json_column(row, "reply_question")?,
        resolution: step_resolution(row)?,
    })
}

fn step_resolution(row: &Row<'_>) -> rusqlite::Result<Option<WorkflowStepResolution>> {
    if let Some(at) = optional_text_column(row, column(row, "declined_at")?, WireInstant::try_from)?
    {
        return Ok(Some(WorkflowStepResolution {
            kind: WorkflowStepResolutionKind::Declined,
            at,
            device_id: None,
            decline_reason: optional_text_column(row, column(row, "decline_reason")?, closed_word)?,
        }));
    }
    let Some(kind) = optional_text_column(row, column(row, "answer_kind")?, closed_word)? else {
        return Ok(None);
    };
    Ok(Some(WorkflowStepResolution {
        kind,
        at: text_column(row, column(row, "answer_at")?, WireInstant::try_from)?,
        device_id: optional_text_column(row, column(row, "answer_device")?, closed_word)?,
        decline_reason: None,
    }))
}

/// The index of the column a select-list names `alias`; fails with
/// `rusqlite::Error::InvalidColumnName` for a name the statement does not select.
pub(crate) fn column(row: &Row<'_>, alias: &str) -> rusqlite::Result<usize> {
    row.as_ref().column_index(alias)
}

// The JSON column `alias`, which this store wrote from a typed value, read back as that type.
fn json_column<Value: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    alias: &str,
) -> rusqlite::Result<Value> {
    text_column(row, column(row, alias)?, |text| serde_json::from_str(&text))
}

// The nullable JSON column `alias`, `None` for `NULL`.
fn optional_json_column<Value: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    alias: &str,
) -> rusqlite::Result<Option<Value>> {
    optional_text_column(row, column(row, alias)?, |text| serde_json::from_str(&text))
}
