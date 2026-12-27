//! How a driver reads the tool calls a session still holds in the background from its log, so a
//! resumed session knows which calls to follow or settle.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::event::declared_variants::{
    ToolActivityPayload, ToolCallBackgroundedPayload, ToolCallEndCause,
};
use sidekicks_contracts::event::envelope::EventOccurredAt;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;

/// The most held calls one session's read answers.
pub const HELD_TOOL_CALLS_READ_MAX: usize = 1024;

/// Bounded display facts only. The invocation body stays on the original event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldToolHeading {
    /// The driver's display word.
    pub word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The server's display label, when distinct from the tool.
    pub server: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The literal argument parts in their original order.
    pub parts: Option<BoundedVec<FreeFormText<EVENT_FIELD_MAX_LEN>, 1, EVENT_FIELD_MAX_LEN>>,
    /// A subject the opening could not supply.
    pub late_action: Option<ToolCallAction>,
}

/// A tool call its provider moved to the background, as the session's log holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldToolCall {
    /// The run the call belongs to.
    pub run_id: RunId,
    /// The newest binding of the nearest run up the call's provider subagent lineage that has
    /// one, which its close is appended on.
    pub binding_id: RuntimeBindingId,
    /// The provider's id of the call.
    pub tool_call_id: ToolCallId,
    /// The tool's name.
    pub tool_name: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The opening's heading with any details learned before the handoff.
    pub heading: HeldToolHeading,
    /// The provider's id of the background task the call became.
    pub task_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Whether the task outlives a restart of the background service.
    pub survives_restart: bool,
    /// When the call's opening was stored, for its duration; `None` when no opening reads.
    pub invoked_at: Option<EventOccurredAt>,
    /// Why the daemon settled the call with no result; `None` while the call is open.
    pub end_cause: Option<ToolCallEndCause>,
}

impl HeldToolCall {
    /// Join a handoff with its own invocation. A corrected tool identity cannot
    /// inherit another tool's server or arguments.
    pub fn from_backgrounded(
        moved: &ToolCallBackgroundedPayload,
        binding_id: RuntimeBindingId,
        opening: Option<ToolActivityPayload>,
        invoked_at: Option<EventOccurredAt>,
        end_cause: Option<ToolCallEndCause>,
    ) -> Self {
        let opening = opening.filter(|call| {
            call.session_id == moved.session_id
                && call.run_id == moved.run_id
                && call.tool_call_id.as_ref() == Some(&moved.tool_call_id)
                && call.tool_name == moved.tool_name
                && call
                    .mcp_server_label
                    .as_ref()
                    .zip(moved.mcp_server_label.as_ref())
                    .is_none_or(|(opened, handed)| opened == handed)
        });
        let invoked_at = opening.as_ref().and(invoked_at);
        let mut heading = HeldToolHeading {
            word: moved.tool_word.clone(),
            server: moved.mcp_server_label.clone(),
            parts: moved.tool_argument_summary.clone().flatten(),
            late_action: moved.action.clone(),
        };
        if let Some(call) = opening {
            let original = call
                .action
                .as_ref()
                .and_then(|action| action.subject.as_ref());
            let corrected = moved
                .action
                .as_ref()
                .and_then(|action| action.subject.as_ref());
            if original
                .zip(corrected)
                .is_none_or(|(before, after)| before == after)
            {
                heading.word = heading.word.or(call.tool_word);
                heading.server = heading.server.or(call.mcp_server_label);
                if moved.tool_argument_summary.is_none() {
                    heading.parts = call.tool_argument_summary;
                }
            }
        }
        Self {
            run_id: moved.run_id,
            binding_id,
            tool_call_id: moved.tool_call_id.clone(),
            tool_name: moved.tool_name.clone(),
            heading,
            task_id: moved.task_id.clone(),
            survives_restart: moved.survives_restart,
            invoked_at,
            end_cause,
        }
    }
}

/// The session logs' held calls, registered through a `PortRegistration`.
pub trait HeldToolCallReads: Send + Sync {
    /// `session_id`'s held calls, newest first and at most [`HELD_TOOL_CALLS_READ_MAX`]: each
    /// call moved to the background with no close after it, and each whose last close ended it
    /// with no result and names why, each with the newest binding of the nearest run up its
    /// provider subagent lineage that has one. Fails when the log cannot be read.
    fn read_held_tool_calls(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Vec<HeldToolCall>, Box<dyn Error + Send + Sync>>>;
}
