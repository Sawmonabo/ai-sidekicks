//! Reading runs: one run with its chain's first run and every step, and the runs list with its
//! filters, its version scope and its paging. The run and its request receipts share one SQLite snapshot.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::{WorkflowDefinitionId, WorkflowEdge};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::list::{
    WorkflowRunListCursor, WorkflowRunListRequest, WorkflowRunSummary,
};
use sidekicks_contracts::workflow::run::records::{
    WorkflowChainQuestion, WorkflowChainRoot, WorkflowLiveStep, WorkflowRunReview,
};
use sidekicks_contracts::workflow::run::snapshot::WorkflowRunEpoch;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_contracts::workflow::run::step::record::{WorkflowCost, WorkflowStep};
use sidekicks_store::database::statement::json_list_value;
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};

use crate::not_found::WorkflowNotFound;
use crate::runs::attention::WAIT_ORDER_SQL;
use crate::runs::cost::{execution_cost, run_costs, run_totals};
use crate::runs::invalid_cursor::{UnresolvableCursorReason, WorkflowCursorUnresolvable};
use crate::runs::record::{
    CHAT_ORIGIN, RUN_COLUMNS, RUN_EPOCH_SQL, STEP_COLUMNS, StoredInstantBound, StoredWorkflowRun,
    StoredWorkflowStep, chain_question_waiting_condition, column, queued_steps_sql,
    stored_instant_bound, stored_run_from_row, stored_step_from_row,
};
use crate::runs::spent_account::spent_account_columns;

mod actions;
mod methods;
mod outputs;
mod responses;

pub use self::actions::{WorkflowFix, WorkflowFixSession};
pub use self::methods::register_run_reads;
pub(crate) use methods::{ProviderWords, ReadError};

/// Prepared reads for the run page, runs list, output summaries and individual live rows.
pub const WORKFLOW_RUN_STORE_STATEMENT_CAPACITY: usize = 9;

const LIVE_STEP_COLUMNS: &str = "live.execution_index AS live_index,
    CASE WHEN live.node_id IS NOT NULL THEN
      1 + json_array_length(version.definition_body, '$.nodes') END AS node_count,
    CASE WHEN live.node_id = json_extract(version.definition_body, '$.trigger.id')
      THEN json_extract(version.definition_body, '$.trigger.name')
      WHEN live.node_id IS NOT NULL THEN
        (SELECT json_extract(node.value, '$.name')
           FROM json_each(version.definition_body, '$.nodes') AS node
          WHERE json_extract(node.value, '$.id') = live.node_id)
    END AS live_name";

static LIVE_STEP: LazyLock<String> = LazyLock::new(|| {
    let waiting = <&'static str>::from(WorkflowStepStatus::Waiting);
    let running = <&'static str>::from(WorkflowStepStatus::Running);
    let memory = <&'static str>::from(WorkflowStepStatus::WaitingMemory);
    let pending = <&'static str>::from(WorkflowStepStatus::Pending);
    format!(
        "LEFT JOIN workflow_steps AS live
      ON live.workflow_run_id = run.id
     AND live.execution_index = (
       SELECT execution_index FROM workflow_steps WHERE workflow_run_id = run.id
         AND status IN ('{waiting}', '{running}', '{memory}', '{pending}')
       ORDER BY CASE status
         WHEN '{waiting}' THEN 0 WHEN '{running}' THEN 1 WHEN '{memory}' THEN 2 ELSE 3 END,
         {wait_order} LIMIT 1)",
        wait_order = WAIT_ORDER_SQL.as_str(),
    )
});

// A session's creation and its first user send share a key. A stopped send can be retried
// until its message is in the log, when the run can link straight to the new session.
const FIX_SENT: &str = "EXISTS (
    SELECT 1 FROM session_create_requests AS request
    JOIN session_events AS seed ON seed.session_id = request.session_id
      AND seed.type = 'user.message.sent'
      AND json_extract(seed.payload, '$.clientIdempotencyKey') = request.client_idempotency_key
    WHERE request.session_id = fix.session_id)";

