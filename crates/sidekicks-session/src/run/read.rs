//! Reads a run's current state and version from its `runs` row, or its session, parent and state;
//! the workspace its execution context bound it in; the runs not yet ended across
//! every session or in one, those of one session with the agent each runs for, and those of one
//! session as a resume names them to the provider, with their open turns; the ended runs
//! that hold a turn with no end, across every session or in one; the provider subagents beneath
//! one run that are live or hold a turn with no end; and the provider a run runs on, from its
//! runtime binding or the binding of the parent whose provider process it runs in; and whether
//! a newer lead run of its session, a turn its provider started, took a lead run's turn; and why a
//! run failed, as its failure's cause names it.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, Row, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::{RUN_LIFECYCLE_EVENT_TYPES, SessionEventType};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::WorkspaceId;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::session_control::{LiveRunResume, OpenTurnResume};
use sidekicks_provider::runtime_binding::store::{PROVIDER_ACCOUNT_MEMBER, StoredBindingIdInvalid};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::session_scope::SessionScopedSql;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::readable_event_sql;

use crate::queue_store::QueueItemReader;
use crate::run::agent::queued_run_agent_sql;
use crate::run::engine::turns::guards::{open_turns_sql, turn_holds_no_end_sql};
use crate::run::restart::read_is_run_stopping;
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

pub mod grants;

/// The run's newest started turn that holds no end. Also guards targeted interrupts.
pub(crate) fn newest_open_turn_sql(run_id: &str) -> String {
    open_turns_sql(run_id, "ORDER BY started.turn_number DESC\n  LIMIT 1")
}

static SELECT_OPEN_TURN_SQL: LazyLock<String> = LazyLock::new(|| newest_open_turn_sql("@run_id"));

// A late turn end must leave the question in control of the run until its answer commits.
static HAS_RECOVERY_QUESTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.type = @requested FROM session_events AS event
         WHERE event.session_id = @session_id AND event.run_id = @run_id
           AND event.type IN (@requested, @resolved) AND {readable}
         ORDER BY event.sequence DESC LIMIT 1",
        readable = readable_event_sql("event"),
    )
});

/// The cause on the newest readable `agent.run.failed` of the run in `runs` while it reads
/// `failed`, as a column of a statement binding `@session_id` and `@read_bound`, found on the
/// index of one session's events by type.
pub(crate) static RUN_FAILURE_CAUSE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "(SELECT json_extract(failed.payload, '$.failureCause') FROM session_events AS failed
          WHERE runs.state = '{failed_state}' AND failed.session_id = @session_id
            AND failed.run_id = runs.run_id AND failed.type = '{failed}' AND {readable}
          ORDER BY failed.sequence DESC LIMIT 1)",
        failed_state = <&'static str>::from(RunState::Failed),
        failed = SessionEventType::AgentRunFailed.as_str(),
        readable = readable_event_sql("failed"),
    )
});

// One run's failure cause.
static FAILURE_CAUSE_OF_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM runs WHERE runs.run_id = @run_id",
        *RUN_FAILURE_CAUSE_SQL
    )
});

/// A run as it stands now. `version` counts every progression of the run, state changes and
/// applied interventions alike; a decision taken from it is guarded again inside the write it
/// decides, since another write may land between the read and that write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRead {
    /// The run's version.
    pub version: i64,
    /// The session the run belongs to.
    pub session_id: SessionId,
    /// The run's current state.
    pub state: RunState,
}

/// A run's session, the run it was started beneath and its current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunParentage {
    /// The session the run belongs to.
    pub session_id: SessionId,
    /// The run it was started beneath, `None` for a lead run.
    pub parent_run_id: Option<RunId>,
    /// How its parent started it, absent on a lead run.
    pub reached_by: Option<ChildRunProvenance>,
    /// Its current state.
    pub state: RunState,
}

/// A run and the session it belongs to, as a read across sessions names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionRun {
    /// The run.
    pub run_id: RunId,
    /// Its session.
    pub session_id: SessionId,
}

