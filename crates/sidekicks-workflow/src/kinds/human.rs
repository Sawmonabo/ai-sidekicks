//! A person's answer travels through the session and the step panel under the same wait id.

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::{APPROVAL_KIND, CHAT_REPLY_KIND, FORM_KIND};
use sidekicks_contracts::workflow::run::gate_resolution::{
    WORKFLOW_APPROVAL_PURPOSES, WorkflowApprovalPurpose,
};

use super::step_context::StepContext;
use super::{
    NodeExecutor, NodeKind, PersonAsk, PersonWait, StepFailure, StepOutcome, uncoded_step_error,
};

enum Question {
    Approval,
    Form,
    Reply,
}

/// The three steps that wait on a person, each with a prompt and an optional deadline.
pub(super) fn wait_kinds() -> [NodeKind; 3] {
    [Question::Approval, Question::Form, Question::Reply].map(|question| {
        let (kind, name, description, icon, label) = match question {
            Question::Approval => (
                APPROVAL_KIND, "Ask for approval", "Wait for approval or rejection.",
                "check", "Question",
            ),
            Question::Form => (
                FORM_KIND, "Ask for a form", "Wait for the completed form.", "list", "Prompt",
            ),
            Question::Reply => (
                CHAT_REPLY_KIND, "Wait for a chat reply", "Ask a question in the session.",
                "message", "Prompt",
            ),
        };
        let mut params = vec![
            json!({ "id": "prompt", "label": label, "type": "text", "required": true }),
        ];
        if matches!(question, Question::Approval) {
            let options: Vec<_> = WORKFLOW_APPROVAL_PURPOSES.iter()
                .map(|purpose| json!({"value": purpose, "label": purpose}))
                .collect();
            params.push(json!({
                "id": "category", "label": "Approval category", "type": "select",
                "options": options, "default": WorkflowApprovalPurpose::default()
            }));
        }
        params.push(json!({ "id": "timeoutMs", "label": "Timeout (ms)", "type": "number" }));
        if matches!(question, Question::Form) {
            params.push(json!({
                "id": "inputSchema", "label": "Fields", "type": "json", "required": true
            }));
        }
        let outputs = if matches!(question, Question::Approval) {
            json!([
                { "id": "outputs/main/0", "type": "main", "label": "approved" },
                { "id": "outputs/main/1", "type": "main", "label": "rejected" },
            ])
        } else {
            json!([{ "id": "outputs/main/0", "type": "main", "label": "Out" }])
        };
        NodeKind {
            spec: serde_json::from_value(json!({
                "kind": kind, "version": 1, "category": "human",
                "displayName": name, "description": description, "icon": icon,
                "params": params, "outputsDeriveFromParams": false,
                "inputs": [{ "id": "inputs/main/0", "type": "main", "label": "In" }],
                "outputs": outputs,
                "capabilities": {
                    "cancelable": true, "resumable": true, "sideEffects": "none", "repository": false
                },
            })).expect("the question declares its prompt and answer handles"),
            shell_line_param: None,
            loop_output: None,
            executor: Box::new(question),
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuestionParams {
    prompt: ComposedText,
    #[serde(default)]
    category: WorkflowApprovalPurpose,
    input_schema: Option<Map<String, Value>>,
    timeout_ms: Option<SafeInt<1>>,
}

impl NodeExecutor for Question {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(invalid_question)?;
            let QuestionParams {
                prompt,
                category,
                input_schema,
                timeout_ms,
            } = serde_json::from_value(Value::Object((*params).clone()))
                .map_err(invalid_question)?;
            let ask = match self {
                Self::Approval => PersonAsk::Approval {
                    prompt,
                    purpose: category,
                },
                Self::Reply => PersonAsk::Reply { prompt },
                Self::Form => {
                    let input_schema = input_schema
                        .ok_or_else(|| invalid_question("the form needs its fields"))?;
                    crate::engine::waits::forms::form_fields(&input_schema)
                        .map_err(invalid_question)?;
                    let schema = Value::Object(input_schema);
                    jsonschema::validator_for(&schema).map_err(invalid_question)?;
                    let Value::Object(input_schema) = schema else {
                        unreachable!("the form schema was built from a record")
                    };
                    PersonAsk::Form {
                        prompt,
                        input_schema,
                    }
                }
            };
            Ok(StepOutcome::PersonWait(PersonWait {
                ask,
                timeout: timeout_ms.map(|limit| Duration::from_millis(limit.get())),
            }))
        })
    }
}

fn invalid_question(error: impl std::fmt::Display) -> StepFailure {
    StepFailure::Failed(Box::new(uncoded_step_error(error.to_string())))
}
