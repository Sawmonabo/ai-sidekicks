//! A command's shell syntax comes from the author. Its evaluated values travel separately.

use futures::future::BoxFuture;
use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;

use super::{
    COMMAND_PARAM, NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome,
    uncoded_step_error,
};
use crate::engine::ports::StepCommand;

struct RunCommand;

/// The command kind, with sensitive values confined to the environment.
pub(super) fn developer_shell() -> NodeKind {
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": "developer.shell", "version": 1, "category": "developer",
            "displayName": "Run a command", "description": "Run a command in the working folder.",
            "icon": "terminal",
            "params": [
                { "id": COMMAND_PARAM, "label": "Command", "type": "text", "required": true },
                { "id": "timeoutMs", "label": "Timeout", "type": "number" },
                { "id": "environment", "label": "Environment", "type": "collection",
                  "multiple": true, "fields": [
                    { "id": "name", "label": "Name", "type": "string", "required": true },
                    { "id": "value", "label": "Value", "type": "string", "sensitive": true }
                  ] }
            ],
            "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
            "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
            "outputsDeriveFromParams": false,
            "capabilities": {
                "cancelable": true, "resumable": false, "sideEffects": "local", "repository": false,
                "sandbox": {}
            }
        }))
        .expect("the command kind's spec reads"),
        shell_line_param: Some(COMMAND_PARAM),
        loop_output: None,
        executor: Box::new(RunCommand),
    }
}

impl NodeExecutor for RunCommand {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let (params, fills) = context
                .item_params_and_fills(0)
                .await
                .map_err(|error| failed(error.to_string()))?;
            let template = params
                .get(COMMAND_PARAM)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| failed("A command is required."))?
                .to_owned();
            let mut environment = Vec::new();
            if let Some(rows) = params.get("environment") {
                let rows = rows
                    .as_array()
                    .ok_or_else(|| failed("The environment must be a list."))?;
                for (index, row) in rows.iter().enumerate() {
                    let name = row["name"]
                        .as_str()
                        .ok_or_else(|| failed("A variable needs a name."))?;
                    let path = format!("environment[{index}].value");
                    let value = match context
                        .secrets
                        .iter()
                        .find(|secret| secret.parameter == path)
                    {
                        Some(secret) => secret.value.clone(),
                        None => SecretString::from(
                            row.get("value")
                                .map_or(Some(""), Value::as_str)
                                .ok_or_else(|| failed("A variable's value must be text."))?,
                        ),
                    };
                    environment.push((name.to_owned(), value));
                }
            }
            let timeout_ms = super::step_context::read_step_timeout(params.get("timeoutMs"))?;
            let result = context
                .launch_process(
                    StepCommand::Shell { template, fills },
                    None,
                    environment,
                    timeout_ms,
                )
                .await?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            for line in stdout.lines() {
                context.write_log(line);
            }
            Ok(StepOutcome::Outputs(vec![vec![WorkflowItem {
                json: AnyValue(json!({
                    "stdout": stdout,
                    "stderr": String::from_utf8_lossy(&result.stderr),
                    "exitCode": 0,
                })),
                paired_item: None,
                error: None,
                binary: None,
            }]]))
        })
    }
}

fn failed(message: impl Into<String>) -> StepFailure {
    StepFailure::Failed(Box::new(uncoded_step_error(message.into())))
}
