//! Tools for working with an agent on another provider. The server advertises the same arguments
//! it checks on each call.

use std::time::Duration;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_provider::driver::native_helpers::{
    AGENT_CLOSE, AGENT_LIST, AGENT_MESSAGE, AGENT_RUN, AGENT_STOP, AGENT_WAIT, WORKFLOW_TOOL,
};

use super::gate::CallbackToolGate;
use super::group::AgentTool;
use super::session::ToolDescription;

/// Longest wait for an answer or a steer, so a caller can keep taking messages.
pub const AGENT_WAIT_MAX: Duration = Duration::from_secs(10);
/// Close the conversation after this much time with no caller turn or wait in flight.
pub const AGENT_CLOSE_IDLE: Duration = Duration::from_secs(15);

/// Starts a conversation by name, or a new task in one the caller already opened.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.check_target()))]
#[schemars(transform = require_target)]
pub struct AgentRunArguments {
    /// The agent's name, such as sidekicks:claude-reviewer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "String")]
    pub agent: Option<String>,
    /// Give an agent from an earlier `agent_run` in this session a new task in the same conversation.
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
    /// Reasoning effort override for this run. Omit to use the definition's own.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub effort: Option<ProviderToken>,
    /// A JSON Schema the agent's final answer must fit. `agent_wait` then returns that object as the
    /// output. Omit for a plain-text answer.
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
        if self.agent.is_some() == self.handle.is_some() {
            return Err(garde::Error::new("supply exactly one of agent or handle"));
        }
        Ok(())
    }
}

fn require_target(schema: &mut Schema) {
    schema.insert(
        "oneOf".to_owned(),
        json!([{"required":["agent"]},{"required":["handle"]}]),
    );
}

/// More words for a running or resting agent.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentMessageArguments {
    /// The handle `agent_run` returned.
    pub handle: String,
    /// Plain text, self-contained.
    pub message: MessageContent,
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
        body: r#"For a sidekick send {"task":"your complete request"} in input. For other tools send the input item."#,
    },
    CallbackToolGate::Level,
);

const HANDLE_EXAMPLE: &str = r#"{"handle": "h-3"}"#;

/// The six tools shared by providers that call agents across the bridge.
pub const TOOLS: [AgentTool; 6] = [
    AgentTool::of::<AgentRunArguments>(
        ToolDescription {
            name: AGENT_RUN,
            summary: "Start an agent that runs on another provider, by its name, with a first \
                      message. It answers at once with a handle. Get the answer with agent_wait.",
            body: r#"{"agent": "sidekicks:claude-reviewer", "message": "Review the diff on this branch for security problems. Report each finding with its file and line."}
{"agent": "sidekicks:claude-reviewer", "message": "List the files you would change.", "output_schema": {"type": "object", "properties": {"files": {"type": "array", "items": {"type": "string"}}}, "required": ["files"]}}

The agent reads only the message you send, never your conversation, so make it self-contained and say what to send back. It works at this session's permission level, and the person sees it under you. Its provider, account and model come from its saved definition. Set model or effort only when asked.

Stay with it until you have the answer. Once you have neither an agent_wait in flight nor a turn running for 15 seconds, the run is closed and its work stops."#,
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentMessageArguments>(
        ToolDescription {
            name: AGENT_MESSAGE,
            summary: "Send a message to an agent you started with agent_run. While it works, the \
                      message reaches it at its next step and steers what it is doing. After it has \
                      finished, the message starts a new turn in the same conversation, with its \
                      memory intact.",
            body: "{\"handle\": \"h-3\", \"message\": \"Also check the token refresh path.\"}\n\n\
                   Then call agent_wait for what it does with it.",
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentWaitArguments>(
        ToolDescription {
            name: AGENT_WAIT,
            summary: "Wait for an agent you started with agent_run and get what it has produced. \
                      Each call returns within 10 seconds with the agent still working and its \
                      output so far, or with how it ended and its answer.",
            body: "{\"handle\": \"h-3\"}\n\n\
                   While it is running, call agent_wait again. Between calls, do work that does not \
                   depend on its answer. Keep a wait in flight or a turn running until you have the \
                   answer. 15 seconds with neither closes the run. If the person steered or stopped \
                   the agent from its row, the result says so. Pass that on to whoever asked you.",
        },
        CallbackToolGate::Read,
    ),
    AgentTool::of::<AgentHandleArguments>(
        ToolDescription {
            name: AGENT_STOP,
            summary: "Stop what an agent you started is doing now. It keeps its conversation. \
                      agent_message gives it more work, agent_close ends it. Stopping never undoes \
                      anything it already did.",
            body: HANDLE_EXAMPLE,
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<AgentHandleArguments>(
        ToolDescription {
            name: AGENT_CLOSE,
            summary: "Close an agent you started once you no longer need it. Any work in progress \
                      stops and its conversation ends, so it can no longer be messaged.",
            body: HANDLE_EXAMPLE,
        },
        CallbackToolGate::Level,
    ),
    AgentTool::of::<EmptyPayload>(
        ToolDescription {
            name: AGENT_LIST,
            summary: "List the agents started with agent_run in this session that are still open.",
            body: "Get each one's handle, name, and whether it is running, finished, interrupted or failed.",
        },
        CallbackToolGate::Read,
    ),
];
