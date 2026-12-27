//! The groups the daemon's own agent tools ride in: which tools each holds, whether a provider
//! loads them up front or defers them, and which of their calls a cancel can stop. Each tool list
//! the server answers a spawn is built from the groups its provider gets.

use futures::future::BoxFuture;
use garde::Validate;
use rmcp::model::{CallToolRequestParams, JsonObject};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sidekicks_contracts::jsonrpc::issue::{IssuePathSegment, received_issues};
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::schema::{ListedSchemaError, ReceivedCheckError, listed_schema_for};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::attachment::check_received;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::agent_tools::{
    AgentToolChanges, AgentToolLoading, AgentToolLongCall,
};
use sidekicks_provider::driver::callback_tool::{CallbackExecution, CallbackToolStanding};
use sidekicks_provider::driver::native_helpers::{AGENT_LIST, BRIDGE_TOOLS};

use crate::tools::gate::CallbackToolGate;
use crate::tools::session::{ToolDescription, ask, remind, send, start, stop, wait};

/// The session tools whose calls can stop waiting when their caller cancels.
const CANCELABLE_SESSION_TOOLS: &[&str] = &[
    send::DESCRIPTION.name,
    start::DESCRIPTION.name,
    stop::DESCRIPTION.name,
    ask::DESCRIPTION.name,
    wait::DESCRIPTION.name,
    super::shell::LIST,
    super::shell::READ,
    super::shell::RUN,
    super::shell::WAIT,
    super::tasks::OUTPUT,
];

/// One of the daemon's own agent tools: what the model reads about it, how it is gated, and its
/// arguments as a listing shows them and as a call's are checked.
#[derive(Clone, Copy, Debug)]
pub struct AgentTool {
    /// The tool's name and description.
    pub description: ToolDescription,
    /// When this tool loads in a provider listing.
    pub loading: ToolGroupLoading,
    /// How a call to it is gated.
    pub gate: CallbackToolGate,
    /// How the executor handles withdrawal after approval.
    pub withdrawal: CallbackExecution,
    /// Its arguments' schema as its listing carries it.
    pub listed_schema: fn() -> Result<Value, ListedSchemaError>,
    /// The first fault the received check finds in a call's arguments, `None` when it takes them;
    /// fails where the check cannot be built.
    pub received_fault: fn(&JsonObject) -> Result<Option<String>, ReceivedCheckError>,
}

/// When a provider loads a group's tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolGroupLoading {
    /// In the model's tool listing from the start.
    UpFront,
    /// Held back until the model searches for them.
    Deferred,
}

impl ToolGroupLoading {
    /// The entry on which this provider exposes this loading group.
    pub(super) fn server(self, descriptor: &ProviderDescriptor) -> &'static str {
        use sidekicks_provider::tool_server_name::{
            DAEMON_DEFERRED_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAME,
        };
        if descriptor.agent_tool_loading == AgentToolLoading::EntryPerLoading
            && self == Self::Deferred
        {
            DAEMON_DEFERRED_TOOL_SERVER_NAME
        } else {
            DAEMON_TOOL_SERVER_NAME
        }
    }
}

/// Browser tools for one session. The loading policy belongs to each group in the list.
pub trait BrowserTools: Send + Sync {
    /// The fixed browser tools offered to agents, before the provider and session filters.
    fn builtins(&self) -> &'static [SessionCallbackTool];

    /// The two page-tool stand-ins load at the start. Other browser tools stay deferred.
    fn loading(&self, name: &str) -> ToolGroupLoading;

    /// Lists the session's built-ins and its current page tools or their two stand-ins.
    fn list(
        &self,
        session: SessionId,
        changes: AgentToolChanges,
    ) -> BoxFuture<'_, Result<Vec<rmcp::model::Tool>, CallbackToolPortError>>;

    /// Bind a listed call to the selected page before approval. An absent tool
    /// returns None and a failed page lookup returns its error.
    fn admit<'a>(
        &'a self,
        session: SessionId,
        changes: AgentToolChanges,
        request: &'a CallToolRequestParams,
        standing: CallbackToolStanding,
    ) -> BoxFuture<'a, Result<Option<CallbackToolStanding>, CallbackToolPortError>>;
}

/// A group of agent tools a session is offered together.
#[derive(Clone, Debug)]
pub struct AgentToolGroup {
    /// The group's tools, in listing order.
    pub tools: Vec<AgentTool>,
    /// When the provider loads them.
    pub loading: ToolGroupLoading,
}

