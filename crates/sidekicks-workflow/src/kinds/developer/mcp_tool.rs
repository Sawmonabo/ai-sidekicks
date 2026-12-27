//! Each item claims its own MCP receipt. Recovery follows that claim before considering a call.

use std::io::{self, Cursor, Write as _};
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use base64::write::EncoderStringWriter;
use futures::{TryFutureExt as _, stream};
use serde_json::{Map, Value, json};
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::document::WorkflowToolBinding;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use tokio::io::AsyncReadExt as _;
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;

use super::{Items, NodeKind, Parameters, StepContext, failed, read_step_timeout, step_timed_out};
use crate::engine::ports::PortError;
use crate::engine::ports::artifacts::StepArtifact;
use crate::engine::ports::tool_call::{
    StepToolCall, StepToolCallEnd, StepToolPreparation, StepToolTarget, ToolCommandId,
};
use crate::kinds::items::{attach, data_item, item_kind, publish};
use crate::kinds::step_context::process_failure;
use crate::kinds::{StepFailure, uncoded_step_error};

/// An agent may use this binding through the tool output instead of running a main step.
pub(crate) const KIND: &str = "developer.mcpTool";
const BINARY_FIELD: &str = "binaryField";
const MEDIA_CHUNK_BYTES: usize = 64 * 1024;

struct Request {
    binding: WorkflowToolBinding,
    call: StepToolCall,
    timeout: Option<(u64, Duration)>,
}

