//! The restart's read of a session's unfinished runs, which the tick takes back: each run's row,
//! the scope its steps share rebuilt from what its start stored, its pinned version's graph, its
//! steps not yet settled and its workflow events in log order. Before it, what a stop left behind
//! is deleted: the workspace a start bound for a run whose row it never wrote, and every payload
//! a start or a run's turn reserved under its run that no write named; what a run under way holds,
//! one a start or the tick is driving, is left to it, and a leftover that cannot be deleted is
//! recorded as a fault and kept for the next restart.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use jiff::tz::TimeZone;
use rusqlite::{Connection, Row, named_params};
use serde_json::Value;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidText, UuidTextForm};
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowNode, WorkflowNodeId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowStepError;
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{
    WorkflowRunStatus, WorkflowStepStatus, WorkflowWaitCause,
};
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};
use sidekicks_contracts::workflow::run::trigger::{WorkflowRunMode, WorkflowRunTrigger};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::ownership;
use sidekicks_store::events::session::read::{
    SELECTED_COLUMNS, SessionEventReads, SessionLogReadError, readable_event_sql,
};
use sidekicks_workspace::run_setup_gates::execution_root::context::SessionRunBinder;
use sidekicks_workspace::working_folder::{
    ProjectEnvironmentReadError, read_held_chat_folder, read_mount_environment_rows,
};
use tokio_util::sync::CancellationToken;

use super::pins::read_started_pins;
use super::{check_run_graph, hash_pin_data};
use crate::definitions::kept_values::{WorkflowKeptValueError, WorkflowKeptValueStore};
use crate::definitions::stored_document::parse_stored_workflow_body;
use crate::definitions::versions::history::{WorkflowVersions, WorkflowVersionsError};
use crate::engine::event_record::{EngineFault, EngineRecorder};
use crate::engine::partial_run::covered_mask;
use crate::engine::payload_reservations::{LEFT_PAYLOADS_SQL, forget_payloads};
use crate::engine::ports::{PortError, StepPayloadArtifacts};
use crate::engine::results::run_posts_results;
use crate::engine::tick::run_status::RunPersonWait;
use crate::engine::tick::{RunGraph, RunScope};
use crate::engine::under_way::RunsUnderWay;
use crate::engine::waits::step_key;
use crate::kinds::{NodeKindTable, coded_step_error, uncoded_step_error};
use crate::runs::gate_resolution::RunEventKeys;
use crate::runs::record::FIRST_NON_RETRY_MODE_SQL;
use crate::secrets::redaction::RunRedaction;

// The session's unfinished runs, each with the root, mount and project of the context it holds
// where it works in a project's repository, oldest first.
const UNFINISHED_RUNS_SQL: &str = "SELECT run.id, run.workflow_version_id, run.provider,
    run.status, run.mode, run.trigger_json, run.node_run_json, run.retried_run_id,
    run.started_at, run.person_wait_since, run.person_wait_ms, context.execution_root,
    workspace.repo_mount_id, mount.project_id, run.folder_run_id,
    run.sandbox_background_browser,
    CASE WHEN mount.id IS NULL THEN session.place ELSE mount.place END,
    folder_version.definition_id, run.chat_mount_id
  FROM workflow_runs AS run
  JOIN sessions AS session ON session.id = run.session_id
  LEFT JOIN workflow_runs AS owner
    ON owner.id = run.folder_run_id AND owner.session_id = run.session_id
  LEFT JOIN workflow_versions AS folder_version ON folder_version.id = owner.workflow_version_id
  LEFT JOIN run_execution_contexts AS context
    ON context.run_id = run.id AND context.released_at IS NULL
  LEFT JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  LEFT JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
  WHERE run.session_id = ?1 AND run.finished_at IS NULL
  ORDER BY run.started_at, run.id";

// The runs a workspace of the session was bound for that have no row: a start a stop cut between
// its workspace's bind and its run's row.
// The unary `+` keeps the read on the session's index, never a scan of every run's workspace.
const STRANDED_RUN_WORKSPACES_SQL: &str = "SELECT workspace.workflow_run_id
  FROM workspaces AS workspace
  WHERE workspace.session_id = ?1 AND +workspace.workflow_run_id IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM workflow_runs AS run WHERE run.id = workspace.workflow_run_id)";

