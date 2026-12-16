//! A hook calls a tool over the session's standing connection and records its receipt
//! through the same dispatch that serves a workflow step.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::port::agent_hook::AgentHookRequest;
use sidekicks_workflow::engine::ports::tool_call::{StepToolCall, StepToolCallEnd, ToolCommandId};
use tokio_util::sync::CancellationToken;

use super::{Failure, HookServices, read_answer};

static FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([^{}]+)\}").expect("a fixed field pattern"));

impl HookServices {
    /// Substitutes event fields into arguments and asks the session’s connected tool.
    pub(super) async fn call_tool(
        &self,
        request: &AgentHookRequest,
        server: McpServerName,
        tool: McpToolName,
        mut arguments: Option<Map<String, Value>>,
        cancel: &CancellationToken,
    ) -> Result<Value, Failure> {
        let (_, run_id) = self.binding(request).await?;
        if let Some(arguments) = &mut arguments {
            for value in arguments.values_mut() {
                expand(value, &request.input)?;
            }
        }
        let call = StepToolCall {
            session_id: request.session_id,
            run_id,
            server,
            tool,
            arguments,
            command_id: ToolCommandId::Independent(mint_uuid_v7().to_string()),
            cancel: cancel.clone(),
        };
        match self.tools.call_tool(call).await? {
            StepToolCallEnd::Answered { result } => {
                if result.get("isError").and_then(Value::as_bool) == Some(true) {
                    return Err("The hook tool reported a failure.".into());
                }
                if let Some(Value::Object(object)) = result.get("structuredContent") {
                    return Ok(Value::Object(object.clone()));
                }
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item.get("text")?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                read_answer(text.as_bytes())
            }
            StepToolCallEnd::Canceled => Err("The hook tool call was canceled.".into()),
            StepToolCallEnd::Failed { .. } => Err("The hook tool failed.".into()),
            StepToolCallEnd::Stopping => Err("The hook tool service stopped.".into()),
            StepToolCallEnd::Unknown => Err("The hook tool's answer was lost.".into()),
        }
    }
}

fn expand(value: &mut Value, input: &Map<String, Value>) -> Result<(), Failure> {
    match value {
        Value::String(text) => {
            let mut missing = false;
            let expanded = FIELD.replace_all(text, |captures: &Captures<'_>| {
                let mut parts = captures[1].split('.');
                let mut found = parts.next().and_then(|part| input.get(part));
                for part in parts {
                    found = found.and_then(|value| value.get(part));
                }
                match found {
                    Some(Value::String(value)) => value.clone(),
                    Some(value) => value.to_string(),
                    None => {
                        missing = true;
                        String::new()
                    }
                }
            });
            if missing {
                return Err("The hook names a field missing from its input.".into());
            }
            *text = expanded.into_owned();
        }
        Value::Array(items) => {
            for item in items {
                expand(item, input)?;
            }
        }
        Value::Object(items) => {
            for item in items.values_mut() {
                expand(item, input)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}
