//! The step that calls another workflow in the current session.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;

use super::{NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome, uncoded_step_error};
use crate::engine::children::ChildWorkflows;

/// The kind whose child is reattached by the calling step after a restart.
pub(crate) const KIND: &str = "flow.executeWorkflow";

/// Calls a workflow once over all the items on the main input.
pub(super) fn kind(children: Arc<ChildWorkflows>) -> NodeKind {
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": KIND, "version": 1, "category": "flow",
            "displayName": "Execute workflow", "description": "Call another workflow with these items.",
            "icon": "workflow",
            "params": [
                { "id": "workflow", "label": "Workflow", "type": "subWorkflow", "required": true },
                { "id": "waitForIt", "label": "Wait for it", "type": "boolean", "default": true }
            ],
            "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
            "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
            "outputsDeriveFromParams": false,
            "capabilities": {
                "cancelable": true, "resumable": true, "sideEffects": "local", "repository": false
            }
        })).expect("the execute workflow kind's spec reads"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(ExecuteWorkflow(children)),
    }
}

struct ExecuteWorkflow(Arc<ChildWorkflows>);

impl NodeExecutor for ExecuteWorkflow {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let failed =
                |message: String| StepFailure::Failed(Box::new(uncoded_step_error(message)));
            let params = context
                .item_params(0)
                .await
                .map_err(|error| failed(error.to_string()))?;
            let workflow = params
                .get("workflow")
                .and_then(Value::as_str)
                .and_then(|id| WorkflowDefinitionId::new(id).ok())
                .ok_or_else(|| failed("Choose a workflow to run.".into()))?;
            let wait = params
                .get("waitForIt")
                .map_or(Some(true), Value::as_bool)
                .ok_or_else(|| failed("Wait for it must be on or off.".into()))?;
            let items = inputs.into_iter().next().unwrap_or_default();
            self.0
                .call(context, workflow, items, wait)
                .await
                .map_err(|error| failed(format!("Could not run the workflow. {error}")))
        })
    }
}
