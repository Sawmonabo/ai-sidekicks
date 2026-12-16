//! Developer steps work in the run’s checkout or through its session services.

use crate::engine::ports::artifacts::ArtifactSource;
use futures::stream;
use sidekicks_contracts::workflow::run::step::record::WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP;
use std::future::Future;
use std::io::{self, Cursor};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::io::StreamReader;

use super::items::{Items, Parameters, failed, item_spec, text};
use super::step_context::{read_step_timeout, step_timed_out};
use super::{NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use sidekicks_workspace::git::process::GitRunner;

pub(crate) mod callback_tool;
pub(crate) mod git;
pub(crate) mod http;
pub(crate) mod mcp_tool;
mod repo_diff;
mod run_tests;

/// Repository steps, service calls and the app tool an agent can use.
pub(super) fn kinds(git: GitRunner) -> [NodeKind; 6] {
    [
        git::kind(git.clone()),
        repo_diff::kind(git),
        run_tests::kind(),
        http::kind(),
        mcp_tool::kind(),
        callback_tool::kind(),
    ]
}

fn repository_kind(
    id: &str,
    description: &str,
    icon: &str,
    params: Value,
    effects: WorkflowNodeSideEffects,
    executor: impl NodeExecutor + 'static,
) -> NodeKind {
    let mut spec = item_spec(id, description, icon, params, effects);
    spec.capabilities
        .as_mut()
        .expect("a per-item step declares its capabilities")
        .repository = true;
    NodeKind {
        spec,
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(executor),
    }
}

fn repository_parameter() -> Value {
    json!({"id": "path", "type": "path", "label": "Repo", "default": ".", "required": true,
        "help": "Use . for the run’s checkout."})
}

fn required_text<'a>(
    params: &'a Parameters,
    key: &str,
    default: &'a str,
) -> Result<&'a str, StepFailure> {
    let value = text(params, key, default)?;
    if value.trim().is_empty() {
        return Err(failed(format!("The {key} is required.")));
    }
    Ok(value)
}

/// The HTTP client drops its request on cancellation. Tool calls signal their own dispatch first.
async fn bounded(
    context: &StepContext,
    params: &Parameters,
    work: impl Future<Output = Items>,
) -> Items {
    let timeout = read_step_timeout(params.get("timeoutMs"))?;
    tokio::select! {
        biased;
        ()=context.cancel.cancelled()=>Err(failed("The request was canceled.")),
        answer=async {
            if let Some(limit)=timeout {
                tokio::time::timeout(Duration::from_millis(limit),work).await.unwrap_or_else(|_|Err(step_timed_out(limit)))
            }else{
                work.await
            }
        }=>answer,
    }
}

fn scrubbed(
    context: &StepContext,
    reader: impl AsyncRead + Unpin + Send + 'static,
) -> ArtifactSource {
    // Scrub before publishing, including a credential reflected across two network chunks.
    let chunks = stream::try_unfold(
        Some((reader, context.redaction.stream())),
        |state| async move {
            let Some((mut reader, mut scrubber)) = state else {
                return Ok::<_, io::Error>(None);
            };
            let mut bytes = vec![0_u8; WORKFLOW_STEP_PAYLOAD_INLINE_BYTE_CAP];
            let count = reader.read(&mut bytes).await?;
            if count == 0 {
                return Ok(Some((Cursor::new(scrubber.finish()), None)));
            }
            let scrubbed = scrubber.push(&bytes[..count]);
            Ok(Some((Cursor::new(scrubbed), Some((reader, scrubber)))))
        },
    );
    ArtifactSource::Stream {
        reader: Box::new(StreamReader::new(Box::pin(chunks))),
        size: None,
    }
}