/// A row whose first column is a run's id and second its session's, as a [`SessionRun`]. Fails
/// when either does not read as its id.
pub fn session_run_of_row(row: &Row<'_>) -> rusqlite::Result<SessionRun> {
    Ok(SessionRun {
        run_id: text_column(row, 0, |text| RunId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
    })
}

/// A run not yet ended, with the parent it was reached from and how; both absent on a lead run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRun {
    /// The run.
    pub run_id: RunId,
    /// Its state and version.
    pub run: RunRead,
    /// The separate conversation root, including for a native helper under that root.
    pub independent_owner: Option<RunId>,
    /// The run it was reached from; absent on a lead run.
    pub(crate) parent_run_id: Option<RunId>,
    /// How it was reached from its parent; absent on a lead run.
    pub(crate) reached_by: Option<ChildRunProvenance>,
}

impl LiveRun {
    /// Whether it is a lead run, reached from no other run.
    pub fn is_lead(&self) -> bool {
        self.parent_run_id.is_none()
    }
}

const SELECT_RUN_SQL: &str = "SELECT session_id, state, run_version FROM runs WHERE run_id = ?";

const SELECT_RUN_BOUND_WORKSPACE_SQL: &str =
    "SELECT workspace_id FROM run_execution_contexts WHERE run_id = ?";

const SELECT_RUN_PARENTAGE_SQL: &str =
    "SELECT session_id, parent_run_id, state, reached_by FROM runs WHERE run_id = ?";

// The run a provider's helper was dispatched beneath; no row for a run reached any other way.
static SELECT_HELPER_LEAD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT parent_run_id FROM runs WHERE run_id = @run_id AND reached_by = '{}'",
        <&'static str>::from(ChildRunProvenance::ProviderSubagent)
    )
});

/// The run `run_id` was dispatched beneath where it is a provider's own helper, whose process it
/// runs in; `None` for a run reached any other way, a lead or an unknown run. Fails as the read
/// fails.
pub(crate) fn read_helper_lead(
    reader: &Connection,
    run_id: &RunId,
) -> rusqlite::Result<Option<RunId>> {
    Ok(reader
        .prepare_cached(&SELECT_HELPER_LEAD_SQL)?
        .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
            optional_text_column(row, 0, |text| RunId::new(&text))
        })
        .optional()?
        .flatten())
}

// The run's own `agent.run.failed` row naming a setup failure, found on the index of one session's
// runs' events by type, so the read never walks the log.
static SELECT_FAILED_AT_SETUP_SQL: LazyLock<String> = LazyLock::new(|| {
    let setup_failure = serde_json::to_value(RunFailureCategory::SetupFailure)
        .expect("a failure category writes as a word");
    format!(
        "SELECT 1 FROM session_events
  WHERE session_id = @session_id AND run_id = @run_id AND type = '{failed}'
    AND json_extract(payload, '$.failureCategory') = '{setup_failure}'
  LIMIT 1",
        failed = SessionEventType::AgentRunFailed.as_str(),
        setup_failure = setup_failure
            .as_str()
            .expect("a failure category is a word"),
    )
});

/// The recursive table `lineage(origin_run_id, run_id, depth)` for a `WITH RECURSIVE` clause:
/// each run the query `origin_runs_sql` selects as `run_id`, at depth 0, then each parent whose
/// provider process a provider subagent runs in, one step up per depth.
pub(crate) fn provider_lineage_sql(origin_runs_sql: &str) -> String {
    format!(
        "lineage(origin_run_id, run_id, depth) AS (
    SELECT origin.run_id, origin.run_id, 0 FROM ({origin_runs_sql}) AS origin
    UNION ALL
    SELECT lineage.origin_run_id, runs.parent_run_id, lineage.depth + 1
      FROM runs JOIN lineage ON runs.run_id = lineage.run_id
      WHERE runs.reached_by = '{provider_subagent}'
  )",
        provider_subagent = <&'static str>::from(ChildRunProvenance::ProviderSubagent),
    )
}

/// The order that puts first, of the `binding` rows joined to `lineage`, the newest binding of the
/// nearest run up the lineage that has one.
pub(crate) const NEAREST_LINEAGE_BINDING_ORDER_SQL: &str =
    "ORDER BY lineage.depth, binding.created_at DESC, binding.id DESC LIMIT 1";

// Only native children share a process. The deepest ancestor here can be an ended run.
// A root still naming a parent belongs to a workflow or bridge, even with no helper id.
const INDEPENDENT_OWNER_SQL: &str =
    "SELECT CASE WHEN owner.parent_run_id IS NOT NULL THEN owner.run_id END
     FROM lineage JOIN runs AS owner ON owner.run_id = lineage.run_id
     ORDER BY lineage.depth DESC LIMIT 1";

