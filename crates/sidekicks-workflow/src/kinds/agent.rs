//! The agent node delegates its turn and its memory reservation to the run queue.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WORKFLOW_NODE_KIND_NAMES;

use super::step_context::StepContext;
use super::{
    NodeExecutor, NodeKind, StepAdmissionNeed, StepFailure, StepOutcome, uncoded_step_error,
};
use crate::engine::ports::AgentStepRequest;

/// The catalog entry and executor for one run of a saved agent or General.
pub(super) fn agent_run() -> NodeKind {
    let (kind, name) = WORKFLOW_NODE_KIND_NAMES
        .iter()
        .find(|(key, _)| *key == "agent.run")
        .expect("the catalog names the agent kind");
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": kind, "version": 1, "category": "agent", "displayName": name,
            "description": "Ask a sidekick to do a task and return its answer.", "icon": "bot",
            "inputs": [
                {"type": "main", "id": "inputs/main/0", "label": "In"},
                {"type": "tool", "id": "inputs/tool/0", "label": "Tools"}
            ],
            "outputs": [
                {"type": "main", "id": "outputs/main/0", "label": "Out"},
                {"type": "tool", "id": "outputs/tool/0", "label": "As a tool"}
            ],
            "outputsDeriveFromParams": false,
            "params": [
                {"id": "definition", "type": "agent", "label": "Sidekick"},
                {"id": "binding", "type": "json", "label": "Provider settings"},
                {"id": "prompt", "type": "text", "label": "Prompt", "required": true},
                {"id": "outputSchema", "type": "json", "label": "Output schema"},
                {"id": "timeoutMs", "type": "number", "label": "Timeout in milliseconds"}
            ],
            "capabilities": {
                "cancelable": true, "resumable": true, "sideEffects": "external", "repository": false
            }
        })).expect("the agent kind's catalog entry reads"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(AgentRun),
    }
}

struct AgentRun;

impl NodeExecutor for AgentRun {
    fn admission_need(&self, _node: &WorkflowNode) -> StepAdmissionNeed {
        StepAdmissionNeed::OwnRun
    }

    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(|error| {
                StepFailure::Failed(Box::new(uncoded_step_error(error.to_string())))
            })?;
            Ok(StepOutcome::AgentRun(AgentStepRequest {
                session_id: context.session_id,
                step: context.step.clone(),
                node_key: context.node_key.clone(),
                working_folder: context.working_folder.clone(),
                permission_level: context.permission_level,
                params: Arc::unwrap_or_clone(params),
            }))
        })
    }
}
