//! The parent step owns its call. Its stored key identifies one child through a daemon restart.

use std::sync::{Arc, OnceLock, Weak};

use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{WorkflowRunStatus, WorkflowStepStatus};
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowStartedBy, WorkflowTriggerKind,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::events::log_service::EventLogService;
use tokio::sync::mpsc;

use super::WorkflowEngine;
use super::ports::{PortError, StepPayloadArtifacts};
use super::start::{
    WorkflowRunStart, WorkflowRunStarter, WorkflowStartArrival, WorkflowStartOutcome,
};
use super::tick::turns::EngineTickInput;
use crate::kinds::StepOutcome;
use crate::kinds::step_context::StepContext;
use crate::runs::record::{RunProgress, read_run_progress};
use crate::runs::step_payload::read_step_payload;

const EXISTING_CHILD: &str = "SELECT id FROM workflow_runs
  WHERE parent_step_json IS NOT NULL
    AND json_extract(parent_step_json, '$.workflowRunId') = ?1
    AND json_extract(parent_step_json, '$.nodeId') = ?2
    AND json_extract(parent_step_json, '$.attempt') = ?3
    AND json_extract(parent_step_json, '$.executionIndex') = ?4";

const CHILD_START: &str = "SELECT version.id, parent.chain_root_run_id, parent.chain_from_error,
    (SELECT mount.project_id FROM workspaces AS workspace
       JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
      WHERE workspace.workflow_run_id = parent.id),
    json_extract(version.definition_body, '$.trigger.kind'),
    json_extract(version.definition_body, '$.trigger.params.inputSchema')
  FROM workflow_runs AS parent
  JOIN workflow_definitions AS definition ON definition.id = ?2 AND definition.deleted_at IS NULL
  JOIN workflow_versions AS version ON version.definition_id = definition.id
  WHERE parent.id = ?1 ORDER BY version.version_number DESC LIMIT 1";

/// The starter owns the kinds it checks, so the call back from an executor is weak.
pub(crate) struct ChildWorkflows {
    starts: Arc<super::start::hold::StartQueue>,
    pool: Arc<DatabaseReadPool>,
    events: Arc<EventLogService>,
    inbox: mpsc::WeakSender<EngineTickInput>,
    starter: OnceLock<Weak<WorkflowRunStarter>>,
}

impl ChildWorkflows {
    /// The engine services shared by calls from this catalog.
    pub(super) fn new(
        starts: Arc<super::start::hold::StartQueue>,
        pool: Arc<DatabaseReadPool>,
        events: Arc<EventLogService>,
        inbox: mpsc::WeakSender<EngineTickInput>,
    ) -> Self {
        Self {
            starts,
            pool,
            events,
            inbox,
            starter: OnceLock::new(),
        }
    }

    /// Completes the link to the starter built over this catalog before the tick starts.
    pub(super) fn bind(&self, starter: &Arc<WorkflowRunStarter>) {
        self.starter
            .set(Arc::downgrade(starter))
            .expect("the engine binds its starter once");
    }

    /// Rejoins the step's child or starts it on the newest saved version. A held start writes
    /// nothing until this step's suspension is committed.
    pub(crate) async fn call(
        &self,
        context: &StepContext,
        workflow: WorkflowDefinitionId,
        items: Vec<WorkflowItem>,
        wait: bool,
    ) -> Result<StepOutcome, PortError> {
        let step = context.step.clone();
        let session_id = context.session_id;
        let next = self
            .pool
            .read(ReadLength::Short, move |connection| {
                read_child(connection, step, workflow, session_id, items)
            })
            .await?;
        let child = match next {
            Child::Existing(run_id) => run_id,
            Child::Start(start) => {
                let _turn = tokio::select! {
                    () = context.cancel.cancelled() => return Err("The step was canceled.".into()),
                    start = self.starts.enter() => start?,
                };
                let inbox = self.inbox.upgrade().ok_or("Workflow engine closed.")?;
                let permit = inbox
                    .reserve()
                    .await
                    .map_err(|_closed| "Workflow engine closed.")?;
                let starter = self
                    .starter
                    .get()
                    .and_then(Weak::upgrade)
                    .ok_or("Workflow engine closed.")?;
                if context.cancel.is_cancelled() {
                    return Err("The step was canceled.".into());
                }
                match starter.start(*start, None).await? {
                    WorkflowStartOutcome::HeldOnChain { .. } => return Ok(StepOutcome::ChainHeld),
                    WorkflowStartOutcome::Started(run) => {
                        let child = run.scope.run_id;
                        permit.send(EngineTickInput::Started(run));
                        child
                    }
                }
            }
        };
        if !wait {
            return Ok(StepOutcome::Outputs(vec![vec![serde_json::from_value(
                serde_json::json!({"json": {"workflowRunId": child}}),
            )?]]));
        }
        // Subscribe before reading so even a child that finishes during the read wakes the caller.
        let mut changes = self.events.change_count(&session_id);
        loop {
            changes.borrow_and_update();
            let progress = self
                .pool
                .read(ReadLength::Short, move |connection| {
                    Ok::<_, PortError>(read_run_progress(connection, child)?)
                })
                .await?
                .ok_or("The child run was deleted.")?;
            if progress.progress() == RunProgress::Finished {
                if progress.status != WorkflowRunStatus::Succeeded {
                    return Err(format!(
                        "The child run {child} ended as {}.",
                        <&'static str>::from(progress.status)
                    )
                    .into());
                }
                let items = terminal_items(&self.pool, context.payloads.as_ref(), child).await?;
                return Ok(StepOutcome::Outputs(vec![items]));
            }
            tokio::select! {
                () = context.cancel.cancelled() => return Err("The step was canceled.".into()),
                changed = changes.changed() => changed?,
            }
        }
    }
}

