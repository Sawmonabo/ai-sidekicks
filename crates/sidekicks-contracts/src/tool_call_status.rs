//! The status line under a running tool call: the provider's own words for its progress, live and
//! keyed per call, never stored.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::mcp::server::McpServerName;
use crate::method::methods;
use crate::provider::tool_call::ToolCallId;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest status line, in code points: the size of the longest one-line text a provider
    /// reports.
    pub const TOOL_CALL_STATUS_MAX_LEN: usize = 512;
}

/// The session whose tool calls' status lines an `agent.toolCall.status.subscribe` subscription
/// follows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentToolCallStatusSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
}

/// One invocation, including the task id it uses when handed off. Several servers in
/// the same run can receive the same provider call id.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ToolCallStatusKey {
    /// The original run, including a helper's own child run when it made the call.
    pub run_id: RunId,
    /// The provider's id on the opening row.
    pub tool_call_id: ToolCallId,
    /// The transcript handoff id, never the server's remote task handle.
    pub task_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The server the provider called, when known before handoff.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpServerName")]
    pub opening_server: Option<McpServerName>,
    /// The exact provider name from the invocation while the server label is pending.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub opening_tool_name: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

/// One tool call's status line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ToolCallStatusUpdate {
    /// The call this line belongs to.
    pub call: ToolCallStatusKey,
    /// True for a held line replayed to a new subscriber.
    pub is_replay: bool,
    /// The call's newest status line, or `null` to clear it.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<TOOL_CALL_STATUS_MAX_LEN>>")]
    pub status: Option<FreeFormText<TOOL_CALL_STATUS_MAX_LEN>>,
}

methods! {
    /// The status lines of a session's running tool calls.
    pub const TOOL_CALL_STATUS_METHOD_DESCRIPTORS = [
        /// Each running tool call's newest status line, one value per call.
        AgentToolCallStatusSubscribe = subscription "agent.toolCall.status.subscribe" {
            mutating: false,
            params: AgentToolCallStatusSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ToolCallStatusUpdate,
            refusals: [SessionNotFound],
        },
    ];
}

/// The TypeScript module of the tool calls' status lines.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "tool-call-status",
    doc: "The status line under a running tool call: the provider's own words for its progress, \
          live and keyed per call, never stored.",
    definitions: &[
        Definition::read::<AgentToolCallStatusSubscribeRequest>(),
        Definition::read::<ToolCallStatusKey>(),
        Definition::read::<ToolCallStatusUpdate>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&TOOL_CALL_STATUS_METHOD_DESCRIPTORS],
};
