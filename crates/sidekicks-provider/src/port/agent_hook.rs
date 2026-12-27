//! Handlers the daemon runs when a provider has no native event or handler of its own.

use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_platforms::{ChildTreeOutput, RegularFileOpen, open_regular_file};
use sidekicks_std::port_registration::PortRegistration;
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::driver::contract::error::DriverError;
use crate::port::tool_server_route::FrontedConnection;

/// The daemon registers its hook runner once, shared by all providers and agent runs.
pub type AgentHookPort = Arc<PortRegistration<Arc<dyn AgentHookHandler>>>;

/// A provider's local handler selected from the private file approved for this event.
pub enum AgentCommand {
    /// A native row. The provider interprets the original output and exit status.
    Native(Box<Command>),
    /// A set of commands the event's agent owns, subject to the saved matchers.
    Handlers {
        /// This agent's declared handlers.
        hooks: AgentHooks,
        /// The provider's shell and status handling on the machine running the command.
        shell: fn(&str) -> Command,
        /// Classifies replies when the runner must select a single result.
        classify: fn(&str, &ChildTreeOutput) -> AgentCommandResult,
        /// Whether the shared provider row blocks when a command fails.
        blocks_failure: bool,
    },
}

/// The provider's interpretation of one command's exit status and output.
pub enum AgentCommandResult {
    /// The command completed without stopping the action.
    Continue,
    /// A valid denial or stop request.
    Block,
    /// The command failed or its answer was invalid for this event.
    Failed,
}

/// Select a local command on the provider's machine, before starting an async runtime.
pub type AgentCommandSelector =
    fn(&Path, &str, &Map<String, Value>) -> io::Result<Option<AgentCommand>>;

/// The owner is included in the approved path so an unrelated event needs no file access.
#[derive(Clone, Copy)]
pub enum AgentCommandScope {
    /// Only the conversation's lead.
    Lead,
    /// A named helper.
    Helpers,
}

impl AgentCommandScope {
    /// The hook runner accepts one bounded JSON document on each input.
    pub const MAX_FILE_BYTES: usize = MAX_MESSAGE_BYTES;

    fn prefix(self) -> &'static str {
        match self {
            Self::Lead => "lead-",
            Self::Helpers => "helpers-",
        }
    }

    /// Bind the owner, read limit and file contents to the approved command.
    pub fn file_name(self, bytes: &[u8]) -> String {
        format!(
            "{}{}-{}.json",
            self.prefix(),
            bytes.len(),
            blake3::hash(bytes)
        )
    }

    /// Return no bytes for a different owner. Refuse a changed file or any nonregular file.
    /// All checks and the bounded read apply to a single open handle.
    pub fn read(self, file: &Path) -> io::Result<Option<Vec<u8>>> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid agent command file.");
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid)?;
        let Some(rest) = name.strip_prefix(self.prefix()) else {
            return Ok(None);
        };
        let size = rest
            .split_once('-')
            .and_then(|(size, _)| size.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        if size > Self::MAX_FILE_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The hook file is too large. Shorten the saved commands.",
            ));
        }
        let parent = file
            .parent()
            .filter(|_| file.is_absolute())
            .ok_or_else(invalid)?;
        let RegularFileOpen::Opened(opened) = open_regular_file(parent, Path::new(name))? else {
            return Err(invalid());
        };
        if opened.metadata()?.len() != size {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        opened.take(size + 1).read_to_end(&mut bytes)?;
        if name != self.file_name(&bytes) {
            return Err(invalid());
        }
        Ok(Some(bytes))
    }
}

/// A blocking decision in the format the provider expects for this event.
pub fn block(event: &str, reason: &str) -> Value {
    let reason = if reason.trim().is_empty() {
        "A hook blocked this action."
    } else {
        reason
    };
    match event {
        "PreToolUse" => json!({"hookSpecificOutput": {
            "hookEventName":event, "permissionDecision":"deny", "permissionDecisionReason":reason
        }}),
        "PermissionRequest" => json!({"hookSpecificOutput": {
            "hookEventName":event, "decision":{"behavior":"deny","message":reason}
        }}),
        "SessionStart" | "PreCompact" | "PostCompact" => {
            json!({"continue":false,"stopReason":reason})
        }
        _ => json!({"decision":"block","reason":reason}),
    }
}