// A correlated column on a run row. Leads never need the walk.
static LIVE_OWNER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "CASE WHEN runs.parent_run_id IS NOT NULL THEN
           (WITH RECURSIVE {} {INDEPENDENT_OWNER_SQL}) END",
        provider_lineage_sql("SELECT runs.run_id AS run_id"),
    )
});

// Walks up from the run through each provider subagent to the parent whose process it runs in, and
// takes the nearest run with a binding; a run's bindings all name the provider its first spawn
// bound, so that run's newest one answers, with its id.
static SELECT_RUN_PROVIDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE {lineage}
  SELECT binding.id, binding.provider_name, ({INDEPENDENT_OWNER_SQL}),
         json_extract(binding.spawn_config, '$.{PROVIDER_ACCOUNT_MEMBER}')
  FROM lineage JOIN runtime_bindings AS binding ON binding.run_id = lineage.run_id
  {NEAREST_LINEAGE_BINDING_ORDER_SQL}",
        lineage = provider_lineage_sql("SELECT @run_id AS run_id"),
    )
});

// Walks down `idx_runs_parent` through every provider subagent of the one run's tree, ended ones
// included, since a run beneath an ended one still runs in the same process; it keeps those live
// or holding a turn with no end.
static SELECT_UNSETTLED_PROVIDER_SUBAGENTS_SQL: LazyLock<String> = LazyLock::new(|| {
    let terminal_states = &*RUN_TERMINAL_STATES_SQL;
    let provider_subagent = <&'static str>::from(ChildRunProvenance::ProviderSubagent);
    let open_turn = open_turns_sql("subagents.run_id", "LIMIT 1");
    format!(
        "WITH RECURSIVE subagents(run_id, state) AS (
    SELECT run_id, state FROM runs
      WHERE parent_run_id = @run_id AND reached_by = '{provider_subagent}'
    UNION ALL
    SELECT runs.run_id, runs.state FROM runs JOIN subagents ON runs.parent_run_id = subagents.run_id
      WHERE runs.reached_by = '{provider_subagent}'
  )
  SELECT run_id FROM subagents
  WHERE state NOT IN ({terminal_states}) OR EXISTS ({open_turn})"
    )
});

// Spelled as the partial index on live runs spells it, so the scan reads that index.
static SELECT_LIVE_RUNS_SQL: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    SessionScopedSql::new("session_id", |session_condition| {
        format!(
            "SELECT run_id, session_id, state, run_version, parent_run_id, reached_by, {}
  FROM runs
  WHERE state NOT IN ({}) {session_condition}",
            *LIVE_OWNER_SQL, *RUN_TERMINAL_STATES_SQL
        )
    })
});

// A session's live runs in the order they were written, each with the run it was started beneath,
// the provider's id of the helper it is, from the newest helper start naming it as the helper's own
// run, its state, and the model and role the helper's node keeps from its first start.
static SELECT_LIVE_RUN_SUBAGENTS_SQL: LazyLock<String> = LazyLock::new(|| {
    let started = SessionEventType::AgentSubagentStarted;
    format!(
        "SELECT runs.run_id, runs.parent_run_id,
    (SELECT json_extract(started.payload, '$.subagentId')
       FROM session_events AS started
      WHERE started.session_id = runs.session_id
        AND started.category = '{started_category}'
        AND started.type = '{started}'
        AND json_extract(started.payload, '$.childRunId') = runs.run_id
      ORDER BY started.sequence DESC
      LIMIT 1) AS subagent_id,
    runs.state, nodes.model_id, {owner}, nodes.role
  FROM runs LEFT JOIN agent_tree_nodes AS nodes
    ON nodes.own_run_id = runs.run_id AND nodes.session_id = runs.session_id
  WHERE runs.session_id = @session_id
    AND runs.state NOT IN ({terminal_states})
  ORDER BY runs.rowid",
        owner = *LIVE_OWNER_SQL,
        started = started.as_str(),
        started_category = started.category().as_str(),
        terminal_states = *RUN_TERMINAL_STATES_SQL,
    )
});