/// An external per-item call with a resumable tool receipt.
pub(super) fn kind() -> NodeKind {
    let mut kind = item_kind(
        KIND,
        "Call a tool on a registered MCP server.",
        "plug",
        json!([
            {"id":"tool","label":"Tool","type":"mcpTool","required":true},
            {"id":"arguments","label":"Arguments","type":"json"},
            super::super::timeout_param()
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

fn request(
    context: &StepContext,
    params: &Parameters,
    input: Value,
) -> Result<Request, StepFailure> {
    let binding: WorkflowToolBinding = serde_json::from_value(
        params.get("tool").cloned().unwrap_or_default(),
    )
    .map_err(|error| {
        let cause = sidekicks_ipc::redaction::RedactedError::new(&error);
        context.write_log(&format!("Could not read the MCP tool binding. {cause}"));
        failed("Choose a tool from an MCP server.")
    })?;
    let arguments = match params.get("arguments") {
        Some(Value::Object(arguments)) => Some(arguments.clone()),
        None if context.tool_call.is_some() => {
            let Value::Object(arguments) = input else {
                return Err(failed("Tool arguments must be an object."));
            };
            Some(arguments)
        }
        None => None,
        Some(_) => return Err(failed("Tool arguments must be an object.")),
    };
    let timeout = read_step_timeout(params.get("timeoutMs"))?
        .map(|limit| (limit, Duration::from_millis(limit)));
    let (run_id, command_id) = match context.tool_call.as_deref() {
        Some(caller) => (
            caller.run,
            caller.receipt.clone().map_or_else(
                || ToolCommandId::Independent(mint_uuid_v7().to_string()),
                ToolCommandId::Attached,
            ),
        ),
        None => (
            RunId::new(context.step.workflow_run_id.text().as_str())
                .expect("a workflow run id is a UUID"),
            ToolCommandId::Item {
                run_id: context.step.workflow_run_id,
                execution_index: context.step.execution_index.get(),
                item_index: context.item_index(),
            },
        ),
    };
    let call = StepToolCall {
        session_id: context.session_id,
        run_id,
        server: binding.binding.server_name().clone(),
        tool: McpToolName::new(binding.tool_name.as_str().to_owned()).map_err(failed)?,
        arguments,
        command_id,
        cancel: context.cancel.child_token(),
    };
    Ok(Request {
        binding,
        call,
        timeout,
    })
}

async fn run(context: &StepContext, params: &Parameters, input: Value) -> Items {
    let Request {
        binding,
        mut call,
        mut timeout,
    } = request(context, params, input)
        .map_err(|failure| failure.before_tool_receipt(context.recovering_tool))?;
    let cancel = call.cancel.clone();
    let target = StepToolTarget {
        caller: context.tool_call.as_deref(),
        step_cancel: &context.cancel,
        binding: &binding.binding,
        permission_level: context.permission_level,
        project: context.project,
        working_folder: &context.working_folder,
        place: context.place.as_ref(),
        environment_rows: &context.environment_rows,
        redaction: &context.redaction,
    };
    if context.recovering_tool
        && let Some(end) = timed(
            context
                .tool_calls
                .reattach(&call, target)
                .map_err(|error| process_failure(error).before_tool_receipt(true)),
            &mut timeout,
            &cancel,
            Option::as_ref,
        )
        .await?
    {
        return output(context, end).await;
    }
    loop {
        let prepared = context
            .capture_process(timed(
                context
                    .tool_calls
                    .prepare(&mut call, target)
                    .map_err(process_failure),
                &mut timeout,
                &cancel,
                |prepared| match prepared {
                    StepToolPreparation::Ready { .. } => None,
                    StepToolPreparation::Ended(end) => Some(end),
                },
            ))
            .await?;
        match prepared {
            StepToolPreparation::Ended(end) => return output(context, end).await,
            StepToolPreparation::Ready { action, dispatch } => {
                context.approve(action).await?;
                if let Some(end) = context
                    .capture_process(timed(
                        dispatch.map_err(process_failure),
                        &mut timeout,
                        &cancel,
                        Option::as_ref,
                    ))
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
    call: impl Future<Output = Result<T, StepFailure>>,
    timeout: &mut Option<(u64, Duration)>,
    cancel: &CancellationToken,
    end: impl FnOnce(&T) -> Option<&StepToolCallEnd>,
) -> Result<T, StepFailure> {
    if let Some((limit, budget)) = timeout {
        let started = tokio::time::Instant::now();
        tokio::pin!(call);
        if !budget.is_zero()
            && let Ok(answer) = tokio::time::timeout(*budget, &mut call).await
        {
            *budget = budget.saturating_sub(started.elapsed());
            return answer;
        }
        // Let the client's own cancellation race settle its receipt before the next item.
        cancel.cancel();
        let settled = call.await?;
        // An answer may already be committed while we wait to read it. Turning
        // that answer or an uncertain stop into a timeout could rerun the tool.
        return if matches!(
            end(&settled),
            Some(
                StepToolCallEnd::Answered { .. }
                    | StepToolCallEnd::Unknown
                    | StepToolCallEnd::Stopping
            )
        ) {
            Ok(settled)
        } else {
            Err(step_timed_out(*limit))
        };
    }
    call.await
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
        StepToolCallEnd::Unknown => {
            return Err(StepFailure::OutcomeUnknown(Box::new(uncoded_step_error(
                ToolCallEndCause::OUTCOME_UNKNOWN_WARNING.to_owned(),
            ))));
        }
        StepToolCallEnd::Canceled | StepToolCallEnd::Stopping => {
            if matches!(end, StepToolCallEnd::Stopping) {
                context.is_stopping.store(true, Ordering::Relaxed);
            }
            context.cancel.cancel();
            return Err(failed("The tool call was canceled."));
        }
    };
    let is_error = result.get("isError") == Some(&Value::Bool(true));
    let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) else {
        // The native result reader also accepts structured answers with no content list.
        if context.tool_call.is_some() {
            return Ok(vec![data_item(Value::Object(result))]);
        }
        return Err(failed("The tool returned no content list."));
    };
    if context.tool_call.is_none() && is_error {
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
    let attachments = content
        .iter_mut()
        .filter_map(|block| attachment(block, context.tool_call.is_some()));
    for (index, (fields, key)) in attachments.enumerate() {
        let Some(Value::String(data)) = fields.remove(key) else {
            return Err(failed("The tool omitted attachment data."));
        };
        let media_type = match fields.get("mimeType").and_then(Value::as_str) {
            Some(media_type) => media_type,
            None if key == "blob" => "application/octet-stream",
            None => return Err(failed("The tool omitted an attachment’s media type.")),
        };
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
        fields.insert(BINARY_FIELD.to_owned(), json!(field));
        attach(&mut item, field, file);
    }
    // A caller needs the native metadata and error blocks. Main steps pass only the data on.
    if context.tool_call.is_none() {
        result.retain(|key, _| matches!(key.as_str(), "content" | "structuredContent"));
    }
    item.json.0 = Value::Object(result);
    Ok(vec![item])
}

fn attachment(
    block: &mut Value,
    include_resources: bool,
) -> Option<(&mut Map<String, Value>, &'static str)> {
    match block.get("type")?.as_str()? {
        "image" | "audio" => Some((block.as_object_mut()?, "data")),
        "resource" if include_resources => {
            let resource = block.get_mut("resource")?.as_object_mut()?;
            if resource.get("text").is_some_and(Value::is_string) {
                return None;
            }
            Some((resource, "blob"))
        }
        _ => None,
    }
}

/// Restore the caller's native MCP blocks from this item's scrubbed files. A missing file,
/// canceled read or failed integrity check fails the call before any partial reply is sent.
pub(crate) async fn attached_reply(
    context: &StepContext,
    mut item: WorkflowItem,
) -> Result<Value, PortError> {
    let Some(files) = item.binary else {
        return Ok(item.json.0);
    };
    let content = item.json.0["content"]
        .as_array_mut()
        .ok_or("The tool returned no content list.")?;
    let mut buffer = vec![0; MEDIA_CHUNK_BYTES];
    for (fields, key) in content
        .iter_mut()
        .filter_map(|block| attachment(block, true))
    {
        let field = fields.remove(BINARY_FIELD);
        let file = field
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|field| files.as_map().get(field))
            .ok_or("The tool’s attachment is unavailable.")?;
        let mut stream = context
            .payloads
            .open(context.session_id, file.artifact_id)
            .await?;
        let length = base64::encoded_len(usize::try_from(stream.size)?, true)
            .ok_or("The tool’s attachment is too large.")?;
        let mut data = String::new();
        data.try_reserve_exact(length)?;
        let mut encoded = EncoderStringWriter::from_consumer(data, &STANDARD);
        loop {
            let count = tokio::select! {
                biased;
                () = context.cancel.cancelled() => return Err("The tool call was canceled.".into()),
                read = stream.reader.read(&mut buffer) => read?,
            };
            if count == 0 {
                break;
            }
            encoded.write_all(&buffer[..count])?;
        }
        fields.insert(key.to_owned(), Value::String(encoded.into_inner()));
    }
    Ok(item.json.0)
}

// Decode whole quartets in bounded chunks, without a second full-size copy of the response.
fn decode(data: String) -> impl tokio::io::AsyncRead + Unpin + Send {
    let bytes = stream::try_unfold((data, 0), |(data, offset)| async move {
        if data.len() == offset {
            return Ok::<_, io::Error>(None);
        }
        let end = (offset + MEDIA_CHUNK_BYTES).min(data.len());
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
