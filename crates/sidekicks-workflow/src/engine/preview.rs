//! Previews read the last execution of the selected node, using the builder's current labels
//! and parameters. They have their own evaluator so a long expression cannot hold a live run.

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::{Map, Value};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::wire::{AnyValue, False, True};
use sidekicks_contracts::workflow::definition::builder::{
    WorkflowDraft, WorkflowExpressionPreviewRequest, WorkflowExpressionPreviewResponse as Response,
    WorkflowExpressionResolved, WorkflowExpressionUnresolved,
};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowNode, WorkflowNodeId,
};
use sidekicks_contracts::workflow::definition::expression_template::{TemplateText, read_template};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowDefinitionReadRequest, WorkflowDefinitionReadResponse, WorkflowExpressionPreview,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunTrigger;
use sidekicks_contracts::workflow::secret::WorkflowSecretReference;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    optional_text_column, text_column, unsigned_integer_column,
};
use sidekicks_workspace::working_folder::{
    read_mount_environment_rows, read_project_environment_rows, read_working_folder,
};
use tokio::sync::{Mutex, OnceCell};
use tokio_util::sync::CancellationToken;

use super::WorkflowEngine;
use super::ports::{PortError, StepPayloadArtifacts};
use super::start::reload::read_run_events;
use crate::definitions::drafts::read_draft;
use crate::definitions::kept_values::WorkflowKeptValueStore;
use crate::definitions::library::WorkflowLibrary;
use crate::expressions::bindings::ExpressionBindings;
use crate::expressions::evaluator::{ExpressionEvaluator, ParamTemplate};
use crate::expressions::lineage::{StepKey, StepOutput, StepOutputs};
use crate::kinds::records::apply_run_variables;
use crate::runs::step_payload::{
    read_run_variables, read_step_payload, split_step_outputs, stored_output_lengths,
};
use crate::runs::store::{StoredWorkflowRunRead, WorkflowRunStore};

struct Preview {
    pool: Arc<DatabaseReadPool>,
    payloads: Arc<dyn StepPayloadArtifacts>,
    kept: Arc<WorkflowKeptValueStore>,
    evaluator: OnceCell<ExpressionEvaluator>,
    // Only one run's payloads are materialized at a time, even during a burst of edits.
    reading: Mutex<()>,
}

struct PreviewSource {
    name: WorkflowName,
    nodes: Vec<WorkflowNode>,
    run: StoredWorkflowRunRead,
    trigger: WorkflowRunTrigger,
    environment_rows: Vec<EnvironmentRow>,
    variables: Vec<WorkflowPayloadRef>,
    execution_index: u64,
}

/// Registers the inspector's cancellable preview read, failing on a duplicate method.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    engine: &WorkflowEngine,
) -> Result<(), RegistrationError> {
    let preview = Arc::new(Preview {
        pool: Arc::clone(&engine.reloader.pool),
        payloads: Arc::clone(&engine.reloader.payloads),
        kept: Arc::clone(&engine.reloader.kept_values),
        evaluator: OnceCell::new(),
        reading: Mutex::new(()),
    });
    builder.register::<WorkflowExpressionPreview, _>(move |request, context| {
        let preview = Arc::clone(&preview);
        async move {
            let cancel = context.cancellation;
            tokio::select! {
                () = cancel.cancelled() => Ok(unresolved("Preview canceled.")),
                result = preview.evaluate(request, &cancel) => result.map_err(HandlerError::Internal),
            }
        }.boxed()
    })
}

fn resolved(value: Value) -> Response {
    Response::Resolved(WorkflowExpressionResolved {
        ok: True::default(),
        value: AnyValue(value),
        reason: None,
    })
}

fn unresolved(reason: impl Into<String>) -> Response {
    Response::Unresolved(WorkflowExpressionUnresolved {
        ok: False::default(),
        value: None,
        reason: NonEmptyText::new(reason.into()).expect("an expression failure has a reason"),
    })
}