// Every started turn with no end of a session's live runs, under the provider's own turn id where
// its start names one, with the id of its start, in turn order within each run.
static SELECT_LIVE_RUN_OPEN_TURNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT started.run_id, started.turn_number,
    json_extract(started.payload, '$.providerTurnId'), started.id
  FROM runs JOIN session_events AS started ON started.run_id = runs.run_id
  WHERE runs.session_id = @session_id
    AND runs.state NOT IN ({terminal_states})
    AND started.session_id = @session_id
    AND started.category = '{category}'
    AND started.type = '{started}'
    AND {no_end}
  ORDER BY started.run_id, started.turn_number",
        terminal_states = *RUN_TERMINAL_STATES_SQL,
        category = EventCategory::RunLifecycle.as_str(),
        started = SessionEventType::AgentTurnStarted.as_str(),
        no_end = turn_holds_no_end_sql(),
    )
});

// A run's agent is on its `agent.run.queued` row, by id or inside the agent it brought in. Its
// newest touch is its newest readable `runLifecycle` event. Both read the run-and-type index on the
// event log; the unary `+` drops the run id column's affinity, which would keep the index from
// serving.
static SELECT_SESSION_LIVE_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    let run_queued = SessionEventType::AgentRunQueued.as_str();
    let lifecycle_types = sql_list_of(
        RUN_LIFECYCLE_EVENT_TYPES
            .iter()
            .copied()
            .map(SessionEventType::as_str),
    );
    let terminal_states = &*RUN_TERMINAL_STATES_SQL;
    let readable_queued = readable_event_sql("queued");
    let agent = queued_run_agent_sql("queued");
    let readable_lifecycle = readable_event_sql("lifecycle");
    let readable_turn = readable_event_sql("turn");
    let readable_pause = readable_event_sql("pause");
    let pause_states = sql_list_of([RunState::Pausing, RunState::Paused].map(<&'static str>::from));
    let pausing_state = <&'static str>::from(RunState::Pausing);
    let pausing = SessionEventType::AgentRunPausing.as_str();
    let paused = SessionEventType::AgentRunPaused.as_str();
    let started = SessionEventType::AgentTurnStarted.as_str();
    format!(
        "SELECT run_id, parent_run_id, state, run_version,
    (SELECT {agent}
       FROM session_events AS queued
      WHERE queued.session_id = runs.session_id
        AND queued.type = '{run_queued}'
        AND queued.run_id = +runs.run_id
        AND {readable_queued}) AS agent_id,
    (SELECT touched.occurred_at
       FROM session_events AS touched
      WHERE touched.session_id = runs.session_id
        AND touched.sequence = (
          SELECT MAX(lifecycle.sequence)
            FROM session_events AS lifecycle
           WHERE lifecycle.session_id = runs.session_id
             AND lifecycle.type IN ({lifecycle_types})
             AND lifecycle.run_id = +runs.run_id
             AND {readable_lifecycle})) AS touched_at,
    (SELECT turn.occurred_at
       FROM session_events AS turn
      WHERE turn.session_id = runs.session_id
        AND turn.type = '{started}'
        AND turn.run_id = +runs.run_id
        AND {readable_turn}
      ORDER BY turn.sequence DESC LIMIT 1) AS turn_started_at,
    CASE WHEN runs.state IN ({pause_states}) THEN (
      SELECT pause.occurred_at FROM session_events AS pause
       WHERE pause.session_id = runs.session_id AND pause.run_id = +runs.run_id
         AND {readable_pause}
         AND (pause.type = '{pausing}' OR (pause.type = '{paused}'
              AND json_extract(pause.payload, '$.previousState') IS NOT '{pausing_state}'))
       ORDER BY pause.sequence DESC LIMIT 1) END AS paused_at
  FROM runs
  WHERE session_id = @session_id
    AND state NOT IN ({terminal_states})
  ORDER BY rowid"
    )
});