// A run's steps not settled, and its failed, stopped and canceled ones, which a park keeps for
// its Resume, in execution order.
static KEPT_STEPS_SQL: LazyLock<String> = LazyLock::new(|| {
    let kept = sql_list_of(
        [
            WorkflowStepStatus::Pending,
            WorkflowStepStatus::WaitingMemory,
            WorkflowStepStatus::Running,
            WorkflowStepStatus::Waiting,
            WorkflowStepStatus::Failed,
            WorkflowStepStatus::Stopped,
            WorkflowStepStatus::Canceled,
        ]
        .map(<&'static str>::from),
    );
    format!(
        "SELECT workflow_run_id, node_id, attempt, execution_index, status, wait_cause, wait_id,
    wait_deadline_at, resume_at, input_ref
  FROM workflow_steps WHERE workflow_run_id = ?1 AND status IN ({kept})
  ORDER BY execution_index"
    )
});

// How the first run of a retry's chain of retries that is not a retry was started.
static FIRST_MODE_OF_RUN_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", *FIRST_NON_RETRY_MODE_SQL));

// The readable events of the types a JSON list names that belong to the runs another names, in
// log order, read through the index of each event's workflow run.
static RUN_EVENTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS} FROM session_events AS event
  WHERE event.session_id = @session_id
    AND event.workflow_run_id IN (SELECT value FROM json_each(@run_ids))
    AND event.type IN (SELECT value FROM json_each(@event_types))
    AND {readable}
  ORDER BY event.sequence",
        readable = readable_event_sql("event")
    )
});

/// The events the restart replays: a run's start, decided cancel or failing end, failed park and
/// Resume, and each step's hold, admission, wait, wind-down, retry and settlement.
const REPLAYED_EVENT_TYPES: [SessionEventType; 15] = [
    SessionEventType::WorkflowRunStarted,
    SessionEventType::WorkflowRunCanceling,
    SessionEventType::WorkflowRunFailing,
    SessionEventType::WorkflowRunFailed,
    SessionEventType::WorkflowRunResumed,
    SessionEventType::WorkflowPhaseWaitingOnMemory,
    SessionEventType::WorkflowPhaseAdmitted,
    SessionEventType::WorkflowPhaseSuspended,
    SessionEventType::WorkflowPhaseCanceling,
    SessionEventType::WorkflowPhaseRetried,
    SessionEventType::WorkflowStepCompleted,
    SessionEventType::WorkflowStepFailed,
    SessionEventType::WorkflowStepCanceled,
    SessionEventType::WorkflowStepStopped,
    SessionEventType::WorkflowStepSkipped,
];

/// One unfinished run as the restart read it: the keys its events name, whether a step of it was
/// ever admitted, its person-wait columns, its steps not yet settled, its events in log order,
/// and what it runs on, or why it cannot run again.
pub(crate) struct ReloadedRun {
    /// The session, definition and version its events name.
    pub(crate) keys: RunEventKeys,
    /// The run.
    pub(crate) run_id: WorkflowRunId,
    /// Whether the run has a bound checkout, even if its graph no longer reads.
    pub(crate) is_bound: bool,
    /// Whether its row had left `new`, which the first admission of a step does.
    pub(crate) is_admitted: bool,
    /// Its person-wait columns as its row stores them.
    pub(crate) person_wait: RunPersonWait,
    /// Whether its ending posts its results, as its mode and its chain's first mode decide.
    pub(crate) posts_results: bool,
    /// Its steps not settled, failed or canceled, in execution order.
    pub(crate) steps: Vec<ReloadedStep>,
    /// Its events the restart replays, in log order, each with its sequence and instant.
    pub(crate) events: Vec<ReplayedEvent>,
    /// What the run runs on, or the error its crashed ending carries where its version, its
    /// graph or its pins no longer read.
    pub(crate) drive: Result<ReloadedScope, WorkflowStepError>,
}

/// One event of a reloaded run: its sequence in the session's log, its instant and itself.
pub(crate) struct ReplayedEvent {
    /// Its sequence.
    pub(crate) sequence: SafeInt<0>,
    /// When it happened.
    pub(crate) at: WireInstant,
    /// The event.
    pub(crate) event: SessionEvent,
}

impl ReplayedEvent {
    /// The assignment payload of a completion or a reused skip, in settlement order.
    pub(crate) fn assignments(&self) -> Option<(u64, &WorkflowPayloadRef)> {
        if let SessionEvent::WorkflowStepCompleted(step) = &self.event {
            Some((step.execution_index.get(), step.run_variables_ref.as_ref()?))
        } else if let SessionEvent::WorkflowStepSkipped(step) = &self.event {
            Some((step.execution_index.get(), step.run_variables_ref.as_ref()?))
        } else {
            None
        }
    }
}