static READ_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    let selected = format!(
        r#"SELECT {RUN_COLUMNS}, {origin}, {LIVE_STEP_COLUMNS}, {RUN_EPOCH_SQL} AS epoch,
        json_extract(version.definition_body, '$.edges') AS edges,
        root.id AS root_run_id, root_version.definition_id AS root_definition_id,
        json_extract(root_version.definition_body, '$.name') AS root_workflow_name,
        root.started_at AS root_started_at, root.chain_run_count AS root_run_count,
        CASE WHEN {FIX_SENT} THEN fix.session_id END AS fix_session_id,
        (run.chain_root_run_id = run.id AND {chain_wait}) AS chain_wait,
        answer.outcome AS chain_decision, answer.resolved_at AS chain_at,
        answer.device_id AS chain_device,
        json_extract(answer.decision_context, '$.runCount') AS chain_count
      FROM workflow_runs AS run
      JOIN workflow_versions AS version ON version.id = run.workflow_version_id
      LEFT JOIN workflow_runs AS root
        ON root.id = run.chain_root_run_id AND root.chain_run_count IS NOT NULL
      LEFT JOIN workflow_versions AS root_version ON root_version.id = root.workflow_version_id
      LEFT JOIN workflow_fix_sessions AS fix ON fix.workflow_run_id = run.id
      LEFT JOIN workflow_gate_resolutions AS answer
        ON answer.workflow_run_id = run.id AND answer.node_id IS NULL
      {live}
      WHERE run.id = @run_id"#,
        origin = CHAT_ORIGIN.as_str(),
        live = LIVE_STEP.as_str(),
        chain_wait = chain_question_waiting_condition("run.id"),
    );
    step_rows(&selected, "LEFT JOIN", "")
});

static READ_STEP_SQL: LazyLock<String> = LazyLock::new(|| {
    step_rows(
        "SELECT run.id AS run_id,run.session_id AS run_session_id
     FROM workflow_runs AS run
     JOIN workflow_versions AS version ON version.id=run.workflow_version_id
     WHERE run.id=@run_id AND (@definition_id IS NULL OR version.definition_id=@definition_id)",
        "JOIN",
        "AND step.execution_index = @execution_index",
    )
});

// The approval receipt precedes the resume and the question settlement follows it.
// Project both from the run's events, keeping repeated attempts apart.
fn step_rows(selected: &str, join: &str, position: &str) -> String {
    format!(
        r#"WITH selected AS MATERIALIZED (
      {selected}
    ), answers AS MATERIALIZED (
      SELECT json_extract(resumed.payload, '$.executionIndex') AS position,
        resumed.occurred_at AS at,
        json_extract(coalesce(gate.payload, question.payload), '$.outcome') AS kind,
        json_extract(coalesce(gate.payload, question.payload), '$.deviceId') AS device
      FROM selected
      JOIN session_events AS resumed ON resumed.session_id = selected.run_session_id
        AND resumed.workflow_run_id = selected.run_id AND resumed.type = 'workflow.phase.resumed'
      LEFT JOIN session_events AS gate ON gate.session_id = resumed.session_id
        AND gate.sequence = resumed.sequence - 1 AND gate.workflow_run_id = resumed.workflow_run_id
        AND gate.type = 'workflow.gate.resolved' AND json_extract(gate.payload, '$.nodeId') IS NOT NULL
      LEFT JOIN session_events AS question ON question.session_id = resumed.session_id
        AND question.sequence = resumed.sequence + 1 AND question.type = 'question.wait.settled'
        AND json_extract(question.payload, '$.outcome') = 'answered'
      WHERE gate.type IS NOT NULL OR question.type IS NOT NULL
    ), agents AS MATERIALIZED (
      SELECT opening.execution_index AS position,
        json_extract(opening.payload, '$.resolvedAgent.resolvedConfiguration') AS configuration,
        ROW_NUMBER() OVER (PARTITION BY opening.execution_index ORDER BY opening.sequence DESC) AS place
      FROM selected
      JOIN ({openings}) AS opening ON opening.workflow_run_id = selected.run_id
    )
  SELECT selected.*, context.run_id IS NOT NULL AS execution_context_captured,
    context.point_capture_error,
    json_extract(context.review_pauses_json, '$."' || step.execution_index || '"') AS review_pause_json,
    child.id AS child_run_id, agents.configuration AS resolved_configuration,
    answers.kind AS answer_kind, answers.at AS answer_at, answers.device AS answer_device,
    CASE WHEN step.wait_cause IN ('approval', 'form') THEN (
      SELECT json_array(json_extract(asked.payload, '$.prompt'),
          json_extract(asked.payload, '$.approvalPurpose'))
      FROM session_events AS asked
      WHERE asked.session_id = selected.run_session_id AND asked.workflow_run_id = selected.run_id
        AND asked.type = 'workflow.phase.suspended'
        AND json_extract(asked.payload, '$.waitId') = step.wait_id
      ORDER BY asked.sequence DESC LIMIT 1) END AS person_prompt,
    CASE WHEN step.wait_cause = 'reply' THEN (
      SELECT json_object('questionId', json_extract(question.payload, '$.questionId'),
          'waitId', step.wait_id,
          'prompt', json_extract(asked.payload, '$.prompt'))
      FROM session_events AS asked
      JOIN session_events AS question ON question.session_id = asked.session_id
        AND question.type = 'question.asked'
        AND json_extract(question.payload, '$.waitId') = step.wait_id
      WHERE asked.session_id = selected.run_session_id AND asked.workflow_run_id = selected.run_id
        AND asked.type = 'workflow.phase.suspended'
        AND json_extract(asked.payload, '$.waitId') = step.wait_id
        AND NOT EXISTS (
          SELECT 1 FROM session_events AS closed
          WHERE closed.session_id = question.session_id AND closed.sequence > question.sequence
            AND ((closed.type = 'question.canceled'
                    AND json_extract(closed.payload, '$.questionId') =
                        json_extract(question.payload, '$.questionId'))
              OR (closed.type = 'question.wait.settled'
                    AND json_extract(closed.payload, '$.waitId') = step.wait_id)))
      ORDER BY question.sequence DESC LIMIT 1) END AS reply_question,
    {STEP_COLUMNS}, {account_columns}
  FROM selected
  LEFT JOIN run_execution_contexts AS context ON context.run_id = selected.run_id
  {join} workflow_steps AS step ON step.workflow_run_id = selected.run_id {position}
  LEFT JOIN provider_accounts AS account ON account.account_id = step.wait_account_id
  LEFT JOIN workflow_runs AS child ON child.parent_step_json IS NOT NULL
    AND json_extract(child.parent_step_json, '$.workflowRunId') = selected.run_id
    AND json_extract(child.parent_step_json, '$.nodeId') = step.node_id
    AND json_extract(child.parent_step_json, '$.attempt') = step.attempt
    AND json_extract(child.parent_step_json, '$.executionIndex') = step.execution_index
  LEFT JOIN agents ON agents.position = step.execution_index AND agents.place = 1
  LEFT JOIN answers ON answers.position = step.execution_index
  ORDER BY step.execution_index"#,
        openings = queued_steps_sql(),
        account_columns = spent_account_columns("account"),
    )
}

