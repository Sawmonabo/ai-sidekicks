//! Each item claims its own MCP receipt. Recovery follows that claim before considering a call.

use std::io::{self, Cursor};
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::stream;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::document::WorkflowToolBinding;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;

use super::{Items, NodeKind, Parameters, StepContext, failed, read_step_timeout, step_timed_out};
use crate::engine::ports::PortError;
use crate::engine::ports::artifacts::StepArtifact;
use crate::engine::ports::tool_call::{
    StepToolCall, StepToolCallEnd, StepToolPreparation, StepToolTarget, ToolCommandId,
};
use crate::kinds::StepFailure;
use crate::kinds::items::{attach, data_item, item_kind, publish};
use crate::kinds::step_context::process_failure;

/// An agent may use this binding through the tool output instead of running a main step.
pub(crate) const KIND: &str = "developer.mcpTool";

/// An external per-item call with a resumable tool receipt.
pub(super) fn kind() -> NodeKind {
    let mut kind = item_kind(
        KIND,
        "Call a tool on a registered MCP server.",
        "plug",
        json!([
            {"id":"tool","label":"Tool","type":"mcpTool","required":true},
            {"id":"arguments","label":"Arguments","type":"json"},
            {"id":"timeoutMs","label":"Timeout (ms)","type":"number"}
        ]),
        WorkflowNodeSideEffects::External,
        |context, params, item| Box::pin(run(context, params, item.json.0)),
    );
    kind.spec.outputs = serde_json::from_value(json!([
        {"id":"outputs/main/0","type":"main","label":"Out"},
        {"id":"outputs/tool/0","type":"tool","label":"tool"}
    ]))
    .expect("the MCP tool's outputs read");
    kind.spec
        .capabilities
        .as_mut()
        .expect("item capabilities")
        .resumable = true;
    kind
}

async fn run(context: &StepContext, params: &Parameters, input: Value) -> Items {
    let binding: WorkflowToolBinding =
        serde_json::from_value(params.get("tool").cloned().unwrap_or_default())
            .map_err(|_| failed("Choose a tool from an MCP server."))?;
    let arguments = match params.get("arguments") {
        Some(Value::Object(arguments)) => Some(arguments.clone()),
        None if context.is_tool_call => Some(
            serde_json::from_value(input)
                .map_err(|_| failed("Tool arguments must be an object."))?,
        ),
        None => None,
        Some(_) => return Err(failed("Tool arguments must be an object.")),
    };
    let mut timeout = read_step_timeout(params.get("timeoutMs"))?
        .map(|limit| (limit, Duration::from_millis(limit)));
    let cancel = context.cancel.child_token();
    let run = context.step.workflow_run_id.text();
    let mut call = StepToolCall {
        session_id: context.session_id,
        run_id: RunId::new(run.as_str()).expect("a workflow run id is a UUID"),
        server: binding.binding.server_name().clone(),
        tool: McpToolName::new(binding.tool_name.as_str().to_owned()).map_err(failed)?,
        arguments,
        command_id: if context.is_tool_call {
            ToolCommandId::Independent(mint_uuid_v7().to_string())
        } else {
            ToolCommandId::Item {
                run_id: context.step.workflow_run_id,
                execution_index: context.step.execution_index.get(),
                item_index: context.item_index(),
            }
        },
        cancel: cancel.clone(),
    };
    let target = StepToolTarget {
        binding: &binding.binding,
        permission_level: context.permission_level,
        project: context.project,
        working_folder: &context.working_folder,
        place: context.place.as_ref(),
        environment_rows: &context.environment_rows,
        redaction: &context.redaction,
    };
    if !context.is_tool_call
        && context.is_continuing
        && let Some(end) = timed(
            context.tool_calls.reattach(&call, target),
            &mut timeout,
            &cancel,
        )
        .await?
    {
        return output(context, end).await;
    }
    loop {
        let prepared = context
            .capture_process(timed(
                context.tool_calls.prepare(&mut call, target),
                &mut timeout,
                &cancel,
            ))
            .await?;
        match prepared {
            StepToolPreparation::Ended(end) => return output(context, end).await,
            StepToolPreparation::Ready { action, dispatch } => {
                context.approve(action).await?;
                if let Some(end) = context
                    .capture_process(timed(dispatch, &mut timeout, &cancel))
                    .await?
                {
                    return output(context, end).await;
                }
            }
        }
    }
}

