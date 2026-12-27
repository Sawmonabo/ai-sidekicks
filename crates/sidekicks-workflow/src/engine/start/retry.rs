//! A retry from a named step: a new run of its source run's pinned version, in the session that
//! run lives in and where it worked, whose steps outside the named node and what that node feeds
//! reuse the source run's, so only the failed step and what follows it run again.

use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension, named_params};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::definition::document::{WorkflowNodeId, WorkflowVersionId};
use sidekicks_contracts::workflow::definition::item::WorkflowPinnedItem;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunStillRunningDetails, WorkflowRunStillRunningReason,
};
use sidekicks_contracts::workflow::run::events::WorkflowRunStartedPayload;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{
    GOING_RUN_STATUSES, WorkflowRunStatus, WorkflowStepStatus,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowRunTrigger, WorkflowStartedBy,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_held_chat_folder};

use super::pins::read_started_pins;
use super::{
    StartedNodeRun, StartedRun, WorkflowRunStart, WorkflowRunStartError, WorkflowRunStarter,
    WorkflowStartArrival, WorkflowStartOutcome, hash_pin_data,
};
use crate::engine::partial_run::plan_retry;
use crate::not_found::WorkflowNotFound;
use crate::runs::record::{FIRST_NON_RETRY_MODE_SQL, run_start_sql};
use crate::runs::step_payload::read_step_payload;

// The source run's version, session, status and trigger, how the first run of its retries that is
// not a retry was started, followed through each retry's retried run, the project of the
// workspace of its own it worked in, if any, and the pins its start event stores, inline or as a
// stored payload, read through the index of each event's workflow run.
static SOURCE_RUN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run.workflow_version_id, run.session_id, run.status, run.trigger_json,
    {first_mode},
    (SELECT mount.project_id FROM workspaces AS workspace
       JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
      WHERE workspace.workflow_run_id = run.id),
    {pins}, {reference},
    run.folder_run_id IS NOT NULL, run.chat_mount_id
  FROM workflow_runs AS run
  WHERE run.id = @run_id",
        first_mode = FIRST_NON_RETRY_MODE_SQL.as_str(),
        pins = run_start_sql(
            "json_extract(event.payload, '$.pinData')",
            "run.session_id",
            "run.id"
        ),
        reference = run_start_sql(
            "json_extract(event.payload, '$.pinDataRef')",
            "run.session_id",
            "run.id"
        ),
    )
});

static SOURCE_START_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", run_start_sql("event.payload", "?1", "?2")));

// The status of a node's latest step in a run: its last execution, then its last attempt.
const LATEST_STEP_STATUS_SQL: &str = "SELECT status FROM workflow_steps
  WHERE workflow_run_id = @run_id AND node_id = @node_id AND is_active
  ORDER BY execution_index DESC, attempt DESC LIMIT 1";

// The input a node's first step in a run started on.
const FIRST_STEP_INPUT_SQL: &str = "SELECT input_ref FROM workflow_steps
  WHERE workflow_run_id = @run_id AND node_id = @node_id AND is_active
  ORDER BY execution_index, attempt LIMIT 1";

/// A retry from a named step: the run it retries, the node whose failed step runs again, and who
/// asked for it.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowRunRetry {
    /// The command the retry answers, absent on a start made without a client.
    pub(in crate::engine) receipt: Option<super::RunReceipt>,
    /// The run retried.
    pub source_run_id: WorkflowRunId,
    /// The node whose latest step in the source run failed, which runs again with what it feeds.
    pub from_node_id: WorkflowNodeId,
    /// Who asked for the retry.
    pub started_by: WorkflowStartedBy,
}

/// The run a retry's write retries: its id, and how the first run of its retries that is not a
/// retry was started (`None` where that run is gone).
pub(super) struct RetriedRun {
    /// The run retried.
    pub(super) workflow_run_id: WorkflowRunId,
    /// How the first run of its retries that is not a retry was started.
    pub(super) first_mode: Option<WorkflowRunMode>,
}

