//! Matching hook rows run in declaration order with bounded concurrency. The earliest
//! blocking result wins, otherwise the last answer reaches the provider.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{FuturesOrdered, StreamExt as _};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_mcp::client::dispatch::workflow_step::McpStepToolCaller;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::child_records::DaemonChildRecords;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::agent_hook::{AgentHookHandler, AgentHookRequest};
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_std::outbound_http::KeptOutboundClient;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Failure;
use super::command::Launch;

mod http;
mod model;
mod tool;

/// A single answer's maximum size. Commands and HTTP use the same bound.
pub(super) const OUTPUT_BYTES: usize = 1024 * 1024;
const PARALLEL_HANDLERS: usize = 12;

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

/// A single hook event and its execution context. Helper command mode has no daemon access.
pub(super) struct Event<'event> {
    /// Available only in the daemon, never in a helper command process.
    pub(super) daemon: Option<(&'event HookServices, &'event AgentHookRequest)>,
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
            let name = request
                .input
                .get("hook_event_name")
                .and_then(Value::as_str)
                .ok_or_else(|| DriverError::Internal("The hook has no event name.".into()))?;
            let cancel = request.cancel.child_token();
            let _guard = cancel.clone().drop_guard();
            let event = Event {
                daemon: Some((self, &request)),
                name,
                input: &request.input,
                working_folder: &request.working_folder,
                spawner: &self.spawner,
                cancel: cancel.clone(),
            };
            let run = event.answer(&request.handlers);
            tokio::pin!(run);
            tokio::select! {
                answer = &mut run => answer,
                () = self.stop.cancelled() => {
                    cancel.cancel();
                    run.await
                }
            }
            .map_err(DriverError::Internal)
        })
    }
}

impl Event<'_> {
    /// Runs matching handlers and gives the first block priority over any success.
    pub(super) async fn answer(&self, rows: &[JsonRecord]) -> Result<Value, Failure> {
        let mut last = Value::Null;
        let mut blocked = None;
        let mut failure = None;
        let mut remaining = rows.iter();
        let mut outcomes = FuturesOrdered::new();
        for row in remaining.by_ref().take(PARALLEL_HANDLERS) {
            outcomes.push_back(self.run(row));
        }
        while let Some(outcome) = outcomes.next().await {
            if let Some(row) = remaining.next() {
                outcomes.push_back(self.run(row));
            }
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

    async fn run(&self, handler: &JsonRecord) -> Result<Value, Failure> {
        if self.cancel.is_cancelled() {
            return Err("The hook was canceled.".into());
        }
        let row: Row = serde_json::from_value(serde_json::to_value(handler)?)?;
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
            _ => Duration::from_secs(600),
        };
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("The hook timeout is too large.")?;
        let cancel = self.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let run = self.dispatch(row.handler, &cancel, deadline);
        tokio::pin!(run);
        let outcome = tokio::select! {
            outcome = &mut run => outcome,
            () = tokio::time::sleep_until(deadline) => {
                cancel.cancel();
                run.await.and_then(|_| Err("The hook timed out.".into()))
            }
        };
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
                Ok(block(
                    self.name,
                    "The hook failed and its settings block this action.",
                ))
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
        let daemon = || {
            self.daemon
                .ok_or("Only commands can run in a helper hook file.")
        };
        let is_agent = matches!(handler, Handler::Agent { .. });
        match handler {
            Handler::Command { command, args } => {
                let launch = self.daemon.map(|(host, request)| Launch {
                    environment: &request.command_environment,
                    records: &host.records,
                });
                self.command(&command, args.as_deref(), launch, cancel)
                    .await
            }
            Handler::Http {
                url,
                headers,
                allowed_env_vars,
            } => {
                let (host, request) = daemon()?;
                tokio::select! {
                    () = cancel.cancelled() => Err("The HTTP hook was canceled.".into()),
                    answer = host.send_http(request, url, headers, &allowed_env_vars) => answer,
                }
            }
            Handler::McpTool {
                server,
                tool,
                input,
            } => {
                let (host, request) = daemon()?;
                host.call_tool(request, server, tool, input, cancel).await
            }
            Handler::Prompt { prompt, model } | Handler::Agent { prompt, model } => {
                let (host, request) = daemon()?;
                host.check_model(request, prompt, model, is_agent, cancel, deadline)
                    .await
            }
        }
    }
}

fn blocks(answer: &Value) -> bool {
    answer.get("decision").and_then(Value::as_str) == Some("block")
        || answer.get("continue").and_then(Value::as_bool) == Some(false)
        || answer
            .pointer("/hookSpecificOutput/permissionDecision")
            .and_then(Value::as_str)
            == Some("deny")
}

/// Formats a blocking decision in the form accepted for this event.
pub(super) fn block(event: &str, reason: &str) -> Value {
    if event == "PreToolUse" {
        json!({"hookSpecificOutput":{"hookEventName":event,"permissionDecision":"deny","permissionDecisionReason":reason}})
    } else {
        json!({"decision":"block","reason":reason})
    }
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
