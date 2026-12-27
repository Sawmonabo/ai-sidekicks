//! The facts a driver declares about the daemon's agent tools: how its provider loads them, where
//! it takes their shared rules, how it waits on another session and what it does with a long call;
//! and the run a driver finds behind one call of them.

use serde::{Deserialize, Serialize};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::text::FreeFormText;
use strum::{IntoStaticStr, VariantArray};

use crate::driver::callback_tool::CallbackToolStanding;
use crate::driver::mcp_server::status::McpBindingLifetime;
use crate::port::tool_server_route::{ToolServerConversation, ToolServerOwner};

/// Tool that reads a single approved terminal excerpt.
pub const SHELL_READ: &str = "shell_read";
/// Tool that runs a command in a terminal the person can see.
pub const SHELL_RUN: &str = "shell_run";
/// Tool that collects output after the first wait.
pub const SHELL_WAIT: &str = "shell_wait";
/// Maximum number of rendered characters returned by a shell tool.
pub const SHELL_ANSWER_CHARACTERS: usize = 30_000;

/// How a provider loads the daemon's tools up front rather than behind its own tool search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentToolLoading {
    /// The provider loads a tool up front when the tool's listing carries `meta_key` in its
    /// `_meta`, set to `true`.
    MarkedOnListing {
        /// The `_meta` key that marks a tool loaded up front.
        meta_key: &'static str,
    },
    /// The provider defers only whole tool-server entries, so the tools loaded up front and the
    /// deferred ones ride separate entries.
    EntryPerLoading,
}

/// How a provider picks up a changed list of tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentToolChanges {
    /// Lists again on notification, including tools a page makes available mid-turn.
    Relist,
    /// Keeps the list until its conversation reopens, using fixed tools to access page tools.
    Reopen,
}

/// Where a provider takes the shared rules of the daemon's tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentToolInstructions {
    /// The rules go as the tool server's `instructions` on connection.
    OnConnection,
    /// The rules go as the conversation's developer instructions on start, cold resume and fork.
    OnConversation,
}

/// How a provider waits on another session for a tool call: the call held open until the awaited
/// session finishes or needs the person, or answered at once and its session woken then.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, VariantArray, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum AgentToolWait {
    /// The call is held open and answered with the awaited session's result.
    Held,
    /// The call is answered at once, and the waiting session is woken with a new turn.
    AnsweredThenWoken,
}

/// What happens to a call of the daemon's tools that runs past the provider's time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentToolLongCall {
    /// The provider moves the call to a background task of its own and delivers the answer itself.
    ProviderBackgrounds,
    /// The daemon answers the call with a task handle of its own and delivers the answer later.
    DaemonHandle,
}

/// The destination selected by the authenticated entry and its current registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum AgentToolTarget {
    /// A named daemon tool.
    Callback(String),
    /// A dynamic tool supplied by the current page.
    Page,
    /// A call through a configured server's proxy.
    Server(McpServerBindingRef),
}

/// Where the daemon admitted the call, independently of the provider's request metadata.
pub struct AgentToolRoute {
    /// The destination to check against the actual caller's grant.
    pub target: AgentToolTarget,
    /// The conversation authenticated by the spawn's entry.
    pub conversation: ToolServerConversation,
    /// The listener's owner. In-process calls have no listener.
    pub listener: Option<ToolServerOwner>,
    /// The original in-process opening, captured before the provider hands off the request.
    pub opening: Option<McpBindingLifetime>,
}

/// The run behind one call of the daemon's tools on the admitted conversation.
pub struct AgentToolCaller {
    /// The original run, payer and provider approval context.
    pub standing: CallbackToolStanding,
    /// The run whose turn made the call: the lead's running run, or a helper's child run.
    pub run_id: RunId,
    /// The provider's own id for the call, where its `_meta` carries one; the tool server names the
    /// call by its request id otherwise.
    pub tool_call_id: Option<ToolCallId>,
    /// The invocation's provider name for live progress before its server is known.
    pub opening_tool_name: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}