static SUMMARY_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{origin}, (SELECT COUNT(*) FROM workflow_steps AS step WHERE step.workflow_run_id = run.id)
          AS step_count, {LIVE_STEP_COLUMNS}, live.wait_cause AS waiting_cause,
          live.resume_at AS waiting_resume_at,
          CASE WHEN run.finished_at IS NOT NULL THEN {needed} ELSE 0 END AS needed_by_another_run",
        needed = crate::runs::deletion::NEEDED_BY_ANOTHER_RUN.as_str(),
        origin = CHAT_ORIGIN.as_str(),
    )
});

static RUN_SUMMARY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {RUN_COLUMNS}, json_extract(version.definition_body, '$.name') AS definition_name,
            {summary}
       FROM workflow_runs AS run
       JOIN workflow_versions AS version ON version.id=run.workflow_version_id
       {live}
      WHERE run.id=@run_id AND (@definition_id IS NULL OR version.definition_id=@definition_id)",
        summary = SUMMARY_COLUMNS.as_str(),
        live = LIVE_STEP.as_str(),
    )
});

// One statement answers the page and the total, so the two always describe the same runs; the
// anchor row keeps the total when the page is empty. The page reads one row past its size to learn
// whether another follows.
static LIST_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH matched AS (
    SELECT {RUN_COLUMNS}, json_extract(version.definition_body, '$.name') AS definition_name
    FROM workflow_runs AS run
    JOIN workflow_versions AS version ON version.id = run.workflow_version_id
    WHERE (@session_id IS NULL OR run.session_id = @session_id)
      AND (@workspace_id IS NULL OR EXISTS (
        SELECT 1 FROM run_execution_contexts AS context
        JOIN workspaces AS source ON source.id = context.workspace_id
        JOIN repo_mounts AS source_mount ON source_mount.id = source.repo_mount_id
        JOIN workspaces AS target ON target.id = @workspace_id
        JOIN repo_mounts AS target_mount ON target_mount.id = target.repo_mount_id
        WHERE context.run_id = run.id AND context.execution_root = target.fs_root
          AND source_mount.place IS target_mount.place
      ))
      AND (@statuses_json IS NULL
           OR run.status IN (SELECT value FROM json_each(@statuses_json)))
      AND (@trigger_kinds_json IS NULL
           OR json_extract(run.trigger_json, '$.kind')
              IN (SELECT value FROM json_each(@trigger_kinds_json)))
      AND (@started_after IS NULL OR run.started_at >= @started_after)
      AND (@started_before IS NULL OR run.started_at < @started_before)
      AND (@definition_id IS NULL OR version.definition_id = @definition_id)
      AND (@workflow_version_id IS NULL OR run.workflow_version_id = @workflow_version_id)
  ),
  page AS (
    SELECT * FROM matched
    WHERE @after_started_at IS NULL
       OR run_started_at < @after_started_at
       OR (run_started_at = @after_started_at AND run_id < @after_run_id)
    ORDER BY run_started_at DESC, run_id DESC
    LIMIT @page_row_limit
  )
  SELECT (SELECT COUNT(*) FROM matched) AS total_count, page.*,
    {summary},
    @session_id IS NULL OR EXISTS (SELECT 1 FROM sessions WHERE id = @session_id)
      AS session_exists,
    @definition_id IS NULL OR EXISTS (SELECT 1 FROM workflow_definitions WHERE id = @definition_id)
      AS definition_exists,
    @workflow_version_id IS NULL OR EXISTS (SELECT 1 FROM workflow_versions
      WHERE id = @workflow_version_id AND (@definition_id IS NULL OR definition_id = @definition_id))
      AS version_exists
  FROM (SELECT 1) AS anchor
  LEFT JOIN page ON TRUE
  LEFT JOIN workflow_runs AS run ON run.id = page.run_id
  LEFT JOIN workflow_versions AS version ON version.id = page.run_workflow_version_id
  {live}
  ORDER BY page.run_started_at DESC, page.run_id DESC",
        summary = SUMMARY_COLUMNS.as_str(),
        live = LIVE_STEP.as_str(),
    )
});