// Why a pooled read of a retry's source run failed: the pool, or the read itself.
#[derive(Debug, thiserror::Error)]
enum RetryReadError {
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

// What a retry reads of its source run before anything is made.
struct SourceRun {
    workflow_version_id: WorkflowVersionId,
    session_id: SessionId,
    status: WorkflowRunStatus,
    trigger: WorkflowRunTrigger,
    first_mode: Option<WorkflowRunMode>,
    project_id: Option<ProjectId>,
    pin_data: Option<Record<String, Vec<WorkflowPinnedItem>>>,
    pin_data_ref: Option<WorkflowPayloadRef>,
    latest_step_status: Option<WorkflowStepStatus>,
    own_folder: bool,
    chat_folder: Option<SessionWorkingFolder>,
}

impl WorkflowRunStarter {
    /// Starts a whole run with the original run's input, mode, version and session. A partial
    /// run that reused the trigger carries its input on the replayed step instead.
    pub(in crate::engine) async fn rerun(
        &self,
        workflow_run_id: WorkflowRunId,
        started_by: WorkflowStartedBy,
        mut receipt: super::RunReceipt,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let (source, started) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let source = read_source_run(connection, workflow_run_id, None)
                    .map_err(WorkflowRunStartError::SourceRun)?
                    .ok_or_else(|| DomainError::from(WorkflowNotFound::Run { workflow_run_id }))?;
                let started: WorkflowRunStartedPayload = connection
                    .prepare_cached(SOURCE_START_SQL.as_str())?
                    .query_row(
                        [
                            source.session_id.text().as_str(),
                            workflow_run_id.text().as_str(),
                        ],
                        |row| text_column(row, 0, |json| serde_json::from_str(&json)),
                    )?;
                Ok::<_, WorkflowRunStartError>((source, started))
            })
            .await?;
        let input_ref = started.input_ref.or_else(|| {
            started
                .reused_steps
                .into_iter()
                .find(|step| step.node_id == started.trigger.node_id)
                .map(|step| step.input_ref)
        });
        let input = match input_ref {
            Some(reference) => read_step_payload(&*self.payloads, &reference)
                .await
                .map_err(WorkflowRunStartError::ReusedOutput)?,
            None => Vec::new(),
        };
        receipt.own_folder = source.own_folder;
        let start = WorkflowRunStart {
            receipt: Some(receipt),
            workflow_version_id: source.workflow_version_id,
            session_id: source.session_id,
            project_id: source.project_id,
            mode: started.mode,
            trigger_kind: source.trigger.kind,
            arrival: WorkflowStartArrival::Person,
            started_by,
            parent_step: None,
            chain: WorkflowRunChainPlace::Starts {},
            input: Some(input),
        };
        let checked = self
            .check(&start, None, start.mode, source.chat_folder)
            .await?;
        let retried = (start.mode == WorkflowRunMode::Retry).then_some(RetriedRun {
            workflow_run_id,
            first_mode: source.first_mode,
        });
        self.start_checked(start, checked, retried.as_ref(), (None, None), None)
            .await
    }

    /// Retries `retry`: a new run in `retry` mode of the source run's pinned version, in its
    /// session, its project's workspace or the project's folder it worked in, recording the source
    /// run as the run it retries, and honoring the pins the source run's start event stores.
    /// Every node outside the named node and what it feeds whose steps in the source run settled
    /// is replayed from them, recorded as reused and never run again, its trigger's step among
    /// them, which then gets no row of its own, as is each pass of a loop holding the named node
    /// before the pass it failed in. Refuses, with nothing made,
    /// `workflow.run.notFound` for a source run no row answers to, `workflow.run.stillRunning`
    /// (`sourceRunning`) while it is new, running or waiting, `workflow.step.notFound` for a node
    /// it holds no step of and `workflow.invalidTransition` for a node whose latest step did not
    /// fail, then as a start does; fails as a start does, and with
    /// [`WorkflowRunStartError::SourceRun`], [`WorkflowRunStartError::SourcePins`] or
    /// [`WorkflowRunStartError::ReusedOutput`] when the source run, its stored pins or a reused
    /// output does not read.
    pub(crate) async fn retry(
        &self,
        retry: WorkflowRunRetry,
    ) -> Result<StartedRun, WorkflowRunStartError> {
        let WorkflowRunRetry {
            source_run_id,
            mut receipt,
            from_node_id,
            started_by,
        } = retry;
        let node_id = from_node_id.clone();
        let source = self
            .pool
            .read(ReadLength::Short, move |connection| {
                read_source_run(connection, source_run_id, Some(&node_id))
                    .map_err(WorkflowRunStartError::SourceRun)
            })
            .await?;
        let mut source = refuse_unretriable(source_run_id, &from_node_id, source)?;
        if let Some(command) = &mut receipt {
            command.own_folder = source.own_folder;
        }
        let start = WorkflowRunStart {
            receipt,
            workflow_version_id: source.workflow_version_id,
            session_id: source.session_id,
            project_id: source.project_id,
            mode: WorkflowRunMode::Retry,
            trigger_kind: source.trigger.kind,
            arrival: WorkflowStartArrival::Person,
            started_by,
            parent_step: None,
            chain: WorkflowRunChainPlace::Starts {},
            input: None,
        };
        // A retry honors the pins its source run's start event stores, whatever its workflow pins
        // now, as the reload of a run does.
        let mut checked = self
            .check(
                &start,
                None,
                WorkflowRunMode::Retry,
                source.chat_folder.take(),
            )
            .await?;
        let pin_data = read_started_pins(
            &*self.payloads,
            (source.pin_data.take(), source.pin_data_ref.take()),
        )
        .await
        .map_err(WorkflowRunStartError::SourcePins)?;
        checked.pins = hash_pin_data(pin_data, &checked.graph)?;
        let graph = Arc::clone(&checked.graph);
        let trigger_id = checked.trigger_node.node_id.clone();
        let (plan, trigger_input) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let plan = plan_retry(connection, &graph, source_run_id, &from_node_id)?;
                let trigger_input = if plan.executed.contains(&trigger_id) {
                    Some(read_first_step_input(
                        connection,
                        source_run_id,
                        &trigger_id,
                    )?)
                } else {
                    None
                };
                Ok::<_, RetryReadError>((plan, trigger_input))
            })
            .await
            .map_err(|error| match error {
                RetryReadError::Pool(error) => WorkflowRunStartError::Pool(error),
                RetryReadError::Database(error) => WorkflowRunStartError::SourceRun(error),
            })?;
        // The trigger runs again on the items its source run's step started on; a reused one
        // gets no row.
        if let Some(trigger_input) = trigger_input {
            checked.start_items = Some(
                read_step_payload(&*self.payloads, &trigger_input)
                    .await
                    .map_err(WorkflowRunStartError::ReusedOutput)?,
            );
        }
        let node_run = StartedNodeRun::from_plan(&checked.graph, plan, &*self.payloads)
            .await
            .map_err(WorkflowRunStartError::ReusedOutput)?;
        let retried = RetriedRun {
            workflow_run_id: source_run_id,
            first_mode: source.first_mode,
        };
        let outcome = self
            .start_checked(start, checked, Some(&retried), (None, Some(node_run)), None)
            .await?;
        let run = match outcome {
            WorkflowStartOutcome::Started(run) => Some(run),
            WorkflowStartOutcome::HeldOnChain { .. } => None,
        }
        .expect("a retry starts a chain of its own, which never holds it");
        Ok(run)
    }
}