// Every ended run that holds a started turn with no end, with its session, read through the turn
// starts' own run columns.
static SELECT_ENDED_RUNS_WITH_OPEN_TURNS_SQL: LazyLock<SessionScopedSql> = LazyLock::new(|| {
    let category = EventCategory::RunLifecycle.as_str();
    SessionScopedSql::new("runs.session_id", |session_condition| {
        format!(
            "SELECT DISTINCT runs.run_id, runs.session_id
  FROM runs JOIN session_events AS started ON started.run_id = runs.run_id
  WHERE runs.state IN ({terminal_states})
    AND started.category = '{category}'
    AND started.type = '{started}'
    AND {no_end}
    {session_condition}",
            terminal_states = *RUN_TERMINAL_STATES_SQL,
            started = SessionEventType::AgentTurnStarted.as_str(),
            no_end = turn_holds_no_end_sql(),
        )
    })
});

/// Reads runs on the daemon's read-only connection, which sees each write once it has committed.
/// A stored value that does not read as its type fails the read with
/// `rusqlite::Error::FromSqlConversionFailure`, keeping why.
pub struct RunStateReader<'connection> {
    /// The daemon's read-only connection.
    reader: &'connection Connection,
}

impl<'connection> RunStateReader<'connection> {
    /// A reader over `reader`, the daemon's read-only connection.
    pub fn new(reader: &'connection Connection) -> Self {
        Self { reader }
    }