impl AgentTool {
    /// The tool described by `description` and gated by `gate`, whose arguments are a `T`.
    pub const fn of<T: JsonSchema + DeserializeOwned + Validate<Context = ()> + 'static>(
        description: ToolDescription,
        gate: CallbackToolGate,
    ) -> Self {
        Self {
            description,
            loading: ToolGroupLoading::UpFront,
            gate,
            withdrawal: CallbackExecution::Complete,
            listed_schema: listed_schema_for::<T>,
            received_fault: received_fault::<T>,
        }
    }

    /// Withdrawal belongs to just one owner after approval.
    pub(super) fn execution(&self, request: &CallToolRequestParams) -> CallbackExecution {
        let name = self.description.name;
        // A waiting call must retire its durable registration before it answers withdrawal.
        let waiting = request
            .arguments
            .as_ref()
            .is_some_and(|arguments| wait::registers_wait(name, arguments));
        if name == super::bridge::ATTACHED_TOOL.description.name
            || (name != AGENT_LIST && BRIDGE_TOOLS.contains(&name))
            || waiting
        {
            CallbackExecution::Settle
        } else if CANCELABLE_SESSION_TOOLS.contains(&name) {
            CallbackExecution::Cancelable
        } else {
            self.withdrawal
        }
    }

    /// The tool as a spawn offers it and a listing shows it: its name, its whole description and
    /// its arguments' schema.
    pub fn callback_tool(&self) -> SessionCallbackTool {
        let schema = (self.listed_schema)()
            .expect("each listed schema writes, as the daemon's listing test shows");
        SessionCallbackTool {
            name: self.description.name.to_owned(),
            description: self.description.text(),
            input_schema: schema
                .as_object()
                .cloned()
                .expect("a session tool's arguments are an object, so its schema is one"),
        }
    }
}

impl AgentToolGroup {
    /// Applies the same provider choices at spawn and listing time. Only a provider that
    /// receives daemon handles gets the tools for reading and canceling them.
    pub fn session(offered: &[AgentTool], descriptor: Option<&ProviderDescriptor>) -> Self {
        let own_wake_up_tool = descriptor.and_then(|driver| driver.own_wake_up_tool);
        let handles = descriptor
            .is_some_and(|driver| driver.agent_tool_long_call == AgentToolLongCall::DaemonHandle);
        let tools = offered
            .iter()
            .copied()
            .filter(|tool| {
                own_wake_up_tool.is_none() || tool.description.name != remind::DESCRIPTION.name
            })
            .chain(handles.then_some(super::tasks::TOOLS).into_iter().flatten())
            .collect();
        Self {
            tools,
            loading: ToolGroupLoading::UpFront,
        }
    }

    /// Tools the listener can list after provider, host and role selection.
    pub(super) fn admitted(
        offered: &[AgentTool],
        descriptor: &ProviderDescriptor,
        listing: &sidekicks_provider::driver::native_helpers::BridgeListing,
    ) -> Self {
        let mut group = Self::session(offered, Some(descriptor));
        group.tools.retain(|tool| {
            listing
                .callbacks
                .iter()
                .any(|name| name == tool.description.name)
        });
        if listing.workflow.is_some() {
            group.tools.push(super::bridge::ATTACHED_TOOL);
        }
        group
    }

    /// Splits the offered tools after all provider and session filters have run.
    pub fn split_by_loading(mut self) -> [Self; 2] {
        let (up_front, deferred) = self
            .tools
            .into_iter()
            .partition(|tool| tool.loading == ToolGroupLoading::UpFront);
        self.tools = up_front;
        let deferred = Self {
            tools: deferred,
            loading: ToolGroupLoading::Deferred,
        };
        [self, deferred]
    }
}

// The first fault `T`'s received check finds in `arguments`, led by the field it is in.
fn received_fault<T>(arguments: &JsonObject) -> Result<Option<String>, ReceivedCheckError>
where
    T: JsonSchema + DeserializeOwned + Validate<Context = ()> + 'static,
{
    let json = serde_json::to_vec(arguments).expect("MCP arguments are JSON values");
    let Err(refused) = check_received::<T>(&json, Vec::new()) else {
        return Ok(None);
    };
    Ok(received_issues(refused)?.into_iter().next().map(|issue| {
        let field = issue
            .path
            .into_iter()
            .map(|segment| match segment {
                IssuePathSegment::Member(name) => name,
                IssuePathSegment::Index(index) => index.get().to_string(),
            })
            .collect::<Vec<_>>()
            .join(".");
        if field.is_empty() {
            issue.message
        } else {
            format!("{field}: {}", issue.message)
        }
    }))
}