// Opening and dispatch share one deadline across reapprovals. Waiting for the person is free.
async fn timed<T>(
    call: impl Future<Output = Result<T, PortError>>,
    timeout: &mut Option<(u64, Duration)>,
    cancel: &CancellationToken,
) -> Result<T, StepFailure> {
    if let Some((limit, budget)) = timeout {
        let started = tokio::time::Instant::now();
        tokio::pin!(call);
        if !budget.is_zero()
            && let Ok(answer) = tokio::time::timeout(*budget, &mut call).await
        {
            *budget = budget.saturating_sub(started.elapsed());
            return answer.map_err(process_failure);
        }
        // Let the client's own cancellation race settle its receipt before the next item.
        cancel.cancel();
        call.await.map_err(process_failure)?;
        return Err(step_timed_out(*limit));
    }
    call.await.map_err(process_failure)
}

async fn output(context: &StepContext, end: StepToolCallEnd) -> Items {
    let mut result = match end {
        StepToolCallEnd::Answered { result } => result,
        StepToolCallEnd::Failed { error } => {
            return Err(failed(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("The tool call failed."),
            ));
        }
        StepToolCallEnd::Unknown => return Err(failed("The tool call’s outcome is unknown.")),
        StepToolCallEnd::Canceled | StepToolCallEnd::Stopping => {
            if matches!(end, StepToolCallEnd::Stopping) {
                context.is_stopping.store(true, Ordering::Relaxed);
            }
            context.cancel.cancel();
            return Err(failed("The tool call was canceled."));
        }
    };
    let mut content = match result.remove("content") {
        Some(Value::Array(content)) => content,
        _ => return Err(failed("The tool returned no content list.")),
    };
    if result.get("isError") == Some(&Value::Bool(true)) {
        let reason = content
            .iter()
            .filter_map(|block| block.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if reason.trim().is_empty() {
            return Err(failed("The tool returned an error."));
        }
        return Err(failed(reason));
    }
    let mut item = data_item(Value::Null);
    let mut index = 0;
    for block in &mut content {
        if !matches!(
            block.get("type").and_then(Value::as_str),
            Some("image" | "audio")
        ) {
            continue;
        }
        let Value::String(data) = block["data"].take() else {
            return Err(failed("The tool omitted attachment data."));
        };
        let media_type = block
            .get("mimeType")
            .and_then(Value::as_str)
            .ok_or_else(|| failed("The tool omitted an attachment’s media type."))?;
        let field = format!("data_{index}");
        let file = publish(
            context,
            StepArtifact {
                name: field.clone(),
                media_type: context.redaction.scrub(media_type).into_owned(),
                saved: false,
                source: super::scrubbed(context, decode(data)),
            },
        )
        .await?;
        block["binaryField"] = json!(field);
        block
            .as_object_mut()
            .expect("a media block is an object")
            .remove("data");
        attach(&mut item, field, file);
        index += 1;
    }
    let mut body = Map::new();
    body.insert("content".to_owned(), Value::Array(content));
    if let Some(value) = result.remove("structuredContent") {
        body.insert("structuredContent".to_owned(), value);
    }
    item.json.0 = Value::Object(body);
    Ok(vec![item])
}

// Decode whole quartets in bounded chunks, without a second full-size copy of the response.
fn decode(data: String) -> impl tokio::io::AsyncRead + Unpin + Send {
    let bytes = stream::try_unfold((data, 0), |(data, offset)| async move {
        if data.len() == offset {
            return Ok::<_, io::Error>(None);
        }
        let end = (offset + 64 * 1024).min(data.len());
        let chunk = &data.as_bytes()[offset..end];
        if end < data.len() && chunk.contains(&b'=') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid attachment padding.",
            ));
        }
        let decoded = STANDARD
            .decode(chunk)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Some((Cursor::new(decoded), (data, end))))
    });
    StreamReader::new(Box::pin(bytes))
}