/// What a reloaded run runs on: its scope, its pinned version's graph, and for a node run the
/// places it covers and its target's place.
pub(crate) struct ReloadedScope {
    /// What the run's steps share.
    pub(crate) scope: Arc<RunScope>,
    /// The graph of its pinned version.
    pub(crate) graph: Arc<RunGraph>,
    /// The places a node run covers, by place; `None` for a run that covers every place.
    pub(crate) covered: Option<Arc<[bool]>>,
    /// A node run's target's place, whose outputs feed nothing; `None` for any other run.
    pub(crate) sealed: Option<usize>,
    /// Each version a Resume moved the run to, in log order.
    pub(crate) repins: Vec<ReloadedRepin>,
}

/// A version a reloaded run moved to on a Resume, as the restart found its kinds: the version,
/// the workflow's name there, its nodes by id and its run graph.
pub(crate) struct ReloadedRepin {
    /// The version.
    pub(crate) workflow_version_id: WorkflowVersionId,
    /// The workflow's name in it.
    pub(crate) workflow_name: WorkflowName,
    /// Its nodes by id, the trigger included.
    pub(crate) nodes: HashMap<WorkflowNodeId, WorkflowNode>,
    /// Its run graph.
    pub(crate) graph: Arc<RunGraph>,
}

/// A step of a reloaded run not settled, failed or canceled, as its row stores it.
pub(crate) struct ReloadedStep {
    /// The step.
    pub(crate) step: WorkflowStepKey,
    /// Where it stands.
    pub(crate) status: WorkflowStepStatus,
    /// What it waits on, while it is `waiting`.
    pub(crate) wait_cause: Option<WorkflowWaitCause>,
    /// The person wait it waits on, which an answer names.
    pub(crate) wait_id: Option<UuidTextForm>,
    /// When its person wait gives up, where the wait has a deadline.
    pub(crate) wait_deadline_at: Option<WireInstant>,
    /// When it resumes itself from its spent account's wait: the instant, or the stored text
    /// that does not read as one.
    pub(crate) resume_at: Option<Result<WireInstant, UnreadableResume>>,
    /// Its input as its row stores it.
    pub(crate) input_ref: WorkflowPayloadRef,
}

/// A step's stored resume that does not read as an instant.
#[derive(Debug, thiserror::Error)]
#[error("the stored resume {value:?} does not read as an instant")]
pub(crate) struct UnreadableResume {
    /// The stored text.
    pub(crate) value: String,
}

