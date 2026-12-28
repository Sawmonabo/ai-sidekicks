//! The agent node delegates its turn and its memory reservation to the run queue.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::document::WorkflowNode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WORKFLOW_NODE_KIND_NAMES;

use super::step_context::StepContext;
use super::{
    NodeExecutor, NodeKind, StepAdmissionNeed, StepFailure, StepOutcome, uncoded_step_error,
};
use crate::engine::ports::AgentStepRequest;

/// The saved team, with its lead first and each member's own binding.
const TEAM: &str = "agent.multiAgent";
const QUESTION: &str = "agent.askQuestion";

/// Agent kinds use the same queue and permissions, with different opening messages.
pub(crate) fn kinds() -> [NodeKind; 3] {
    let binding = json!({"id": "binding", "type": "json", "label": "Provider settings"});
    let saved = json!({"id": "definition", "type": "agent", "label": "Sidekick", "required": true});
    [
        kind(
            "agent.run",
            "Ask a sidekick to do a task and return its answer.",
            &json!([
                {"id": "definition", "type": "agent", "label": "Sidekick"},
                binding,
                {"id": "prompt", "type": "text", "label": "Prompt", "required": true},
                {"id": "outputSchema", "type": "json", "label": "Output schema"},
                super::timeout_param()
            ]),
        ),
        kind(
            TEAM,
            "The first sidekick leads and can call the others for help.",
            &json!([
                {"id": "agents", "type": "collection", "multiple": true, "required": true,
                    "label": "Sidekicks", "fields": [saved, binding]},
                {"id": "goal", "type": "text", "label": "Goal", "required": true}
            ]),
        ),
        kind(
            QUESTION,
            "Ask one sidekick a question and return its answer.",
            &json!([
                saved, binding,
                {"id": "question", "type": "text", "label": "Question", "required": true}
            ]),
        ),
    ]
}

fn kind(id: &'static str, description: &str, params: &Value) -> NodeKind {
    let (_, name) = WORKFLOW_NODE_KIND_NAMES
        .iter()
        .find(|(key, _)| *key == id)
        .expect("the catalog names the agent kind");
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": id, "version": 1, "category": "agent", "displayName": name,
            "description": description, "icon": "bot",
            "inputs": [
                {"type": "main", "id": "inputs/main/0", "label": "In"},
                {"type": "tool", "id": "inputs/tool/0", "label": "Tools"}
            ],
            "outputs": [
                {"type": "main", "id": "outputs/main/0", "label": "Out"},
                {"type": "tool", "id": "outputs/tool/0", "label": "As a tool"}
            ],
            "outputsDeriveFromParams": false,
            "params": params,
            "capabilities": {
                "cancelable": true, "resumable": true, "sideEffects": "external", "repository": false
            }
        })).expect("the agent kind's catalog entry reads"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(AgentRun {kind:id}),
    }
}

struct AgentRun {
    kind: &'static str,
}

impl AgentRun {
    fn opening(
        &self,
        mut params: serde_json::Map<String, Value>,
    ) -> Result<serde_json::Map<String, Value>, StepFailure> {
        let missing =
            |words: &str| StepFailure::Failed(Box::new(uncoded_step_error(words.to_owned())));
        // Only the configured team can supply helpers. A top-level binding must
        // never override a member whose row leaves that setting at its default.
        params.remove("helpers");
        let prompt = match self.kind {
            TEAM => {
                let Some(Value::Array(mut members)) = params.remove("agents") else {
                    return Err(missing("Choose a team of sidekicks."));
                };
                params.remove("binding");
                if members.is_empty() {
                    return Err(missing("Choose a lead sidekick."));
                }
                let Value::Object(mut lead) = members.remove(0) else {
                    return Err(missing("Choose a lead sidekick."));
                };
                let definition = lead
                    .remove("definition")
                    .filter(Value::is_string)
                    .ok_or_else(|| missing("Choose a lead sidekick."))?;
                params.insert("definition".into(), definition);
                if let Some(binding) = lead.remove("binding") {
                    params.insert("binding".into(), binding);
                }
                params.insert("helpers".into(), Value::Array(members));
                "goal"
            }
            QUESTION => {
                if !params.get("definition").is_some_and(Value::is_string) {
                    return Err(missing("Choose a sidekick to ask."));
                }
                "question"
            }
            _ => "prompt",
        };
        let words = params
            .remove(prompt)
            .filter(|value| value.as_str().is_some_and(|s| !s.trim().is_empty()))
            .ok_or_else(|| missing("Give the sidekick a task."))?;
        params.insert("prompt".into(), words);
        Ok(params)
    }
}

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
                params: self.opening(Arc::unwrap_or_clone(params))?,
            }))
        })
    }
}