type ToolGrants = BTreeMap<String, Weak<dyn FrontedConnection>>;

/// The grants held by this event's conversation when the driver received it.
pub struct AgentHookTools(BTreeMap<String, ToolGrants>);

impl AgentHookTools {
    /// Captures only the servers named by matching tool handlers. A later replacement
    /// of the same name cannot answer an earlier event.
    pub fn capture(
        handlers: &[JsonRecord],
        connection: impl Fn(&str, &str) -> Option<Weak<dyn FrontedConnection>>,
    ) -> Self {
        let mut grants = Self(BTreeMap::new());
        for handler in handlers {
            let fields = handler.as_map();
            if fields.get("type").and_then(|value| value.0.as_str()) == Some("mcp_tool")
                && let Some(name) = fields.get("server").and_then(|value| value.0.as_str())
                && let Some(tool) = fields.get("tool").and_then(|value| value.0.as_str())
                && let Some(grant) = connection(name, tool)
            {
                grants
                    .0
                    .entry(name.to_owned())
                    .or_default()
                    .insert(tool.to_owned(), grant);
            }
        }
        grants
    }

    /// A sibling handler on the same server cannot lend its own tool grant.
    pub fn connection(
        &self,
        name: &McpServerName,
        tool: &McpToolName,
    ) -> Option<Arc<dyn FrontedConnection>> {
        self.0.get(name.as_str())?.get(tool.as_str())?.upgrade()
    }
}

/// One occurrence of a saved event. Only matching handlers that need the daemon are included.
pub struct AgentHookRequest {
    /// Session that owns the agent.
    pub session_id: SessionId,
    /// The emitting run, captured even for an event delivered just after it ends.
    pub run_id: Option<RunId>,
    /// The conversation's binding, shared with its native helpers.
    pub binding_id: Option<RuntimeBindingId>,
    /// The emitting conversation's own tool connections.
    pub tools: AgentHookTools,
    /// Arguments the provider has expanded for a single tool hook. Never substitute
    /// event fields into these values a second time.
    pub expanded_arguments: Option<Map<String, Value>>,
    /// Provider and account on whose behalf the hook runs.
    pub provider: ProviderId,
    /// The account that admitted the event, including after a queued wait.
    pub provider_account_id: ProviderAccountId,
    /// Whether that account still owns this occurrence on its original conversation.
    pub is_current: Arc<dyn Fn(&ProviderAccountId) -> bool + Send + Sync>,
    /// Agent's active model.
    pub model: String,
    /// Folder where the event occurred.
    pub working_folder: PathBuf,
    /// The provider's command environment after project overrides and credential filtering.
    pub command_environment: Arc<[(String, String)]>,
    /// Matching handlers in declaration order.
    pub handlers: Vec<JsonRecord>,
    /// The provider's event object, including the event name.
    pub input: Map<String, Value>,
    /// Canceled if the provider drops the request.
    pub cancel: CancellationToken,
}

/// A handler waiting for a worker or a private model process must still be
/// authorized when that worker is ready to start the action.
#[derive(Clone)]
pub struct HookDispatch {
    /// Original account for attribution, including work already sent.
    pub account: ProviderAccountId,
    /// The handler's cancellation and timeout share the event's lifetime.
    pub cancel: CancellationToken,
    /// Deadline set when the handler started, before any preparation.
    pub deadline: Instant,
    is_current: Arc<dyn Fn(&ProviderAccountId) -> bool + Send + Sync>,
    verify_binding: Arc<dyn Fn() -> BoxFuture<'static, Result<(), DriverError>> + Send + Sync>,
}