    /// The newest turn of this run without a recorded end. Fails on a bad stored turn number.
    pub fn read_open_turn(&self, run_id: &RunId) -> rusqlite::Result<Option<SafeInt<1>>> {
        self.reader
            .prepare_cached(&SELECT_OPEN_TURN_SQL)?
            .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
                safe_int_column(row, 0)
            })
            .optional()
    }

    /// The run's current state and version, or `None` for a run the daemon has no row for.
    pub fn read_run(&self, run_id: &RunId) -> rusqlite::Result<Option<RunRead>> {
        self.reader
            .prepare_cached(SELECT_RUN_SQL)?
            .query_row([run_id.text().as_str()], |row| {
                Ok(RunRead {
                    session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                    state: text_column(row, 1, closed_word)?,
                    version: row.get(2)?,
                })
            })
            .optional()
    }

    /// Whether the last readable recovery event still asks the person for a decision.
    pub(crate) fn has_recovery_question(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        read_bound: i64,
    ) -> rusqlite::Result<bool> {
        Ok(self
            .reader
            .prepare_cached(&HAS_RECOVERY_QUESTION)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@run_id": run_id.text().as_str(),
                    "@requested": SessionEventType::AgentRunRecoveryRequested.as_str(),
                    "@resolved": SessionEventType::AgentRunRecoveryResolved.as_str(),
                    "@read_bound": read_bound,
                },
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// The run's session, parent and state, or `None` for a run the daemon has no row for.
    pub fn read_run_parentage(&self, run_id: &RunId) -> rusqlite::Result<Option<RunParentage>> {
        self.reader
            .prepare_cached(SELECT_RUN_PARENTAGE_SQL)?
            .query_row([run_id.text().as_str()], |row| {
                Ok(RunParentage {
                    session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                    parent_run_id: optional_text_column(row, 1, |text| RunId::new(&text))?,
                    state: text_column(row, 2, closed_word)?,
                    reached_by: optional_text_column(row, 3, closed_word)?,
                })
            })
            .optional()
    }

    /// The workspace the run's execution context bound it in, or `None` for a run bound in none: a
    /// chat's run, and one whose setup never bound it.
    pub fn read_run_bound_workspace(
        &self,
        run_id: &RunId,
    ) -> rusqlite::Result<Option<WorkspaceId>> {
        self.reader
            .prepare_cached(SELECT_RUN_BOUND_WORKSPACE_SQL)?
            .query_row([run_id.text().as_str()], |row| {
                text_column(row, 0, |text| WorkspaceId::new(&text))
            })
            .optional()
    }

    /// Whether `run_id`, of `session_id`, ended `failed` at its setup, before its provider started
    /// it, as its own `agent.run.failed` row records.
    pub(crate) fn is_failed_at_setup(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> rusqlite::Result<bool> {
        self.reader
            .prepare_cached(&SELECT_FAILED_AT_SETUP_SQL)?
            .exists(named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
            })
    }

    /// Every run of `session_id`, or of every session when it is `None`, that has not ended,
    /// queued runs included.
    pub fn list_live_runs(&self, session_id: Option<&SessionId>) -> rusqlite::Result<Vec<LiveRun>> {
        SELECT_LIVE_RUNS_SQL.query(self.reader, session_id, |row| {
            Ok(LiveRun {
                run_id: text_column(row, 0, |text| RunId::new(&text))?,
                run: RunRead {
                    session_id: text_column(row, 1, |text| SessionId::new(&text))?,
                    state: text_column(row, 2, closed_word)?,
                    version: row.get(3)?,
                },
                parent_run_id: optional_text_column(row, 4, |text| RunId::new(&text))?,
                reached_by: optional_text_column(row, 5, closed_word)?,
                independent_owner: optional_text_column(row, 6, |text| RunId::new(&text))?,
            })
        })
    }

    /// Every run of `session_id` that has not ended, queued runs included, in the order they were
    /// written, as a resume names them to the provider: each with the run it was started beneath,
    /// its turns started with no end, under the provider's own turn ids and with their starts'
    /// ids, the provider's id of the helper it is, whether a pending stop wins over its resume, and
    /// its state.
    pub fn list_live_run_resumes(
        &self,
        session_id: &SessionId,
    ) -> rusqlite::Result<Vec<LiveRunResume>> {
        let session_text = session_id.text();
        let session = named_params! { "@session_id": session_text.as_str() };
        let mut runs = self
            .reader
            .prepare_cached(&SELECT_LIVE_RUN_SUBAGENTS_SQL)?
            .query_map(session, |row| {
                let run_id = text_column(row, 0, |text| RunId::new(&text))?;
                Ok(LiveRunResume {
                    run_id,
                    independent_owner: optional_text_column(row, 5, |text| RunId::new(&text))?,
                    parent_run_id: optional_text_column(row, 1, |text| RunId::new(&text))?,
                    open_turns: Vec::new(),
                    subagent_id: optional_text_column(row, 2, SubagentId::new)?,
                    role: row.get(6)?,
                    model_id: optional_text_column(row, 4, ProviderToken::new)?,
                    is_stopping: read_is_run_stopping(self.reader, &run_id)?,
                    run_state: text_column(row, 3, closed_word)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let place_of: HashMap<RunId, usize> = runs
            .iter()
            .enumerate()
            .map(|(place, run)| (run.run_id, place))
            .collect();
        let mut statement = self
            .reader
            .prepare_cached(&SELECT_LIVE_RUN_OPEN_TURNS_SQL)?;
        let open_turns = statement.query_map(session, |row| {
            Ok((
                text_column(row, 0, |text| RunId::new(&text))?,
                OpenTurnResume {
                    turn_number: safe_int_column(row, 1)?,
                    provider_turn_id: optional_text_column(row, 2, ProviderTurnId::new)?,
                    started_event_id: text_column(row, 3, FreeFormText::new)?,
                },
            ))
        })?;
        for open_turn in open_turns {
            let (run_id, turn) = open_turn?;
            // A turn of a run that went live after the first statement read the runs is left out.
            if let Some(place) = place_of.get(&run_id) {
                runs[*place].open_turns.push(turn);
            }
        }
        Ok(runs)
    }

    /// Every run of `session_id`, or of every session when it is `None`, that has ended while a
    /// turn of it holds no end, as a restart finds it.
    pub fn list_ended_runs_with_open_turns(
        &self,
        session_id: Option<&SessionId>,
    ) -> rusqlite::Result<Vec<SessionRun>> {
        SELECT_ENDED_RUNS_WITH_OPEN_TURNS_SQL.query(self.reader, session_id, session_run_of_row)
    }

    /// The runs `run_id`'s provider dispatched beneath it as its own subagents, at any depth, that
    /// are live or hold a turn with no end; they share its process. A child reached any other way
    /// is not one.
    pub(crate) fn list_unsettled_provider_subagents(
        &self,
        run_id: &RunId,
    ) -> rusqlite::Result<Vec<RunId>> {
        self.reader
            .prepare_cached(&SELECT_UNSETTLED_PROVIDER_SUBAGENTS_SQL)?
            .query_map(named_params! { "@run_id": run_id.text().as_str() }, |row| {
                text_column(row, 0, |text| RunId::new(&text))
            })?
            .collect()
    }
}

/// The run's current state and version read through `pool`, or `None` for a run the daemon has
/// no row for. Fails as the pool and the read do.
pub async fn read_run_through<Failure>(
    pool: &DatabaseReadPool,
    run_id: RunId,
) -> Result<Option<RunRead>, Failure>
where
    Failure: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(RunStateReader::new(reader).read_run(&run_id)?)
    })
    .await
}

/// Whether `run_id` is a lead run and a newer lead run of its session, a turn its provider
/// started, counts as current, so the session's turn is that run's, read through `pool`. Fails as
/// the pool and the read do.
pub async fn read_turn_taken_through<Failure>(
    pool: &DatabaseReadPool,
    run_id: RunId,
) -> Result<bool, Failure>
where
    Failure: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(QueueItemReader::new(reader).has_newer_current_lead_run(&run_id)?)
    })
    .await
}