// The source run `run_id` as a retry reads it, with the status of node `node_id`'s latest step in
// it; `None` where no run has the id.
fn read_source_run(
    connection: &Connection,
    run_id: WorkflowRunId,
    node_id: Option<&WorkflowNodeId>,
) -> rusqlite::Result<Option<SourceRun>> {
    let run_text = run_id.text();
    let source = connection
        .prepare_cached(SOURCE_RUN_SQL.as_str())?
        .query_map(named_params! { "@run_id": run_text.as_str() }, |row| {
            let session_id = text_column(row, 1, |text| SessionId::new(&text))?;
            let chat_folder = optional_text_column(row, 9, |text| RepoMountId::new(&text))?
                .map(|mount| read_held_chat_folder(connection, &session_id, mount))
                .transpose()?;
            Ok(SourceRun {
                workflow_version_id: text_column(row, 0, |text| WorkflowVersionId::new(&text))?,
                session_id,
                chat_folder,
                status: text_column(row, 2, closed_word)?,
                trigger: text_column(row, 3, |text| serde_json::from_str(&text))?,
                first_mode: optional_text_column(row, 4, closed_word)?,
                project_id: optional_text_column(row, 5, |text| ProjectId::new(&text))?,
                pin_data: optional_text_column(row, 6, |text| serde_json::from_str(&text))?,
                pin_data_ref: optional_text_column(row, 7, |text| serde_json::from_str(&text))?,
                latest_step_status: None,
                own_folder: row.get(8)?,
            })
        })?
        .next()
        .transpose()?;
    let Some(mut source) = source else {
        return Ok(None);
    };
    let Some(node_id) = node_id else {
        return Ok(Some(source));
    };
    source.latest_step_status = connection
        .prepare_cached(LATEST_STEP_STATUS_SQL)?
        .query_row(
            named_params! { "@run_id": run_text.as_str(), "@node_id": node_id.as_str() },
            |row| text_column(row, 0, closed_word),
        )
        .optional()?;
    Ok(Some(source))
}

