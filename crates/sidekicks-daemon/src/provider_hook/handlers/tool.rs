//! A hook calls a tool over the session's standing connection and records its receipt
//! through the same dispatch that serves a workflow step.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::port::agent_hook::{AgentHookRequest, HookDispatch};
use sidekicks_workflow::engine::ports::tool_call::{StepToolCall, StepToolCallEnd, ToolCommandId};

use super::{Failure, HookServices, blocks, read_answer};

static FIELD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([^{}]+)\}").expect("a fixed field pattern"));

impl HookServices {
    /// Expands event fields and calls only the exact grant captured by this conversation.
    pub(super) async fn call_tool(
        &self,
        request: &AgentHookRequest,
        server: McpServerName,
        tool: McpToolName,
        mut arguments: Option<Map<String, Value>>,
        dispatch: HookDispatch,
    ) -> Result<Value, Failure> {
        let grant = request
            .tools
            .connection(&server, &tool)
            .ok_or("This conversation has no active grant for the hook’s server.")?;
        let (_, run_id) = Self::binding(&self.pool, request).await?;
        if let Some(expanded) = &request.expanded_arguments {
            arguments = Some(expanded.clone());
        } else if let Some(arguments) = &mut arguments {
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
            cancel: dispatch.cancel.clone(),
        };
        match self.tools.call_tool(call, &grant, dispatch).await? {
            StepToolCallEnd::Answered { result } => {
                if result.get("isError").and_then(Value::as_bool) == Some(true) {
                    return Err("The hook tool reported a failure.".into());
                }
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|item| item.get("text")?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                // Native hooks read text as stdout. A second representation must never
                // replace a denial there.
                let structured = result
                    .get("structuredContent")
                    .filter(|value| value.is_object());
                if let Some(denial) = structured.filter(|value| blocks(value)) {
                    return Ok(denial.clone());
                }
                let answer = read_answer(text.as_bytes())?;
                if blocks(&answer) || !answer.is_null() && request.expanded_arguments.is_some() {
                    return Ok(answer);
                }
                Ok(structured.cloned().unwrap_or(answer))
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
            let field = |path: &str| {
                let mut parts = path.split('.');
                let first = input.get(parts.next()?)?;
                parts.try_fold(first, |value, part| value.get(part))
            };
            if let Some(found) = FIELD.captures(text)
                && found
                    .get(0)
                    .is_some_and(|matched| matched.as_str() == text.as_str())
            {
                let resolved = field(&found[1])
                    .ok_or("The hook names a field missing from its input.")?
                    .clone();
                *value = resolved;
                return Ok(());
            }
            let mut missing = false;
            let expanded =
                FIELD.replace_all(text, |captures: &Captures<'_>| match field(&captures[1]) {
                    Some(Value::String(value)) => value.clone(),
                    Some(value) => value.to_string(),
                    None => {
                        missing = true;
                        String::new()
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