impl Preview {
    async fn evaluate(
        &self,
        request: WorkflowExpressionPreviewRequest,
        cancel: &CancellationToken,
    ) -> Result<Response, PortError> {
        let text = request.expression.as_str();
        if let Ok(reference) = text.parse::<WorkflowSecretReference>() {
            return Ok(resolved(Value::String(reference.name.as_str().to_owned())));
        }
        let template = match read_template(text) {
            Ok(TemplateText::Expression(template)) => ParamTemplate::from(&template),
            Ok(TemplateText::Literal(text)) => ParamTemplate::expression(text),
            Err(error) => return Ok(unresolved(error.to_string())),
        };
        let Some(id) = request.definition_id else {
            return Ok(unresolved("This workflow hasn't run yet."));
        };
        let _reading = self.reading.lock().await;
        let node_id = request.node_id;
        let execution = self
            .pool
            .read(ReadLength::Long, move |connection| {
                PreviewSource::read(connection, id, &node_id)
            })
            .await?;
        let Some(execution) = execution else {
            return Ok(unresolved("This node hasn't run yet."));
        };
        let bindings = execution.bindings(self).await?;
        let index = request.item_index.map_or(0, |index| {
            usize::try_from(index.get()).expect("a safe integer fits in a usize")
        });
        if index >= bindings.input_items.len().max(1) {
            return Ok(unresolved("This step has no input at that position."));
        }
        let evaluator = self
            .evaluator
            .get_or_try_init(|| async { ExpressionEvaluator::start() })
            .await?;
        let handle = match evaluator.open_step(bindings, vec![template], cancel).await {
            Ok(handle) => handle,
            Err(error) => return Ok(unresolved(error.to_string())),
        };
        Ok(match handle.evaluate_item(index).await {
            Ok(mut values) => resolved(values.pop().expect("one preview expression")),
            Err(error) => unresolved(error.to_string()),
        })
    }
}

impl PreviewSource {
    fn read(
        connection: &Connection,
        id: WorkflowDefinitionId,
        node: &WorkflowNodeId,
    ) -> Result<Option<Self>, PortError> {
        let Some((run_id, trigger, mount, own_folder, execution_index)) = connection.query_row(
            "SELECT run.id, run.trigger_json, workspace.repo_mount_id, COALESCE(receipt.own_folder, 0), step.execution_index
             FROM workflow_versions AS version
             JOIN workflow_runs AS run ON run.workflow_version_id = version.id
             JOIN workflow_steps AS step ON step.workflow_run_id = run.id
             LEFT JOIN workflow_run_receipts AS receipt ON receipt.workflow_run_id = run.id
             LEFT JOIN run_execution_contexts AS context ON context.run_id = run.id
             LEFT JOIN workspaces AS workspace ON workspace.id = context.workspace_id
             WHERE version.definition_id = ?1 AND step.node_id = ?2
               AND (step.status NOT IN (?3, ?4, ?5) OR step.reused_from_json IS NOT NULL)
             ORDER BY run.started_at DESC, run.id DESC, step.execution_index DESC LIMIT 1",
            (id.text().as_str(), node.as_str(), <&str>::from(WorkflowStepStatus::Skipped), <&str>::from(WorkflowStepStatus::Pending), <&str>::from(WorkflowStepStatus::WaitingMemory)),
            |row| Ok((text_column(row, 0, |text| WorkflowRunId::new(&text))?,
                       text_column(row, 1, |text| serde_json::from_str(&text))?,
                       optional_text_column(row, 2, |text| RepoMountId::new(&text))?,
                       row.get::<_, bool>(3)?, unsigned_integer_column(row, 4)?)),
        ).optional()? else { return Ok(None); };
        let (name, mut nodes, trigger_node) = match read_draft(connection, Some(id))? {
            Some(WorkflowDraft::Saved(draft)) => (
                draft.document.name,
                draft.document.nodes,
                draft.document.trigger,
            ),
            Some(WorkflowDraft::New(_)) => unreachable!("a saved definition has a saved draft"),
            None => {
                let document =
                    match WorkflowLibrary::new(connection).read(&WorkflowDefinitionReadRequest {
                        definition_id: id,
                        version: None,
                    })? {
                        WorkflowDefinitionReadResponse::WithWebhookToken(value) => value.document,
                        WorkflowDefinitionReadResponse::WithoutWebhookToken(value) => {
                            value.document
                        }
                    };
                (document.name, document.nodes, Some(document.trigger))
            }
        };
        nodes.extend(trigger_node.as_ref().map(WorkflowNode::from));
        if !nodes.iter().any(|current| current.id == *node) {
            return Ok(None);
        }
        let run = WorkflowRunStore::new(connection).read(run_id)?;
        let session = &run.run.session_id;
        let environment_rows = match mount {
            Some(mount) => read_mount_environment_rows(connection, mount)?,
            None if own_folder => Vec::new(),
            None => read_project_environment_rows(
                connection,
                &read_working_folder(connection, session)?,
            )?,
        };
        let variables = read_run_events(connection, session, &[run_id])?
            .into_values()
            .flatten()
            .filter_map(|event| {
                let (index, assignments) =
                    if let SessionEvent::WorkflowStepCompleted(step) = event.event {
                        (step.execution_index, step.run_variables_ref)
                    } else if let SessionEvent::WorkflowStepSkipped(step) = event.event {
                        (step.execution_index, step.run_variables_ref)
                    } else {
                        return None;
                    };
                assignments.filter(|_| index.get() < execution_index)
            })
            .collect();
        Ok(Some(Self {
            name,
            nodes,
            run,
            trigger,
            environment_rows,
            variables,
            execution_index,
        }))
    }

