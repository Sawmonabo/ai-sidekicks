//! Handlers the daemon runs when a provider has no native event or handler of its own.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;

use crate::driver::contract::error::DriverError;

/// The daemon registers its hook runner once, shared by all providers and agent runs.
pub type AgentHookPort = Arc<PortRegistration<Arc<dyn AgentHookHandler>>>;

/// One occurrence of a saved event. Only matching handlers that need the daemon are included.
pub struct AgentHookRequest {
    /// Session that owns the agent.
    pub session_id: SessionId,
    /// Provider and account on whose behalf the hook runs.
    pub provider: ProviderId,
    /// Account to charge for a model response.
    pub provider_account_id: ProviderAccountId,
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