// The input node `node_id`'s first step in run `run_id` started on.
fn read_first_step_input(
    connection: &Connection,
    run_id: WorkflowRunId,
    node_id: &WorkflowNodeId,
) -> rusqlite::Result<WorkflowPayloadRef> {
    connection.prepare_cached(FIRST_STEP_INPUT_SQL)?.query_row(
        named_params! { "@run_id": run_id.text().as_str(), "@node_id": node_id.as_str() },
        |row| text_column(row, 0, |text| serde_json::from_str(&text)),
    )
}

// The source run, unless a retry of node `node_id` from run `run_id` is refused: no such run,
// a run still going, no step of the node, or a node whose latest step neither failed nor
// stopped, in that order.
fn refuse_unretriable(
    run_id: WorkflowRunId,
    node_id: &WorkflowNodeId,
    source: Option<SourceRun>,
) -> Result<SourceRun, DomainError> {
    let Some(source) = source else {
        return Err(WorkflowNotFound::Run {
            workflow_run_id: run_id,
        }
        .into());
    };
    if GOING_RUN_STATUSES.contains(&source.status) {
        return Err(DomainError::new(
            format!("Workflow run {run_id} is still going: a step is retried once it stops."),
            RefusalCode::WorkflowRunStillRunning,
        )
        .with_detail(WorkflowRunStillRunningDetails {
            reason: WorkflowRunStillRunningReason::SourceRunning,
        }));
    }
    let node = node_id.as_str();
    match source.latest_step_status {
        None => Err(DomainError::new(
            format!("Workflow run {run_id} holds no step of node {node}."),
            RefusalCode::WorkflowStepNotFound,
        )
        .with_detail(json!({ "workflowRunId": run_id, "nodeId": node_id }))),
        Some(WorkflowStepStatus::Failed | WorkflowStepStatus::Stopped) => Ok(source),
        Some(_) => Err(DomainError::new(
            format!("Node {node}'s latest step in workflow run {run_id} did not fail or stop."),
            RefusalCode::WorkflowInvalidTransition,
        )
        .with_detail(json!({ "workflowRunId": run_id, "nodeId": node_id }))),
    }
}