/// One run as `workflow.run.read` builds on it: its row, the first run of its chain, whether it
/// recorded an execution context, and every step in execution order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredWorkflowRunRead {
    /// The run's row.
    pub(crate) run: StoredWorkflowRun,
    /// The first run of its chain; absent once that run has been deleted.
    pub(crate) chain_root: Option<WorkflowChainRoot>,
    /// Whether the run recorded the checkout it works in.
    pub(crate) execution_context_captured: bool,
    /// The fix session linked to this run.
    pub(crate) fix_session_id: Option<SessionId>,
    /// The snapshot pair of a finished run or why the end is missing.
    pub(crate) review: Option<WorkflowRunReview>,
    /// The first run's chain question, if asked.
    pub(crate) chain_question: Option<WorkflowChainQuestion>,
    /// The edges of the pinned version, in definition order.
    pub(crate) edges: Vec<WorkflowEdge>,
    /// The live step in the run's graph.
    pub(crate) live_step: Option<WorkflowLiveStep>,
    /// The total cost across billed steps.
    pub(crate) cost: Option<WorkflowCost>,
    /// Every step, in execution order.
    pub(crate) steps: Vec<StoredWorkflowStep>,
}

/// One run as the runs list reads it: its row, its workflow's name, how many steps it has, and,
/// while a step waits, what the live step waits on and when it resumes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredWorkflowRunListEntry {
    /// The run's row.
    pub(crate) run: StoredWorkflowRun,
    /// Its workflow's name in the version it pins.
    pub(crate) definition_name: NonEmptyText,
    /// The live step in the run's graph.
    pub(crate) live_step: Option<WorkflowLiveStep>,
    /// The total cost across billed steps.
    pub(crate) cost: Option<WorkflowCost>,
    /// How many steps it has.
    pub(crate) step_count: SafeInt<0>,
    /// Another run still needs this finished record to resume or recover.
    pub(crate) needed_by_another_run: bool,
    /// What the live step waits on.
    pub(crate) wait_cause: Option<WorkflowWaitCause>,
    /// When that step's account wait resumes itself, where one is armed.
    pub(crate) resume_at: Option<WireInstant>,
}

/// One page of the runs list, newest first, and how many runs the filters match in all. Each run
/// is listed once across pages: the order is the run's start and then its id, neither of which
/// changes after the run is written.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredWorkflowRunListPage {
    /// The page's runs.
    pub(crate) runs: Vec<StoredWorkflowRunListEntry>,
    /// Where the next page starts; absent on the last.
    pub(crate) next_cursor: Option<WorkflowRunListCursor>,
    /// How many runs the filters match.
    pub(crate) total_count: SafeInt<0>,
}

/// Why a run read or a runs-list read failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowRunStoreError {
    /// No run answers to the id (`workflow.run.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// The requested session is absent.
    #[error("the workflow session is missing")]
    Session(SessionId),
    /// The cursor is not one this store wrote (`workflow.cursorUnresolvable`).
    #[error(transparent)]
    CursorUnresolvable(#[from] WorkflowCursorUnresolvable),
    /// SQLite failed the read, or a stored value did not read as its type.
    #[error("reading the workflow runs failed")]
    Database(#[from] rusqlite::Error),
}

/// Reads runs and their steps for the run page and the runs list, on one of the daemon's read
/// connections, which sees each write once it has committed.
pub(crate) struct WorkflowRunStore<'connection> {
    /// A read-only connection.
    reader: &'connection Connection,
}