    async fn bindings(self, preview: &Preview) -> Result<ExpressionBindings, PortError> {
        let mut steps = StepOutputs::new(
            self.nodes
                .iter()
                .map(|node| (node.id.clone(), node.name.as_str().to_owned())),
        );
        let current = self
            .run
            .steps
            .iter()
            .find(|step| step.execution_index.get() == self.execution_index)
            .ok_or("the preview step disappeared")?;
        let step = StepKey {
            node_id: current.node_id.clone(),
            execution_index: self.execution_index,
        };
        let references = self
            .nodes
            .iter()
            .find(|node| node.id == step.node_id)
            .and_then(|node| node.expression_bindings.clone());
        let node_params = self
            .nodes
            .into_iter()
            .map(|node| (node.id, node.params))
            .collect::<HashMap<_, _>>();
        let payloads = &*preview.payloads;
        let input_items = read_step_payload(payloads, &current.input_ref).await?;
        let mut run_index = 0;
        for record in self.run.steps {
            if record.execution_index.get() > self.execution_index {
                break;
            }
            let key = StepKey {
                node_id: record.node_id,
                execution_index: record.execution_index.get(),
            };
            let outputs = if key.execution_index == step.execution_index
                || record.output_item_counts.is_empty()
            {
                Vec::new()
            } else {
                let items = read_step_payload(payloads, &record.output_ref).await?;
                split_step_outputs(items, &stored_output_lengths(&record.output_item_counts))?
            };
            if key.execution_index != step.execution_index
                && key.node_id == step.node_id
                && (record.status == WorkflowStepStatus::Succeeded
                    || record.reused_version_id.is_some())
            {
                run_index += 1;
            }
            steps.record(
                key,
                StepOutput {
                    sources: record.source,
                    outputs,
                },
            );
        }
        let mut variables = Arc::new(Map::new());
        for payload in self.variables {
            let assignments = read_run_variables(payloads, Some(&payload)).await?;
            apply_run_variables(&mut variables, assignments);
        }
        let run = self.run.run;
        Ok(ExpressionBindings {
            step,
            references,
            input_items: input_items.into(),
            steps: Arc::new(steps),
            node_params: Arc::new(node_params),
            run_index,
            run_started_at: run
                .started_at
                .timestamp()
                .ok_or("the run's start is not an instant")?,
            time_zone: TimeZone::system(),
            environment_rows: self.environment_rows.into(),
            run_variables: variables,
            kept_values: preview.kept.read(run.definition_id).await?.into(),
            run_id: run.workflow_run_id,
            run_trigger: self.trigger,
            workflow_id: run.definition_id,
            workflow_name: self.name,
        })
    }
}