/// Why a session's unfinished runs could not be read back.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunReloadError {
    /// No read connection answered.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A run or step row did not read.
    #[error("a run's rows did not read")]
    Database(#[from] rusqlite::Error),
    /// A run's pinned version has no row.
    #[error(transparent)]
    Version(#[from] WorkflowVersionsError),
    /// The environment rows of a run's project did not read.
    #[error(transparent)]
    ProjectEnvironment(#[from] ProjectEnvironmentReadError),
    /// A workflow's kept values did not read.
    #[error(transparent)]
    KeptValues(#[from] WorkflowKeptValueError),
    /// The session's log did not read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// A stored workflow event did not read as its type.
    #[error(transparent)]
    Event(#[from] SessionEventReadError),
    /// A stored event's instant did not read as one.
    #[error("a stored event's instant does not read as an instant")]
    Instant(#[from] NotAnInstant),
}

/// Reads a session's unfinished runs back for the tick at the restart.
pub(crate) struct RunReloader {
    /// Reattaches the page using the run's recorded sandbox setting.
    pub(crate) browser: Arc<dyn crate::engine::ports::browser::WorkflowBrowser>,
    /// The read pool every read of a reload goes through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The kinds a run's graph is built over.
    pub(crate) kinds: Arc<NodeKindTable>,
    /// The values each workflow keeps, which its runs read.
    pub(crate) kept_values: Arc<WorkflowKeptValueStore>,
    /// The data folder a run's own folder sits in.
    pub(crate) data_folder: RemovalRoot,
    /// The binder that deletes a workspace bound for a run that never got its row.
    pub(crate) binder: Arc<dyn SessionRunBinder>,
    /// The payload store whose payloads a stop left reserved and unnamed are deleted from, and
    /// whose pins stored past the inline cap are read back.
    pub(crate) payloads: Arc<dyn StepPayloadArtifacts>,
    /// The writer the reservation of each payload deleted is deleted through.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The engine's record, which takes each leftover that could not be deleted.
    pub(crate) recorder: Arc<EngineRecorder>,
    /// The runs under way, held by their start or the tick, whose leftovers are left to them.
    pub(crate) runs_under_way: Arc<RunsUnderWay>,
}

/// What stops left in a session: the runs a workspace was bound for that have no row, each
/// payload reserved that no write named, with the run it was reserved under, and those of these
/// runs whose row is unfinished, which the tick takes back.
struct StopLeftovers {
    stranded_runs: Vec<WorkflowRunId>,
    left_payloads: Vec<(ArtifactId, WorkflowRunId)>,
    unfinished_runs: HashSet<WorkflowRunId>,
}

/// One unfinished run's row, as the reload reads it.
struct RunRow {
    sandbox_background_browser: bool,
    run_id: WorkflowRunId,
    workflow_version_id: WorkflowVersionId,
    provider: Option<ProviderId>,
    status: WorkflowRunStatus,
    mode: WorkflowRunMode,
    trigger: WorkflowRunTrigger,
    node_run: Option<WorkflowNodeRun>,
    is_retry: bool,
    started_at: WireInstant,
    person_wait: RunPersonWait,
    execution_root: Option<PathBuf>,
    place: Option<sidekicks_contracts::place::Place>,
    chat_mount_id: Option<RepoMountId>,
    repo_mount_id: Option<RepoMountId>,
    project_id: Option<ProjectId>,
    private_folder: Option<(WorkflowDefinitionId, WorkflowRunId)>,
}

impl RunReloader {
    /// Sessions holding a live run or something its start or a turn left uncommitted.
    pub(crate) async fn sessions_with_work(&self) -> Result<Vec<SessionId>, RunReloadError> {
        self.pool
            .read(ReadLength::Long, |connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT session_id FROM workflow_runs WHERE finished_at IS NULL
                 UNION SELECT session_id FROM workflow_payload_reservations
                 UNION SELECT session_id FROM workspaces
                 WHERE workflow_run_id IS NOT NULL AND NOT EXISTS (
                     SELECT 1 FROM workflow_runs AS run WHERE run.id = workspaces.workflow_run_id
                 )",
                )?;
                Ok::<_, RunReloadError>(
                    statement
                        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
                        .collect::<Result<_, _>>()?,
                )
            })
            .await
    }

    /// The unfinished runs of `session_id`, oldest first, each with its scope rebuilt from its
    /// row and its start event, or the error its crashed ending stores, once what a stop cut
    /// short left is deleted, a leftover that will not delete recorded on the engine's record and
    /// kept. A start or a turn of the session may run alongside: what its run holds is left to it,
    /// since the run is under way until its start returns and then until the tick ends it. Fails as
    /// [`RunReloadError`] when a read of the session's rows, kept values or log fails.
    pub(crate) async fn reload_session(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<ReloadedRun>, RunReloadError> {
        let Some(_hold) = ownership::admit::<RunReloadError>(&self.pool, session_id).await? else {
            return Ok(Vec::new());
        };
        self.delete_stop_leftovers(session_id).await?;
        let kinds = Arc::clone(&self.kinds);
        let browser = Arc::clone(&self.browser);
        let data_folder = self.data_folder.clone();
        let mut runs = self
            .pool
            .read(ReadLength::Long, move |connection| {
                read_session_runs(
                    connection,
                    session_id,
                    &kinds,
                    &data_folder,
                    browser.as_ref(),
                )
            })
            .await?;
        for (run, stored_pins) in &mut runs {
            let Ok(reloaded) = &mut run.drive else {
                continue;
            };
            if let Some(pin_data_ref) = stored_pins.take() {
                let pins = read_started_pins(&*self.payloads, (None, Some(pin_data_ref)))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|pin_data| {
                        hash_pin_data(pin_data, &reloaded.graph).map_err(|error| error.to_string())
                    });
                match pins {
                    Ok(pins) => {
                        Arc::get_mut(&mut reloaded.scope)
                            .expect("a scope just read is unshared")
                            .pins = pins;
                    }
                    Err(error) => {
                        run.drive = Err(uncoded_step_error(error));
                        continue;
                    }
                }
            }
            let Ok(reloaded) = &mut run.drive else {
                continue;
            };
            let kept_values = self.kept_values.read(run.keys.definition_id).await?;
            let scope = Arc::get_mut(&mut reloaded.scope).expect("a scope just read is unshared");
            scope.kept_values = Arc::from(kept_values);
        }
        Ok(runs.into_iter().map(|(run, _)| run).collect())
    }

    // Deletes each workspace bound for a run of the session that has no row, then each payload
    // reserved in the session that no write named: a start's trigger input, pins or copy of
    // another session's payload stored before a stop cut its run's row, a turn's input, output,
    // log, run variables or kept value stored before a stop cut the turn's write, or one a cleanup
    // could not delete. The write that names a reserved payload deletes its reservation in the
    // same transaction, so no committed row names a reserved one. Each reservation is made while
    // its run is under way, and a run stays under way past its last write, so a leftover is
    // deleted only where both reads, one on each side of the check of the runs under way, hold it
    // and its run is not under way: a run that stops being under way after the first read has
    // cleared or taken over what it held by the second. One that will not delete is recorded as a
    // fault under its run, and its workspace or reservation kept for the next restart.
    async fn delete_stop_leftovers(&self, session_id: SessionId) -> Result<(), RunReloadError> {
        let mut leftovers = self.read_stop_leftovers(session_id).await?;
        let runs = &self.runs_under_way;
        leftovers
            .stranded_runs
            .retain(|run_id| !runs.is_under_way(*run_id));
        leftovers
            .left_payloads
            .retain(|(_, run_id)| !runs.is_under_way(*run_id));
        if leftovers.stranded_runs.is_empty() && leftovers.left_payloads.is_empty() {
            return Ok(());
        }
        let still_left = self.read_stop_leftovers(session_id).await?;
        let still_stranded = still_left.stranded_runs.into_iter().collect::<HashSet<_>>();
        let still_recorded = still_left.left_payloads.into_iter().collect::<HashSet<_>>();
        // A run's workspace and payloads that will not delete share the run's one sequence, which
        // the take-back of a run with an unfinished row carries on.
        let mut faults = self.recorder.ended_run_faults();
        for workflow_run_id in leftovers.stranded_runs {
            if !still_stranded.contains(&workflow_run_id) {
                continue;
            }
            if let Err(error) = self.binder.discard_project_run(workflow_run_id).await {
                faults
                    .fault(workflow_run_id, EngineFault::StopLeftoverKept, &error)
                    .await;
            }
        }
        for left in leftovers.left_payloads {
            if !still_recorded.contains(&left) {
                continue;
            }
            let (artifact_id, workflow_run_id) = left;
            let deleted = match self
                .payloads
                .delete(&artifact_id, Some(workflow_run_id))
                .await
            {
                Ok(()) => forget_payloads(&self.writer, &[artifact_id])
                    .await
                    .map_err(|error| Box::new(error) as PortError),
                Err(error) => Err(error),
            };
            let Err(error) = deleted else {
                continue;
            };
            if still_left.unfinished_runs.contains(&workflow_run_id) {
                self.recorder
                    .for_run(workflow_run_id, Arc::new(RunRedaction::new(&[])))
                    .fault(None, EngineFault::StopLeftoverKept, &*error)
                    .await;
            } else {
                faults
                    .fault(workflow_run_id, EngineFault::StopLeftoverKept, &*error)
                    .await;
            }
        }
        Ok(())
    }

    // The runs of `session_id` a workspace was bound for that have no row, the payloads reserved
    // in it that no write named, and the runs among theirs whose row is unfinished.
    async fn read_stop_leftovers(
        &self,
        session_id: SessionId,
    ) -> Result<StopLeftovers, RunReloadError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut left_payloads = Vec::new();
                let mut unfinished_runs = HashSet::new();
                let mut statement = connection.prepare_cached(LEFT_PAYLOADS_SQL)?;
                let mut rows = statement.query([session_id.text().as_str()])?;
                while let Some(row) = rows.next()? {
                    let run_id = text_column(row, 1, |text| WorkflowRunId::new(&text))?;
                    left_payloads
                        .push((text_column(row, 0, |text| ArtifactId::new(&text))?, run_id));
                    if row.get::<_, bool>(2)? {
                        unfinished_runs.insert(run_id);
                    }
                }
                Ok::<_, RunReloadError>(StopLeftovers {
                    stranded_runs: read_run_ids(
                        connection,
                        STRANDED_RUN_WORKSPACES_SQL,
                        session_id,
                    )?,
                    left_payloads,
                    unfinished_runs,
                })
            })
            .await
    }
}

