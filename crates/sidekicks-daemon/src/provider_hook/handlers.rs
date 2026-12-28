//! Matching hook rows run in declaration order with bounded concurrency. The earliest
//! blocking result wins, otherwise the last answer reaches the provider.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{self, StreamExt as _};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_mcp::client::dispatch::workflow_step::McpStepToolCaller;
use sidekicks_platforms::{ChildTreeOutput, Spawner};
use sidekicks_provider::driver::child_records::DaemonChildRecords;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::agent_hook::{
    AgentCommandResult, AgentHookHandler, AgentHookRequest, HookDispatch,
};
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_std::outbound_http::KeptOutboundClient;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Failure;
use super::command::FileAnswer;

mod http;
mod model;
mod tool;

pub(super) use sidekicks_provider::port::agent_hook::block;

/// A single answer's maximum size. Commands and HTTP use the same bound.
pub(super) const OUTPUT_BYTES: usize = 1024 * 1024;
/// Also bounds a hook's connection attempt. A shorter row deadline wins.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
const PARALLEL_HANDLERS: usize = 12;
const FAILURE_BLOCK: &str = "The hook failed and its settings block this action.";

/// Host services available to hooks only through a driver's authenticated invocation.
pub(crate) struct HookServices {
    /// Registered drivers. A weak reference avoids retaining their hook port.
    pub(crate) providers: Weak<ProviderRegistry>,
    /// The same account guards used for regular session starts.
    pub(crate) accounts: Arc<dyn SessionAccountStarts>,
    /// The binding and account registry.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The daemon's MCP client and receipt writer.
    pub(crate) tools: McpStepToolCaller,
    /// The shared HTTP settings, without redirects.
    pub(crate) http: KeptOutboundClient,
    /// The daemon's spawner thread.
    pub(crate) spawner: Spawner,
    /// Durable records of started children.
    pub(crate) records: Arc<dyn DaemonChildRecords>,
    /// The stop of the daemon's work.
    pub(crate) stop: CancellationToken,
}

/// The local command path has only a shell, with no access to daemon services.
#[derive(Clone, Copy)]
pub(super) enum HookContext<'event> {
    /// An authenticated request on a conversation's tool route.
    Daemon(&'event HookServices, &'event Arc<AgentHookRequest>),
    /// A private file of this provider's commands.
    Local(fn(&str) -> tokio::process::Command),
}

/// A single hook event and its execution context.
pub(super) struct Event<'event> {
    /// Where the handlers run.
    pub(super) context: HookContext<'event>,
    /// The event as named on the provider wire.
    pub(super) name: &'event str,
    /// The original object supplied by the provider.
    pub(super) input: &'event Map<String, Value>,
    /// Where the event occurred.
    pub(super) working_folder: &'event Path,
    /// The one thread that launches children.
    pub(super) spawner: &'event Spawner,
    /// Shared by every matching handler.
    pub(super) cancel: CancellationToken,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Handler {
    Command {
        command: String,
        args: Option<Vec<String>>,
    },
    Http {
        url: String,
        headers: Option<BTreeMap<String, String>>,
        #[serde(rename = "allowedEnvVars", default)]
        allowed_env_vars: Vec<String>,
    },
    McpTool {
        server: McpServerName,
        tool: McpToolName,
        input: Option<Map<String, Value>>,
    },
    Prompt {
        prompt: String,
        model: Option<String>,
    },
    Agent {
        prompt: String,
        model: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    timeout: Option<u64>,
    on_failure: Option<String>,
    #[serde(flatten)]
    handler: Handler,
}

impl AgentHookHandler for HookServices {
    fn fire(&self, request: AgentHookRequest) -> BoxFuture<'_, Result<Value, DriverError>> {
        Box::pin(async move {
            let request = Arc::new(request);
            request
                .check_authority()
                .map_err(|reason| DriverError::Internal(reason.into()))?;
            let name = request
                .input
                .get("hook_event_name")
                .and_then(Value::as_str)
                .ok_or_else(|| DriverError::Internal("The hook has no event name.".into()))?;
            let cancel = request.cancel.child_token();
            let _guard = cancel.clone().drop_guard();
            let event = Event {
                context: HookContext::Daemon(self, &request),
                name,
                input: &request.input,
                working_folder: &request.working_folder,
                spawner: &self.spawner,
                cancel: cancel.clone(),
            };
            let run = event.answer(&request.handlers);
            tokio::pin!(run);
            let answer = tokio::select! {
                answer = &mut run => answer,
                () = self.stop.cancelled() => {
                    cancel.cancel();
                    run.await
                }
            }
            .map_err(DriverError::Internal)?;
            Self::verify_binding(&self.pool, &request).await?;
            request
                .check_authority()
                .map_err(|reason| DriverError::Internal(reason.into()))?;
            Ok(answer)
        })
    }
}