/// The runtime binding a run runs under and the provider it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunProvider {
    /// The workflow or bridge run whose process owns this run, absent for the session's.
    pub independent_owner: Option<RunId>,
    /// The binding.
    pub binding_id: RuntimeBindingId,
    /// The provider the binding runs on.
    pub provider: ProviderId,
    /// The payer on the current leg, including any handoff since queue admission.
    pub account: ProviderAccountId,
}

/// The provider `run_id` runs on, read on `reader`, with the binding that names it: its own newest
/// runtime binding, or, for a provider subagent, the nearest parent's whose provider process it
/// runs in; `None` when none of them has a binding. Fails when SQLite refuses the read or a stored
/// id or name does not read as its type.
pub fn read_run_provider(
    reader: &Connection,
    run_id: &RunId,
) -> rusqlite::Result<Option<RunProvider>> {
    reader
        .prepare_cached(&SELECT_RUN_PROVIDER_SQL)?
        .query_row(named_params! { "@run_id": run_id.text().as_str() }, |row| {
            Ok(RunProvider {
                independent_owner: optional_text_column(row, 2, |text| RunId::new(&text))?,
                binding_id: text_column(row, 0, |text| {
                    RuntimeBindingId::new(text).ok_or(StoredBindingIdInvalid)
                })?,
                provider: text_column(row, 1, closed_word::<ProviderId>)?,
                account: text_column(row, 3, closed_word::<ProviderAccountId>)?,
            })
        })
        .optional()
}

/// One live run of a session as its `runs` row and its log answer it: who it was reached from, its
/// state and version, its agent and its newest touch; the agent and the touch are `None` when its
/// `agent.run.queued` is past the read bound or skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionLiveRunRow {
    /// The run.
    pub run_id: RunId,
    /// The run it was reached from; absent on a lead run.
    pub parent_run_id: Option<RunId>,
    /// Its state.
    pub state: RunState,
    /// Its version.
    pub run_version: SafeInt<0>,
    /// The agent its `agent.run.queued` names.
    pub agent_id: Option<AgentId>,
    /// When its newest readable lifecycle event happened.
    pub touched_at: Option<WireInstant>,
    /// Start of the last turn visible within the same read bound.
    pub(crate) turn_started_at: Option<WireInstant>,
    /// When the current pause took effect.
    pub(crate) paused_at: Option<WireInstant>,
}

/// The live runs of `session_id` in the order they were written, read on `reader` with the log
/// read before `read_bound`. Fails when SQLite refuses the read or a stored column does not read
/// as its type.
pub fn read_session_live_runs(
    reader: &Connection,
    session_id: &SessionId,
    read_bound: i64,
) -> rusqlite::Result<Vec<SessionLiveRunRow>> {
    reader
        .prepare_cached(&SELECT_SESSION_LIVE_RUNS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| {
                Ok(SessionLiveRunRow {
                    run_id: text_column(row, 0, |text| RunId::new(&text))?,
                    parent_run_id: optional_text_column(row, 1, |text| RunId::new(&text))?,
                    state: text_column(row, 2, closed_word)?,
                    run_version: safe_int_column(row, 3)?,
                    agent_id: optional_text_column(row, 4, |text| AgentId::new(&text))?,
                    touched_at: optional_text_column(row, 5, WireInstant::try_from)?,
                    turn_started_at: optional_text_column(row, 6, WireInstant::try_from)?,
                    paused_at: optional_text_column(row, 7, WireInstant::try_from)?,
                })
            },
        )?
        .collect()
}