// A run list's place after the run a page ended on.
struct RunListPlace {
    started_at: WireInstant,
    workflow_run_id: WorkflowRunId,
}

impl<'connection> WorkflowRunStore<'connection> {
    /// A store reading through `reader`, one of the daemon's read-only connections.
    pub(crate) fn new(reader: &'connection Connection) -> Self {
        Self { reader }
    }

    /// The newest summary of a changed run. A deletion supersedes a pending state frame.
    pub(crate) fn summary(
        &self,
        run: WorkflowRunId,
        definition: Option<WorkflowDefinitionId>,
    ) -> Result<Option<WorkflowRunSummary>, ReadError> {
        self.reader
            .prepare_cached(&RUN_SUMMARY_SQL)
            .and_then(|mut statement| {
                statement.query_row(
                    named_params! {
                        "@run_id": run.text().as_str(),
                        "@definition_id": definition.map(|id| id.text()).as_ref().map(UuidText::as_str),
                    },
                    |row| {
                        let mut entry = list_entry_from_row(row)?;
                        entry.cost = run_totals(self.reader, &[run])?.remove(&run);
                        Ok(entry)
                    },
                ).optional()
            })
            .map_err(WorkflowRunStoreError::from)?
            .map(responses::summary)
            .transpose()
    }

    /// A single changed step, including the account label and any recorded answer.
    pub(crate) fn step(
        &self,
        run: WorkflowRunId,
        definition: Option<WorkflowDefinitionId>,
        execution_index: u64,
        words: &ProviderWords,
    ) -> Result<Option<WorkflowStep>, ReadError> {
        self.reader.prepare_cached(&READ_STEP_SQL)
            .and_then(|mut statement| statement.query_row(
                named_params! {
                    "@run_id": run.text().as_str(),
                    "@definition_id": definition.map(|id| id.text()).as_ref().map(UuidText::as_str),
                    "@execution_index": i64::try_from(execution_index).expect("step positions are safe integers"),
                },
                |row| {
                    let index = safe_int_column(row, column(row, "step_execution_index")?)?;
                    stored_step_from_row(run, row, execution_cost(self.reader, run, index)?)
                },
            ).optional())
            .map_err(WorkflowRunStoreError::from)?
            .map(|step| responses::step_response(step,words)).transpose()
    }

    /// A crash or cancellation can settle many steps with a single event. Walk their
    /// positions one at a time while the client has credit.
    pub(crate) fn canceled_step(
        &self,
        run: WorkflowRunId,
        definition: Option<WorkflowDefinitionId>,
        from: u64,
    ) -> Result<Option<u64>, WorkflowRunStoreError> {
        let canceled = <&'static str>::from(WorkflowStepStatus::Canceled);
        let from = i64::try_from(from).expect("a step position and its successor fit i64");
        Ok(self
            .reader
            .prepare_cached(
                "SELECT step.execution_index FROM workflow_steps AS step
              JOIN workflow_runs AS run ON run.id=step.workflow_run_id
              JOIN workflow_versions AS version ON version.id=run.workflow_version_id
             WHERE step.workflow_run_id=?1 AND step.status=?2 AND step.execution_index>=?3
               AND (?4 IS NULL OR version.definition_id=?4)
             ORDER BY step.execution_index LIMIT 1",
            )?
            .query_row(
                (
                    run.text().as_str(),
                    canceled,
                    from,
                    definition
                        .map(|id| id.text())
                        .as_ref()
                        .map(UuidText::as_str),
                ),
                |row| Ok(safe_int_column::<0>(row, 0)?.get()),
            )
            .optional()?)
    }

    /// The common page bound for tools and the runs table. More runs follow the cursor.
    pub(crate) fn page(
        &self,
        request: &WorkflowRunListRequest,
    ) -> Result<StoredWorkflowRunListPage, WorkflowRunStoreError> {
        let limit = SafeInt::new(100).expect("a positive page size");
        self.list(
            request,
            request.limit.map_or(limit, |asked| asked.min(limit)),
        )
    }