impl HookServices {
    /// Commands on a genuine start or close can precede a binding. Once
    /// either identity exists, it must still belong to this conversation.
    async fn verify_binding(
        pool: &DatabaseReadPool,
        request: &AgentHookRequest,
    ) -> Result<(), DriverError> {
        if request.run_id.is_some() || request.binding_id.is_some() {
            Self::binding(pool, request)
                .await
                .map_err(DriverError::Internal)?;
        }
        Ok(())
    }

    /// Keep the original storage lookup available to a queued handler.
    pub(super) fn dispatch(
        &self,
        request: &Arc<AgentHookRequest>,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> HookDispatch {
        let pool = Arc::clone(&self.pool);
        let source = Arc::clone(request);
        request.dispatch(cancel, deadline, move || {
            let pool = Arc::clone(&pool);
            let source = Arc::clone(&source);
            Box::pin(async move { Self::verify_binding(&pool, &source).await })
        })
    }
}

impl Event<'_> {
    async fn answer(&self, rows: &[JsonRecord]) -> Result<Value, Failure> {
        let mut last = Value::Null;
        let mut blocked = None;
        let mut failure = None;
        let mut outcomes = stream::iter(0..rows.len())
            .map(|index| self.run(&rows[index]))
            .buffered(PARALLEL_HANDLERS);
        while let Some(outcome) = outcomes.next().await {
            match outcome {
                Ok(answer) if blocks(&answer) => {
                    blocked.get_or_insert(answer);
                }
                Ok(answer) => last = answer,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if self.cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        if let Some(answer) = blocked {
            if let Some(error) = failure {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "A second hook failed while the operation was blocked"
                );
            }
            return Ok(answer);
        }
        failure.map_or(Ok(last), Err)
    }

    fn read_row(&self, handler: &JsonRecord) -> Result<(Row, Instant), Failure> {
        let row: Row = serde_json::from_value(serde_json::to_value(handler)?).map_err(|error| {
            // A deserialization error can quote a command, prompt or header.
            tracing::debug!(category = ?error.classify(), "invalid saved agent hook");
            "The saved agent hook could not be read."
        })?;
        let timeout = match (row.timeout, self.name, &row.handler) {
            (Some(seconds), "SessionEnd", _) => Duration::from_secs(seconds.min(60)),
            (Some(seconds), _, _) => Duration::from_secs(seconds),
            (None, "SessionEnd", _) => Duration::from_millis(1500),
            (None, _, Handler::Prompt { .. }) => Duration::from_secs(30),
            (None, _, Handler::Agent { .. }) => Duration::from_secs(60),
            (None, "UserPromptSubmit" | "PreModelSwitch" | "PostModelSwitch", _) => {
                Duration::from_secs(30)
            }
            (None, "MessageDisplay", _) => Duration::from_secs(10),
            _ => DEFAULT_TIMEOUT,
        };
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("The hook timeout is too large.")?;
        Ok((row, deadline))
    }

    /// Preserve the original status, output and error streams of the first command
    /// that stops processing, or the last match if none do. Codex applies the decision.
    pub(super) async fn file_answer(
        &self,
        handlers: &[JsonRecord],
        raw: &[u8],
        classify: fn(&str, &ChildTreeOutput) -> AgentCommandResult,
        blocks_failure: bool,
    ) -> Result<FileAnswer, Failure> {
        let mut commands = stream::iter(0..handlers.len())
            .map(|index| self.file_command(&handlers[index], raw))
            .buffered(PARALLEL_HANDLERS);
        let mut blocked = None;
        let mut last = FileAnswer::Skip;
        while let Some(outcome) = commands.next().await {
            let (blocking, result) = outcome?;
            if blocked.is_some() {
                continue;
            }
            // A single command with the same failure policy as the enclosing row
            // needs no local parsing. The provider can read the original reply.
            let needs_decision = handlers.len() > 1 || (blocks_failure && !blocking);
            let decision = match &result {
                Ok(output) if needs_decision => classify(self.name, output),
                Ok(_) => AgentCommandResult::Continue,
                Err(_) => AgentCommandResult::Failed,
            };
            let answer = match result {
                Ok(output) => FileAnswer::Completed(output),
                Err(error) => FileAnswer::Failed(error),
            };
            match decision {
                AgentCommandResult::Block => blocked = Some(answer),
                AgentCommandResult::Failed if blocking => blocked = Some(answer),
                // A different command set the row's failure policy. Do not apply it
                // to a command whose own policy lets this action continue.
                AgentCommandResult::Failed if blocks_failure => last = FileAnswer::Skip,
                AgentCommandResult::Failed | AgentCommandResult::Continue => last = answer,
            }
        }
        Ok(blocked.unwrap_or(last))
    }

    async fn file_command(
        &self,
        handler: &JsonRecord,
        raw: &[u8],
    ) -> Result<(bool, Result<ChildTreeOutput, Failure>), Failure> {
        let (row, deadline) = self.read_row(handler)?;
        let Handler::Command { command, args } = row.handler else {
            return Err("Only commands can run from a private hook file.".into());
        };
        let cancel = self.cancel.child_token();
        let run = self.collect_command(&command, args.as_deref(), &cancel, deadline, raw.to_vec());
        let result = before_deadline(run, &cancel, deadline).await;
        Ok((row.on_failure.as_deref() == Some("block"), result))
    }

    async fn run(&self, handler: &JsonRecord) -> Result<Value, Failure> {
        if self.cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        let (row, deadline) = self.read_row(handler)?;
        let cancel = self.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let run = self.dispatch(row.handler, &cancel, deadline);
        let outcome = before_deadline(run, &cancel, deadline).await;
        match outcome {
            Err(error) if row.on_failure.as_deref() == Some("continue") => {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "A hook failed and its settings allow the action to continue"
                );
                Ok(Value::Null)
            }
            Err(error)
                if row.on_failure.as_deref() == Some("block") && !self.cancel.is_cancelled() =>
            {
                tracing::warn!(
                    error = &*error as &(dyn std::error::Error + 'static),
                    "A hook blocked the action after failing"
                );
                Ok(block(self.name, FAILURE_BLOCK))
            }
            other => other,
        }
    }

    async fn dispatch(
        &self,
        handler: Handler,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        let daemon = || match self.context {
            HookContext::Daemon(host, request) => Ok((host, request)),
            HookContext::Local(_) => Err("Only commands can run in a helper hook file."),
        };
        if let HookContext::Daemon(_, request) = self.context {
            request.check_authority()?;
        }
        if cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        let is_agent = matches!(handler, Handler::Agent { .. });
        match handler {
            Handler::Command { command, args } => {
                self.command(&command, args.as_deref(), cancel, deadline)
                    .await
            }
            Handler::Http {
                url,
                headers,
                allowed_env_vars,
            } => {
                let (host, request) = daemon()?;
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err("The HTTP hook was canceled.".into()),
                    answer = host.send_http(request, url, headers, &allowed_env_vars, host.dispatch(request, cancel, deadline)) => answer,
                }
            }
            Handler::McpTool {
                server,
                tool,
                input,
            } => {
                let (host, request) = daemon()?;
                host.call_tool(
                    request,
                    server,
                    tool,
                    input,
                    host.dispatch(request, cancel, deadline),
                )
                .await
            }
            Handler::Prompt { prompt, model } | Handler::Agent { prompt, model } => {
                let (host, request) = daemon()?;
                host.check_model(request, prompt, model, is_agent, cancel, deadline)
                    .await
            }
        }
    }
}

// A timed-out command must finish cleanup before the wrapper can leave.
async fn before_deadline<T>(
    run: impl Future<Output = Result<T, Failure>>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<T, Failure> {
    tokio::pin!(run);
    tokio::select! {
        biased;
        () = tokio::time::sleep_until(deadline) => {
            cancel.cancel();
            run.await.and_then(|_| Err("The hook timed out.".into()))
        }
        result = &mut run => result,
    }
}

fn blocks(answer: &Value) -> bool {
    answer.get("decision").and_then(Value::as_str) == Some("block")
        || answer.get("continue").and_then(Value::as_bool) == Some(false)
        || answer
            .pointer("/hookSpecificOutput/permissionDecision")
            .and_then(Value::as_str)
            == Some("deny")
        || answer
            .pointer("/hookSpecificOutput/decision/behavior")
            .and_then(Value::as_str)
            == Some("deny")
}

/// Reads a hook answer as structured output or a plain message.
pub(super) fn read_answer(bytes: &[u8]) -> Result<Value, Failure> {
    let text = std::str::from_utf8(bytes)?.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    if text.starts_with('{') {
        return Ok(Value::Object(serde_json::from_str(text)?));
    }
    Ok(json!({"systemMessage":text}))
}
