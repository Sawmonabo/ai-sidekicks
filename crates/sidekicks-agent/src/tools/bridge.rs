//! Tools for working with an agent on another provider. The server advertises the same arguments
//! it checks on each call.

use std::time::Duration;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_provider::driver::native_helpers::{
    AGENT_CLOSE, AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, AGENT_STOP, AGENT_WAIT, WORKFLOW_TOOL,
};

use super::gate::CallbackToolGate;
use super::group::AgentTool;
use super::session::ToolDescription;

/// Longest wait for an answer or a steer, so a caller can keep taking messages.
pub const AGENT_WAIT_MAX: Duration = Duration::from_secs(10);

/// Starts a saved or general-purpose subagent, or assigns another task to an open one.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.check_target()))]
#[schemars(transform = require_target)]
pub struct AgentRunArguments {
    /// One saved subagent reference. Supply exactly one of agent, provider or handle.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "String")]
    pub agent: Option<String>,
    /// A different provider's id for a general-purpose subagent without a saved role.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub provider: Option<ProviderId>,
    /// Give a subagent from an earlier `agent_run` a new task in the same conversation.
    /// Use its handle to change `output_schema`. To only say more, use `agent_message`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "String")]
    pub handle: Option<String>,
    /// Give a concrete, self-contained task and say what to send back.
    pub message: MessageContent,
    /// Model override for this run. Omit unless the person asked for one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub model: Option<ProviderToken>,
    /// Reasoning effort override for this run. Omit to use the target's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub effort: Option<ProviderToken>,
    /// A JSON Schema for the answer returned by `agent_wait`. Omit for a plain-text answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "Map<String, Value>")]
    pub output_schema: Option<Map<String, Value>>,
}

impl AgentRunArguments {
    fn check_target(&self) -> garde::Result {
        if !matches!(
            (&self.agent, &self.provider, &self.handle),
            (Some(_), None, None) | (None, Some(_), None) | (None, None, Some(_))
        ) {
            return Err(garde::Error::new(
                "supply exactly one of agent, provider or handle",
            ));
        }
        Ok(())
    }
}

fn require_target(schema: &mut Schema) {
    schema.insert(
        "oneOf".to_owned(),
        json!([{"required":["agent"]},{"required":["provider"]},{"required":["handle"]}]),
    );
}

/// A message to one conversation. Only a handle grants the caller any control.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| {
    if arguments.handle.is_some() == arguments.recipient.is_some() {
        return Err(garde::Error::new("supply exactly one of handle or recipient"));
    }
    Ok(())
}))]
#[schemars(transform = require_recipient)]
pub struct AgentMessageArguments {
    /// The handle `agent_run` returned.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "String")]
    pub handle: Option<String>,
    /// A message-only reference from `agent_list` or a received message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ChildHandle")]
    pub recipient: Option<ChildHandle>,
    /// Plain text, self-contained.
    pub message: MessageContent,
}

fn require_recipient(schema: &mut Schema) {
    schema.insert(
        "oneOf".to_owned(),
        json!([{"required":["handle"]},{"required":["recipient"]}]),
    );
}

/// Reads one agent's output, waiting at most the server's limit.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentWaitArguments {
    /// The handle `agent_run` returned.
    pub handle: String,
    /// How long to wait in seconds. A longer wait is cut to 10. Omit to wait the full 10.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "u64")]
    pub timeout_seconds: Option<u64>,
}

/// The target of a stop or close.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentHandleArguments {
    /// The handle `agent_run` returned.
    pub handle: String,
}

/// One tool call on a specific workflow agent's connection.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkflowToolArguments {
    /// One target from this connection's list.
    pub target: String,
    /// An agent takes a task. A Code or MCP tool receives an item.
    pub input: Map<String, Value>,
}

/// Only a workflow step with at least one target gets this tool.
pub const ATTACHED_TOOL: AgentTool = AgentTool::of::<WorkflowToolArguments>(
    ToolDescription {
        name: WORKFLOW_TOOL,
        summary: "Call a tool attached to this workflow step and wait for its result.",
        body: concat!(
            r#"For a subagent send {"task":"your complete request"} in input. "#,
            "For other tools send the input item.",
        ),
    },
    CallbackToolGate::Level,
);

const HANDLE_EXAMPLE: &str = r#"{"handle": "h-3"}"#;

/// The six tools shared by providers that call agents across the bridge.
pub const TOOLS: [AgentTool; 6] = [
    AgentTool::of::<AgentRunArguments>(
        ToolDescription {
            name: AGENT_RUN,
            summary: "Start a subagent on another provider when requested or configured. \
                      Use your native subagent tools for ordinary delegation. For another task \
                      in an existing conversation, use its handle.",
            body: concat!(
                "Choose one saved reference (agent), another provider's id (provider), or an ",
                "open handle. A provider id uses that provider's defaults. A saved reference ",
                "uses its own binding. Set model or effort only when asked.\n\n",
                r#"{"handle":"h-3","message":"List files to change.","output_schema":{"#,
                r#""type":"array","items":{"type":"string"}}}"#,
                "\n\nSend a self-contained task. The subagent receives only your message. ",
                "Use the returned handle with agent_wait for the answer. Work continues ",
                "between waits and after your turn ends. Use agent_stop to interrupt it ",
                "or agent_close to end its conversation.",
            ),
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentMessageArguments>(
        ToolDescription {
            name: AGENT_MESSAGE,
            summary: "Send one message to an existing participant. Use your own subagent's handle \
                      or a recipient from agent_list. Use native messaging within your own provider \
                      conversation. An idle independent agent can take another turn.",
            body: "{\"handle\": \"h-3\", \"message\": \"Also check the token refresh path.\"}\n\n\
                   Only a handle allows agent_wait. To reply to a peer, supply its recipient \
                   instead of a handle. A reply is optional.",
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentWaitArguments>(
        ToolDescription {
            name: AGENT_WAIT,
            summary: "Wait for a subagent you started with agent_run and get what it has produced. \
                      Each call returns within 10 seconds with the agent still working and its \
                      output so far, or with how it ended and its answer.",
            body: "{\"handle\": \"h-3\"}\n\n\
                   A wait can return early while the subagent keeps working. Continue your own \
                   work without waiting for its answer. Call agent_wait again when you need \
                   an update. If the person steered or stopped \
                   the agent from its row, the result says so. Pass that on to whoever asked you.",
        },
        CallbackToolGate::Read,
    ),
    AgentTool::of::<AgentHandleArguments>(
        ToolDescription {
            name: AGENT_STOP,
            summary: "Stop what a subagent you started is doing now. It keeps its conversation. \
                      agent_message gives it more work, agent_close ends it. Stopping never undoes \
                      anything it already did.",
            body: HANDLE_EXAMPLE,
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentHandleArguments>(
        ToolDescription {
            name: AGENT_CLOSE,
            summary: "Close a subagent you no longer need. Any work in progress \
                      stops and its conversation ends, so it can no longer be messaged.",
            body: HANDLE_EXAMPLE,
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<EmptyPayload>(
        ToolDescription {
            name: AGENT_LIST,
            summary: "List your open subagents and participants you can message.",
            body: "Use a handle for your own subagent. A recipient works only with agent_message.",
        },
        CallbackToolGate::Read,
    ),
];