impl HookDispatch {
    /// Recheck the stored owner after an asynchronous wait, then the live
    /// admission again in case it changed during the read.
    pub async fn verify(&self) -> Result<(), DriverError> {
        self.check()
            .map_err(|reason| DriverError::Internal(reason.into()))?;
        tokio::select! {
            biased;
            () = self.cancelled_or_expired() => {}
            result = (self.verify_binding)() => result?,
        }
        self.check()
            .map_err(|reason| DriverError::Internal(reason.into()))
    }

    /// Refuse a displaced or expired request at the last point before dispatch.
    pub fn check(&self) -> Result<(), &'static str> {
        if Instant::now() >= self.deadline {
            return Err("The hook timed out.");
        }
        check_authority(&self.cancel, (self.is_current)(&self.account))
    }

    /// Wake a blocked check or guest write when the original deadline or caller ends it.
    pub(crate) async fn cancelled_or_expired(&self) {
        tokio::select! {
            () = self.cancel.cancelled() => (),
            () = tokio::time::sleep_until(self.deadline) => (),
        }
    }
}

impl AgentHookRequest {
    /// Bind one handler's deadline to the original provider admission.
    pub fn dispatch(
        &self,
        cancel: &CancellationToken,
        deadline: Instant,
        verify_binding: impl Fn() -> BoxFuture<'static, Result<(), DriverError>> + Send + Sync + 'static,
    ) -> HookDispatch {
        HookDispatch {
            account: self.provider_account_id.clone(),
            cancel: cancel.clone(),
            deadline,
            is_current: Arc::clone(&self.is_current),
            verify_binding: Arc::new(verify_binding),
        }
    }

    /// Reject work that outlived its provider request or the grant that produced it.
    pub fn check_authority(&self) -> Result<(), &'static str> {
        check_authority(&self.cancel, (self.is_current)(&self.provider_account_id))
    }
}

fn check_authority(cancel: &CancellationToken, current: bool) -> Result<(), &'static str> {
    if cancel.is_cancelled() {
        return Err("The hook was canceled.");
    }
    if !current {
        return Err("The hook’s conversation or account changed.");
    }
    Ok(())
}

/// Answers saved hook events the provider delegates to the daemon.
pub trait AgentHookHandler: Send + Sync {
    /// Returns the first blocking answer, otherwise the last answer. An execution error surfaces.
    fn fire(&self, request: AgentHookRequest) -> BoxFuture<'_, Result<Value, DriverError>>;
}

/// The handlers of this event in declaration order, filtered by tool or event-specific matcher.
/// A malformed pattern fails the hook before any command is run.
pub fn matching_handlers(
    hooks: &AgentHooks,
    event: &str,
    input: &Map<String, Value>,
) -> Result<Vec<JsonRecord>, DriverError> {
    let mut handlers = Vec::new();
    let Some((_, groups)) = hooks
        .as_map()
        .iter()
        .find(|(name, _)| name.as_str() == event)
    else {
        return Ok(handlers);
    };
    let field = match event {
        "SubagentStart" | "SubagentStop" => "agent_type",
        "SessionStart" => "source",
        "SessionEnd" | "Interrupt" => "reason",
        "PreCompact" | "PostCompact" => "trigger",
        "Notification" => "notification_type",
        _ => "tool_name",
    };
    let name = input.get(field).and_then(Value::as_str);
    for group in groups {
        if let Some(pattern) = group.matcher.as_deref()
            && !matches!(pattern, "" | "*")
        {
            let Some(name) = name else { continue };
            let matches = if pattern
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '|'))
            {
                pattern.split('|').any(|candidate| candidate == name)
            } else {
                regex::Regex::new(pattern)
                    .map_err(|error| DriverError::Internal(Box::new(error)))?
                    .is_match(name)
            };
            if !matches {
                continue;
            }
        }
        handlers.extend_from_slice(group.hooks.as_slice());
    }
    Ok(handlers)
}