/// The newest turn of this agent available to interrupt, with its current version. A queued
/// run has no turn yet. Fails when the readable run rows or their events cannot be read.
pub fn read_interrupt_target(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: AgentId,
    read_bound: i64,
) -> rusqlite::Result<Option<(RunId, SafeInt<0>)>> {
    Ok(read_session_live_runs(reader, session_id, read_bound)?
        .into_iter()
        .rev()
        .find(|run| run.agent_id == Some(agent_id) && run.state != RunState::Queued)
        .map(|run| (run.run_id, run.run_version)))
}

/// A stored run version as the wire carries it.
pub fn safe_run_version(version: i64) -> SafeInt<0> {
    u64::try_from(version)
        .ok()
        .and_then(SafeInt::new)
        .expect("a run's version counts up from zero within the safe integers")
}

/// The cause on `run_id`'s newest readable `agent.run.failed` in `session_id` while it reads
/// `failed`, read on `reader` up to `read_bound`, none for a run that does not or a failure with no
/// cause. Fails when SQLite refuses the read.
pub fn read_run_failure_cause(
    reader: &Connection,
    session_id: &SessionId,
    run_id: &RunId,
    read_bound: i64,
) -> rusqlite::Result<FailureCauseRead> {
    let stored = reader
        .prepare_cached(&FAILURE_CAUSE_OF_RUN_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@read_bound": read_bound,
            },
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(FailureCauseRead::of(
        run_id.text().as_str(),
        stored.map(|text| serde_json::from_str(&text)),
    ))
}

/// A run's failure cause as read from its stored form: none where none is stored, or where the
/// stored one does not read as a cause, which `is_readable` tells apart.
pub struct FailureCauseRead {
    /// The cause.
    pub cause: Option<RunFailureCause>,
    /// Whether the stored cause read as one, or none was stored.
    pub(crate) is_readable: bool,
}

impl FailureCauseRead {
    /// The read of `run_id`'s stored cause, `parsed` from its stored form, `None` where none is
    /// stored. One that does not read as a cause is logged and read as none, so a bad stored
    /// cause costs only its own run the cause, never a whole read.
    pub(crate) fn of(run_id: &str, parsed: Option<serde_json::Result<RunFailureCause>>) -> Self {
        match parsed {
            None => Self {
                cause: None,
                is_readable: true,
            },
            Some(Ok(cause)) => Self {
                cause: Some(cause),
                is_readable: true,
            },
            Some(Err(error)) => {
                tracing::warn!(
                    run_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a run's stored failure cause does not read as one, so it is read as none"
                );
                Self {
                    cause: None,
                    is_readable: false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::bind_run_to_first_provider;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};

    use super::read_run_provider;
    use crate::questions::schema::schema_parts;

    // Killed by reading the run's own binding alone, which finds none for a subagent, by climbing
    // only one level, or by climbing from a child reached any other way, which runs on a provider
    // process of its own.
    #[test]
    fn a_provider_subagent_runs_on_the_provider_of_the_nearest_parent_with_a_binding() {
        let database = TestDatabase::new(schema_parts());
        let connection = database.opener()().expect("the test creates its database");
        let session_id = test_session_id();
        let new_run = |parent: Option<&RunId>, reached_by: Option<&str>| {
            let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
            connection
                .execute(
                    "INSERT INTO runs (run_id, session_id, parent_run_id, reached_by, state,
                       run_version)
                     VALUES (?1, ?2, ?3, ?4, 'running', 1)",
                    params![
                        run_id.text().as_str(),
                        session_id.text().as_str(),
                        parent.map(|parent| parent.text().as_str().to_owned()),
                        reached_by
                    ],
                )
                .expect("the test writes the run");
            run_id
        };
        let lead = new_run(None, None);
        bind_run_to_first_provider(&database, lead);
        let subagent = new_run(Some(&lead), Some("providerSubagent"));
        let nested_subagent = new_run(Some(&subagent), Some("providerSubagent"));
        let bridge_run = new_run(Some(&lead), Some("bridgeRun"));

        assert_eq!(
            read_run_provider(&connection, &nested_subagent)
                .expect("the read runs")
                .map(|bound| bound.provider.as_str().to_owned())
                .as_deref(),
            Some(STAND_IN_PROVIDERS[0].id)
        );
        assert_eq!(
            read_run_provider(&connection, &bridge_run).expect("the read runs"),
            None
        );
    }
}