enum Child {
    Existing(WorkflowRunId),
    Start(Box<WorkflowRunStart>),
}

fn read_child(
    connection: &Connection,
    step: WorkflowStepKey,
    workflow: WorkflowDefinitionId,
    session_id: sidekicks_contracts::session::id::SessionId,
    items: Vec<WorkflowItem>,
) -> Result<Child, PortError> {
    let parent = step.workflow_run_id;
    let parent_text = parent.text();
    if let Some(child) = connection
        .prepare_cached(EXISTING_CHILD)?
        .query_row(
            params![
                parent_text.as_str(),
                step.node_id.as_str(),
                i64::from(step.attempt),
                i64::from(step.execution_index)
            ],
            |row| text_column(row, 0, |text| WorkflowRunId::new(&text)),
        )
        .optional()?
    {
        return Ok(Child::Existing(child));
    }
    let (version, root, from_error, project_id, kind, schema) = connection
        .prepare_cached(CHILD_START)?
        .query_row([parent_text.as_str(), workflow.text().as_str()], |row| {
            Ok((
                text_column(row, 0, |text| WorkflowVersionId::new(&text))?,
                text_column(row, 1, |text| WorkflowRunId::new(&text))?,
                row.get(2)?,
                optional_text_column(row, 3, |text| ProjectId::new(&text))?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .optional()?
        .ok_or("The selected workflow is no longer available.")?;
    if serde_json::Value::String(kind) != serde_json::to_value(WorkflowTriggerKind::SubWorkflow)? {
        return Err("Choose a workflow that starts with Called by a workflow.".into());
    }
    if let Some(schema) = schema {
        let schema: serde_json::Value = serde_json::from_str(&schema)?;
        let validator = jsonschema::validator_for(&schema).map_err(|error| error.to_string())?;
        for (index, item) in items.iter().enumerate() {
            if let Err(error) = validator.validate(&serde_json::to_value(&item.json)?) {
                return Err(format!(
                    "Item {} does not match the input schema. {error}",
                    index + 1
                )
                .into());
            }
        }
    }
    Ok(Child::Start(Box::new(WorkflowRunStart {
        receipt: None,
        workflow_version_id: version,
        session_id,
        project_id,
        mode: WorkflowRunMode::SubWorkflow,
        trigger_kind: WorkflowTriggerKind::SubWorkflow,
        arrival: WorkflowStartArrival::Trigger,
        started_by: WorkflowStartedBy::ParentWorkflow {
            parent_workflow_run_id: parent,
        },
        parent_step: Some(step),
        chain: WorkflowRunChainPlace::Joins {
            chain_root_run_id: root,
            is_from_error: from_error,
        },
        input: Some(items),
    })))
}

impl WorkflowEngine {
    /// The items of a finished run's terminal nodes in execution order, including spilled outputs.
    pub(crate) async fn terminal_items(
        &self,
        run_id: WorkflowRunId,
    ) -> Result<Vec<WorkflowItem>, PortError> {
        terminal_items(&self.reloader.pool, self.reloader.payloads.as_ref(), run_id).await
    }
}

async fn terminal_items(
    pool: &DatabaseReadPool,
    payloads: &dyn StepPayloadArtifacts,
    run_id: WorkflowRunId,
) -> Result<Vec<WorkflowItem>, PortError> {
    let outputs = pool
        .read(ReadLength::Short, move |connection| {
            let mut statement = connection.prepare_cached(
                "WITH sources AS MATERIALIZED (
              SELECT json_extract(edge.value, '$.source') AS node_id
              FROM workflow_runs AS run
              JOIN workflow_versions AS version ON run.workflow_version_id = version.id,
                   json_each(version.definition_body, '$.edges') AS edge
              WHERE run.id = ?1 AND json_extract(edge.value, '$.sourceHandle') LIKE 'outputs/main/%'
            )
            SELECT step.output_ref FROM workflow_steps AS step
            WHERE step.workflow_run_id = ?1 AND step.status IN (?2, ?3)
              AND step.node_id NOT IN (SELECT node_id FROM sources)
            ORDER BY step.execution_index",
            )?;
            let outputs = statement
                .query_map(
                    [
                        run_id.text().as_str(),
                        <&'static str>::from(WorkflowStepStatus::Succeeded),
                        <&'static str>::from(WorkflowStepStatus::Skipped),
                    ],
                    |row| {
                        text_column(row, 0, |text| {
                            serde_json::from_str::<WorkflowPayloadRef>(&text)
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, PortError>(outputs)
        })
        .await?;
    let mut items = Vec::new();
    for output in outputs {
        items.extend(read_step_payload(payloads, &output).await?);
    }
    Ok(items)
}