    /// The run `workflow_run_id` names, with its chain's first run and its steps. Fails with
    /// [`WorkflowRunStoreError::NotFound`] when there is none, and with
    /// [`WorkflowRunStoreError::Database`] when SQLite fails or a stored value does not read.
    pub(crate) fn read(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> Result<StoredWorkflowRunRead, WorkflowRunStoreError> {
        let mut statement = self.reader.prepare_cached(&READ_RUN_SQL)?;
        let mut rows =
            statement.query(named_params! { "@run_id": workflow_run_id.text().as_str() })?;
        let Some(first) = rows.next()? else {
            return Err(WorkflowNotFound::Run { workflow_run_id }.into());
        };
        let run = stored_run_from_row(first)?;
        let chain_root = chain_root_from_row(first)?;
        let execution_context_captured = first.get(column(first, "execution_context_captured")?)?;
        let review = if execution_context_captured && run.finished_at.is_some() {
            Some(
                match optional_text_column(
                    first,
                    column(first, "point_capture_error")?,
                    closed_word,
                )? {
                    Some(reason) => WorkflowRunReview::Missing { reason },
                    None => WorkflowRunReview::Pinned {
                        epoch: WorkflowRunEpoch(safe_int_column(first, column(first, "epoch")?)?),
                    },
                },
            )
        } else {
            None
        };
        let chain_question =
            match optional_text_column(first, column(first, "chain_decision")?, closed_word)? {
                Some(decision) => Some(WorkflowChainQuestion::Answered {
                    decision,
                    device_id: Some(text_column(
                        first,
                        column(first, "chain_device")?,
                        closed_word,
                    )?),
                    answered_at: text_column(
                        first,
                        column(first, "chain_at")?,
                        WireInstant::try_from,
                    )?,
                    run_count: safe_int_column(first, column(first, "chain_count")?)?,
                }),
                None if first.get(column(first, "chain_wait")?)? => {
                    Some(WorkflowChainQuestion::Open {})
                }
                None => None,
            };
        let edges = text_column(first, column(first, "edges")?, |json| {
            serde_json::from_str(&json)
        })?;
        let fix_session_id = optional_text_column(first, column(first, "fix_session_id")?, |id| {
            SessionId::new(&id)
        })?;
        let live_step = live_step_from_row(first)?;
        let mut costs = run_costs(self.reader, workflow_run_id)?;
        let mut steps = Vec::new();
        let mut row = Some(first);
        while let Some(step_row) = row {
            // A run with no step yet reads as one row whose step columns are all null.
            if let Some(index) =
                optional_safe_int_column(step_row, column(step_row, "step_execution_index")?)?
            {
                steps.push(stored_step_from_row(
                    workflow_run_id,
                    step_row,
                    costs.steps.remove(&index),
                )?);
            }
            row = rows.next()?;
        }
        Ok(StoredWorkflowRunRead {
            run,
            chain_root,
            execution_context_captured,
            fix_session_id,
            review,
            chain_question,
            edges,
            live_step,
            cost: costs.total,
            steps,
        })
    }

    /// One page of at most `page_size` runs the request's filters match, newest first, after the
    /// run its cursor names. Fails with [`WorkflowRunStoreError::CursorUnresolvable`] for a cursor
    /// this store did not write, and [`WorkflowRunStoreError::Database`] when SQLite fails or a
    /// stored value does not read.
    pub(crate) fn list(
        &self,
        request: &WorkflowRunListRequest,
        page_size: SafeInt<1>,
    ) -> Result<StoredWorkflowRunListPage, WorkflowRunStoreError> {
        let after = request
            .cursor
            .as_ref()
            .map(decode_run_list_cursor)
            .transpose()?;
        let started_after = match request.started_after.as_ref().map(stored_instant_bound) {
            // Every stored start is after an instant before the year 0000.
            None | Some(StoredInstantBound::BeforeEvery) => None,
            Some(StoredInstantBound::At(instant)) => Some(instant),
            Some(StoredInstantBound::AfterEvery) => return Ok(empty_page()),
        };
        let started_before = match request.started_before.as_ref().map(stored_instant_bound) {
            // Every stored start is before an instant past the last a timestamp holds.
            None | Some(StoredInstantBound::AfterEvery) => None,
            Some(StoredInstantBound::At(instant)) => Some(instant),
            Some(StoredInstantBound::BeforeEvery) => return Ok(empty_page()),
        };
        let statuses_json = request.status.as_ref().map(json_list_value);
        let trigger_kinds_json = request.trigger_kind.as_ref().map(json_list_value);
        let page_size = usize::try_from(i64::from(page_size))
            .expect("a safe integer page size fits the platform's sizes");
        let page_row_limit = i64::from(page_size_plus_one(page_size));
        // A fully consumed page releases its cursor before we read prices. Keep the same
        // snapshot through both reads, including when a caller already holds a transaction.
        let _snapshot = self
            .reader
            .is_autocommit()
            .then(|| self.reader.unchecked_transaction())
            .transpose()?;
        let mut statement = self.reader.prepare_cached(&LIST_RUNS_SQL)?;
        let mut rows = statement.query(named_params! {
            "@session_id": request.session_id.map(|id| id.text()).as_ref().map(UuidText::as_str),
            "@workspace_id": request.workspace_id.map(|id| id.text()).as_ref().map(UuidText::as_str),
            "@statuses_json": statuses_json,
            "@trigger_kinds_json": trigger_kinds_json,
            "@started_after": started_after.as_ref().map(WireInstant::as_str),
            "@started_before": started_before.as_ref().map(WireInstant::as_str),
            "@definition_id": request
                .definition_id
                .map(|id| id.text())
                .as_ref()
                .map(UuidText::as_str),
            "@workflow_version_id": request
                .workflow_version_id
                .map(|id| id.text())
                .as_ref()
                .map(UuidText::as_str),
            "@after_started_at": after.as_ref().map(|after| after.started_at.as_str()),
            "@after_run_id": after
                .as_ref()
                .map(|after| after.workflow_run_id.text())
                .as_ref()
                .map(UuidText::as_str),
            "@page_row_limit": page_row_limit,
        })?;
        let mut total_count = None;
        let mut runs = Vec::new();
        let mut has_more = false;
        while let Some(row) = rows.next()? {
            if total_count.is_none() {
                check_filters(request, row)?;
                total_count = Some(safe_int_column(row, column(row, "total_count")?)?);
            }
            // The anchor row alone, with no run, holds the total of an empty page.
            if row
                .get::<_, Option<String>>(column(row, "run_id")?)?
                .is_none()
            {
                continue;
            }
            if runs.len() == page_size {
                has_more = true;
                break;
            }
            runs.push(list_entry_from_row(row)?);
        }
        if let Some(cursor) = &request.cursor
            && runs.is_empty()
        {
            return Err(WorkflowCursorUnresolvable::new(
                cursor.as_str(),
                UnresolvableCursorReason::PastEnd,
            )
            .into());
        }
        let ids: Vec<_> = runs.iter().map(|entry| entry.run.workflow_run_id).collect();
        let mut costs = run_totals(self.reader, &ids)?;
        for entry in &mut runs {
            entry.cost = costs.remove(&entry.run.workflow_run_id);
        }
        let next_cursor = if has_more {
            runs.last().map(|last: &StoredWorkflowRunListEntry| {
                encode_run_list_cursor(&last.run.started_at, last.run.workflow_run_id)
            })
        } else {
            None
        };
        Ok(StoredWorkflowRunListPage {
            runs,
            next_cursor,
            total_count: total_count.expect("the anchor row always answers the total"),
        })
    }
}

/// The cursor naming the run a page ended on: its stored start and its id, which a later page
/// starts after.
fn encode_run_list_cursor(
    started_at: &WireInstant,
    workflow_run_id: WorkflowRunId,
) -> WorkflowRunListCursor {
    WorkflowRunListCursor::new(format!(
        "{}_{}",
        started_at.as_str(),
        workflow_run_id.text().as_str()
    ))
    .expect("a stored instant and a run id run to 61 characters, inside the cursor's bound")
}

// Reads a cursor back. Fails for one [`encode_run_list_cursor`] did not write: its start must be
// in the stored form and its id lowercase, so the cursor re-encodes to the same text.
fn decode_run_list_cursor(
    cursor: &WorkflowRunListCursor,
) -> Result<RunListPlace, WorkflowCursorUnresolvable> {
    let not_written =
        || WorkflowCursorUnresolvable::new(cursor.as_str(), UnresolvableCursorReason::NotWritten);
    let (started_at, run_id) = cursor.as_str().split_once('_').ok_or_else(not_written)?;
    let started_at = WireInstant::try_from(started_at.to_owned()).map_err(|_not_an_instant| {
        // The cursor's text is in the refusal; the failure names nothing more.
        not_written()
    })?;
    let workflow_run_id = WorkflowRunId::new(run_id).map_err(|_not_an_id| not_written())?;
    let place = RunListPlace {
        started_at,
        workflow_run_id,
    };
    if encode_run_list_cursor(&place.started_at, place.workflow_run_id).as_str() == cursor.as_str()
        && matches!(
            stored_instant_bound(&place.started_at),
            StoredInstantBound::At(ref stored) if stored == &place.started_at
        )
    {
        Ok(place)
    } else {
        Err(not_written())
    }
}

fn empty_page() -> StoredWorkflowRunListPage {
    StoredWorkflowRunListPage {
        runs: Vec::new(),
        next_cursor: None,
        total_count: SafeInt::new(0).expect("zero is a safe integer"),
    }
}

// One row past the page says whether another page follows.
fn page_size_plus_one(page_size: usize) -> u32 {
    u32::try_from(page_size.saturating_add(1)).unwrap_or(u32::MAX)
}

fn check_filters(
    request: &WorkflowRunListRequest,
    row: &Row<'_>,
) -> Result<(), WorkflowRunStoreError> {
    if let Some(id) = request.session_id
        && !row.get::<_, bool>("session_exists")?
    {
        return Err(WorkflowRunStoreError::Session(id));
    }
    if let Some(definition_id) = request.definition_id
        && !row.get::<_, bool>("definition_exists")?
    {
        return Err(WorkflowNotFound::Definition { definition_id }.into());
    }
    if let Some(workflow_version_id) = request.workflow_version_id
        && !row.get::<_, bool>("version_exists")?
    {
        return Err(
            WorkflowNotFound::Version(crate::not_found::WorkflowVersionAddress::Id {
                workflow_version_id,
            })
            .into(),
        );
    }
    Ok(())
}

fn live_step_from_row(row: &Row<'_>) -> rusqlite::Result<Option<WorkflowLiveStep>> {
    let Some(index) = optional_safe_int_column::<0>(row, column(row, "live_index")?)? else {
        return Ok(None);
    };
    let index = SafeInt::new(index.get() + 1).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok(Some(WorkflowLiveStep {
        index,
        total: index.max(safe_int_column(row, column(row, "node_count")?)?),
        node_name: text_column(row, column(row, "live_name")?, closed_word)?,
    }))
}

fn list_entry_from_row(row: &Row<'_>) -> rusqlite::Result<StoredWorkflowRunListEntry> {
    Ok(StoredWorkflowRunListEntry {
        run: stored_run_from_row(row)?,
        definition_name: text_column(row, column(row, "definition_name")?, closed_word)?,
        cost: None,
        live_step: live_step_from_row(row)?,
        step_count: safe_int_column(row, column(row, "step_count")?)?,
        needed_by_another_run: row.get(column(row, "needed_by_another_run")?)?,
        wait_cause: optional_text_column(row, column(row, "waiting_cause")?, closed_word)?,
        resume_at: optional_text_column(
            row,
            column(row, "waiting_resume_at")?,
            WireInstant::try_from,
        )?,
    })
}

// The chain's first run, absent once it has been deleted.
fn chain_root_from_row(row: &Row<'_>) -> rusqlite::Result<Option<WorkflowChainRoot>> {
    let Some(run_id) = optional_text_column(row, column(row, "root_run_id")?, |text| {
        WorkflowRunId::new(&text)
    })?
    else {
        return Ok(None);
    };
    Ok(Some(WorkflowChainRoot {
        run_id,
        definition_id: text_column(row, column(row, "root_definition_id")?, |text| {
            WorkflowDefinitionId::new(&text)
        })?,
        workflow_name: text_column(row, column(row, "root_workflow_name")?, closed_word)?,
        started_at: text_column(row, column(row, "root_started_at")?, WireInstant::try_from)?,
        run_count: safe_int_column(row, column(row, "root_run_count")?)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::{decode_run_list_cursor, encode_run_list_cursor};
    use proptest::prelude::*;
    use rstest::rstest;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::workflow::run::id::WorkflowRunId;
    use sidekicks_contracts::workflow::run::list::WorkflowRunListCursor;
    proptest! {
        /// Mutation: write the cursor's start in another form than the stored one, so the read
        /// refuses what the store wrote.
        #[test]
        fn a_written_cursor_reads_back_to_its_run(
            millisecond in 0_i64..253_402_300_799_999,
            id_bits in any::<u128>(),
        ) {
            let started_at = WireInstant::from_timestamp(
                jiff::Timestamp::from_millisecond(millisecond).expect("in range"),
            )
            .expect("after the year 0000");
            let workflow_run_id =
                WorkflowRunId::try_from(uuid::Builder::from_random_bytes(id_bits.to_le_bytes())
                    .into_uuid())
                    .expect("a random UUID is a run id");
            let cursor = encode_run_list_cursor(&started_at, workflow_run_id);
            let place = decode_run_list_cursor(&cursor).expect("a written cursor reads back");
            prop_assert_eq!(place.started_at, started_at);
            prop_assert_eq!(place.workflow_run_id, workflow_run_id);
        }
    }

    /// Mutation: accept a cursor that does not re-encode to its own text (an offset start, an
    /// uppercase id), so a page starts at a place no page ended on.
    #[rstest]
    #[case("2026-10-02T02:00:00.000+02:00_0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e52")]
    #[case("2026-10-02T00:00:00.000Z_0199C1A2-7B3E-7C4D-8E5F-0A1B2C3D4E52")]
    #[case("2026-10-02T00:00:00.000Z0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e52")]
    #[case("2026-02-30T00:00:00.000Z_0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e52")]
    fn a_cursor_the_store_did_not_write_is_refused(#[case] text: &str) {
        let cursor = WorkflowRunListCursor::new(text.to_owned()).expect("a cursor's length");
        assert!(decode_run_list_cursor(&cursor).is_err());
    }
}