// The run ids `sql`, binding `session_id` first, selects on `connection`.
fn read_run_ids(
    connection: &Connection,
    sql: &str,
    session_id: SessionId,
) -> Result<Vec<WorkflowRunId>, RunReloadError> {
    Ok(connection
        .prepare_cached(sql)?
        .query_map([session_id.text().as_str()], |row| {
            text_column(row, 0, |text| WorkflowRunId::new(&text))
        })?
        .collect::<Result<_, _>>()?)
}

/// The unfinished runs of `session_id` read on `connection`, their scopes built over `kinds`, a
/// run with no folder of its own named under `data_folder`; kept values are left for the caller.
// Each run beside the pins its started event stored past the inline cap, which the caller reads.
fn read_session_runs(
    connection: &Connection,
    session_id: SessionId,
    kinds: &NodeKindTable,
    data_folder: &RemovalRoot,
    browser: &dyn crate::engine::ports::browser::WorkflowBrowser,
) -> Result<Vec<(ReloadedRun, Option<WorkflowPayloadRef>)>, RunReloadError> {
    let rows = connection
        .prepare_cached(UNFINISHED_RUNS_SQL)?
        .query_map([session_id.text().as_str()], run_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let run_ids = rows.iter().map(|row| row.run_id).collect::<Vec<_>>();
    let mut events = read_run_events(connection, &session_id, &run_ids)?;
    let mut runs = Vec::with_capacity(rows.len());
    for row in rows {
        let steps = connection
            .prepare_cached(KEPT_STEPS_SQL.as_str())?
            .query_map([row.run_id.text().as_str()], reloaded_step)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let run_events = events.remove(&row.run_id).unwrap_or_default();
        // The walk is replayed from the version the run started on; each re-pin moves it on.
        let started_version = run_events
            .iter()
            .find_map(|replayed| {
                if let SessionEvent::WorkflowRunStarted(started) = &replayed.event {
                    Some(started.workflow_version_id)
                } else {
                    None
                }
            })
            .unwrap_or(row.workflow_version_id);
        let version = WorkflowVersions::new(connection).read_version(started_version)?;
        let keys = RunEventKeys {
            session_id,
            definition_id: version.definition_id,
            workflow_version_id: row.workflow_version_id,
        };
        // The run gives the pins it started on, whatever its workflow pins now.
        let (pin_data, pin_data_ref) = run_events
            .iter()
            .find_map(|replayed| {
                if let SessionEvent::WorkflowRunStarted(started) = &replayed.event {
                    Some((started.pin_data.clone(), started.pin_data_ref.clone()))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let retried_mode = if row.is_retry {
            connection
                .prepare_cached(FIRST_MODE_OF_RUN_SQL.as_str())?
                .query_row(
                    named_params! { "@run_id": row.run_id.text().as_str() },
                    |first| optional_text_column(first, 0, closed_word),
                )?
        } else {
            None
        };
        let environment_rows = match row.repo_mount_id {
            Some(repo_mount_id) => read_mount_environment_rows(connection, repo_mount_id)?,
            None => Vec::new(),
        };
        let works_in_repository = row.execution_root.is_some();
        let has_provider = row.provider.is_some();
        let version_graph =
            |body: &str| run_version_graph(kinds, body, works_in_repository, has_provider);
        let mut repins = Vec::new();
        for replayed in &run_events {
            let SessionEvent::WorkflowRunResumed(resumed) = &replayed.event else {
                continue;
            };
            let Some(joined) = resumed.repinned_to_workflow_version_id else {
                continue;
            };
            let target = WorkflowVersions::new(connection).read_version(joined)?;
            repins.push(version_graph(&target.definition_body).map(
                |(workflow_name, nodes, graph)| ReloadedRepin {
                    workflow_version_id: joined,
                    workflow_name,
                    nodes,
                    graph: Arc::new(graph),
                },
            ));
        }
        let built = version_graph(&version.definition_body).and_then(|built| {
            let repins = repins.into_iter().collect::<Result<Vec<_>, _>>()?;
            if let Some(node_run) = &row.node_run
                && !built.2.is_on_main_flow(&node_run.node_id)
            {
                return Err(Box::new(uncoded_step_error(format!(
                    "The workflow cannot reach the run's target {}.",
                    node_run.node_id.as_str()
                ))));
            }
            match hash_pin_data(pin_data.unwrap_or_default(), &built.2) {
                Ok(pins) => Ok((built, pins, repins)),
                Err(error) => Err(Box::new(uncoded_step_error(error.to_string()))),
            }
        });
        let chat = row
            .chat_mount_id
            .map(|mount| read_held_chat_folder(connection, &session_id, mount))
            .transpose()?;
        let drive = built.map(|((workflow_name, nodes, graph), pins, repins)| {
            let sealed = row
                .node_run
                .as_ref()
                .map(|node_run| graph.place(&node_run.node_id));
            let covered = sealed.map(|place| covered_mask(&graph, Some(place)));
            let root = row
                .execution_root
                .as_ref()
                .or_else(|| chat.as_ref()?.working_folder.as_ref());
            let private_folder = row.private_folder.or_else(|| {
                root.is_none()
                    .then_some((version.definition_id, row.run_id))
            });
            let working_folder = match private_folder {
                Some((definition, owner)) => {
                    workflow_run_folder(data_folder.path(), &definition, &owner)
                }
                None => root
                    .expect("a run without a private folder has a checkout or chat folder")
                    .clone(),
            };
            let node_params = nodes
                .iter()
                .map(|(node_id, node)| (node_id.clone(), node.params.clone()))
                .collect();
            let scope = RunScope {
                page: browser.page(session_id, row.run_id, row.sandbox_background_browser),
                session_id,
                run_id: row.run_id,
                workflow_id: version.definition_id,
                workflow_version_id: started_version,
                workflow_name,
                mode: row.mode,
                retried_mode,
                trigger: row.trigger.clone(),
                nodes,
                tools: Arc::clone(&graph.tools),
                node_params: Arc::new(node_params),
                pins,
                run_started_at: row
                    .started_at
                    .timestamp()
                    .expect("a stored start reads as a timestamp"),
                time_zone: TimeZone::system(),
                environment_rows: Arc::from(environment_rows.clone()),
                kept_values: Arc::new([]),
                project: row.project_id,
                working_folder,
                place: row.place.clone(),
                guest_folder: private_folder.map(|(definition, owner)| {
                    crate::wsl::GuestRunFolder::new(data_folder.clone(), definition, owner)
                }),
                is_bound: row.execution_root.is_some(),
                provider: row.provider.clone(),
                redaction: Arc::new(RunRedaction::new(&[])),
                cancel: CancellationToken::new(),
            };
            ReloadedScope {
                scope: Arc::new(scope),
                graph: Arc::new(graph),
                covered,
                sealed,
                repins,
            }
        });
        let drive = drive.map_err(|error| *error);
        runs.push((
            ReloadedRun {
                keys,
                run_id: row.run_id,
                is_bound: row.execution_root.is_some(),
                is_admitted: row.status != WorkflowRunStatus::New,
                person_wait: row.person_wait,
                posts_results: run_posts_results(row.mode, retried_mode),
                steps,
                events: run_events,
                drive,
            },
            pin_data_ref,
        ));
    }
    Ok(runs)
}

/// The name, nodes and run graph of the version whose stored body is `body`, checked over `kinds`
/// as a start checks it; the error a crashed ending stores where it no longer reads or checks,
/// boxed for its size.
fn run_version_graph(
    kinds: &NodeKindTable,
    body: &str,
    works_in_repository: bool,
    has_provider: bool,
) -> Result<
    (
        WorkflowName,
        HashMap<WorkflowNodeId, WorkflowNode>,
        RunGraph,
    ),
    Box<WorkflowStepError>,
> {
    let body = parse_stored_workflow_body(body)
        .map_err(|error| Box::new(uncoded_step_error(error.to_string())))?;
    let (nodes, graph) = check_run_graph(kinds, &body, works_in_repository, has_provider)
        .map_err(|refusal| Box::new(refused_error(&refusal)))?;
    Ok((body.name, nodes, graph))
}

/// The run row the columns of [`UNFINISHED_RUNS_SQL`] read.
fn run_row(row: &Row<'_>) -> rusqlite::Result<RunRow> {
    let person_wait_ms: i64 = row.get(10)?;
    Ok(RunRow {
        sandbox_background_browser: row.get(15)?,
        run_id: text_column(row, 0, |text| WorkflowRunId::new(&text))?,
        workflow_version_id: text_column(row, 1, |text| WorkflowVersionId::new(&text))?,
        provider: optional_text_column(row, 2, closed_word)?,
        status: text_column(row, 3, closed_word)?,
        mode: text_column(row, 4, closed_word)?,
        trigger: text_column(row, 5, |text| serde_json::from_str(&text))?,
        node_run: optional_text_column(row, 6, |text| serde_json::from_str(&text))?,
        is_retry: row.get::<_, Option<String>>(7)?.is_some(),
        started_at: text_column(row, 8, WireInstant::try_from)?,
        person_wait: RunPersonWait {
            since: optional_text_column(row, 9, WireInstant::try_from)?,
            total_ms: u64::try_from(person_wait_ms).unwrap_or(0),
        },
        execution_root: row.get::<_, Option<String>>(11)?.map(PathBuf::from),
        repo_mount_id: optional_text_column(row, 12, |text| RepoMountId::new(&text))?,
        project_id: optional_text_column(row, 13, |text| ProjectId::new(&text))?,
        private_folder: optional_text_column(row, 14, |text| WorkflowRunId::new(&text))?
            .map(|owner| {
                text_column(row, 17, |text| WorkflowDefinitionId::new(&text))
                    .map(|definition| (definition, owner))
            })
            .transpose()?,
        place: place_column(row, 16)?,
        chat_mount_id: optional_text_column(row, 18, |text| RepoMountId::new(&text))?,
    })
}

/// The step row the columns of [`KEPT_STEPS_SQL`] read, its resume kept as stored where it
/// does not read as an instant.
fn reloaded_step(row: &Row<'_>) -> rusqlite::Result<ReloadedStep> {
    let resume_at = row.get::<_, Option<String>>(8)?.map(|value| {
        WireInstant::try_from(value.clone()).map_err(|_unread| UnreadableResume { value })
    });
    Ok(ReloadedStep {
        step: step_key(row)?,
        status: text_column(row, 4, closed_word)?,
        wait_cause: optional_text_column(row, 5, closed_word)?,
        wait_id: optional_text_column(row, 6, |text| UuidTextForm::new(&text))?,
        wait_deadline_at: optional_text_column(row, 7, WireInstant::try_from)?,
        resume_at,
        input_ref: text_column(row, 9, |text| serde_json::from_str(&text))?,
    })
}

/// The events of `run_ids`, runs of `session_id`, the restart replays, by run, each run's in log
/// order, read by the run each belongs to.
pub(crate) fn read_run_events(
    connection: &Connection,
    session_id: &SessionId,
    run_ids: &[WorkflowRunId],
) -> Result<HashMap<WorkflowRunId, Vec<ReplayedEvent>>, RunReloadError> {
    let event_types = REPLAYED_EVENT_TYPES.map(SessionEventType::as_str);
    let run_ids = run_ids.iter().map(WorkflowRunId::text).collect::<Vec<_>>();
    let reads = SessionEventReads::new(connection, |_: &SessionId| None);
    let envelopes = reads.read_envelopes(
        &RUN_EVENTS_SQL,
        named_params! {
            "@session_id": session_id.text().as_str(),
            "@run_ids": serde_json::to_string(
                &run_ids.iter().map(UuidText::as_str).collect::<Vec<_>>()
            )
            .expect("a list of strings serializes"),
            "@event_types": serde_json::to_string(&event_types)
                .expect("a list of strings serializes"),
            "@read_bound": reads.read_bound(session_id, None),
        },
    )?;
    let mut by_run: HashMap<WorkflowRunId, Vec<ReplayedEvent>> = HashMap::new();
    for envelope in &envelopes {
        let event = SessionEvent::from_envelope(envelope)?;
        let run_id = event
            .workflow_run_id()
            .expect("the read takes only events a workflow run writes");
        let at = WireInstant::try_from(envelope.occurred_at.as_str().to_owned())?;
        by_run.entry(run_id).or_default().push(ReplayedEvent {
            sequence: envelope.sequence,
            at,
            event,
        });
    }
    Ok(by_run)
}

/// The error a run's crashed ending stores for `refusal`, the graph check's refusal of its version
/// as the restart found the kinds.
fn refused_error(refusal: &DomainError) -> WorkflowStepError {
    let details = refusal
        .detail
        .as_deref()
        .cloned()
        .map_or_else(|| Value::Object(serde_json::Map::new()), Value::Object);
    coded_step_error(refusal.code, refusal.message.clone(), details, None)
}
