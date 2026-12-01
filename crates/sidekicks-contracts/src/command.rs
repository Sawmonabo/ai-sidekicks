//! The shell commands an agent started: one live list, and the acts stop, background, write and end
//! input; the background act also moves a provider's own helper the agent waits on. The provider
//! decides how a command runs. Every list frame carries the whole running set, because a
//! subscriber composing deltas could hold a command the provider has already dropped. Output
//! arrives on the same subscription as it prints and is never stored; the stored
//! `agent.command.ended` event settles a row after a reload.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::tree::ChildHandle;
use crate::event::declared_variants::with_machine_content_descriptor;
use crate::event::envelope::{
    SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::NullPayload;
use crate::provider::tool_call::ToolCallId;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::{SafeInt, SafeSignedInt};
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{NonEmptyText, branded_text};
use crate::wire::{False, True};

ts_constants! {
    /// The longest command id the daemon accepts.
    pub const COMMAND_ID_MAX_LEN: usize = 256;
}

branded_text! {
    /// The daemon's id for one running command, opaque to every client.
    pub struct CommandId(1..=COMMAND_ID_MAX_LEN);
}

/// A git or ssh prompt open on a command, in the prompt's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandPrompt {
    /// The prompt's words.
    pub text: NonEmptyText,
}

/// One running command in a session, as every device draws its row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire carries each switch as its own boolean member"
)]
pub struct RunningCommand {
    /// The command.
    pub command_id: CommandId,
    /// The run that started it.
    pub run_id: RunId,
    /// The command as the agent ran it.
    pub name: NonEmptyText,
    /// When it started.
    #[garde(dive)]
    pub started_at: WireInstant,
    /// True only while the provider holds the agent's turn on this command.
    pub waiting_in_foreground: bool,
    /// True while the session's provider offers to move this waited-on command to the background,
    /// its output held until the command ends; only then does the row carry `Move to background`.
    pub can_move_to_background: bool,
    /// True when the command can take typed input for its whole run, so its row has an input line.
    pub accepts_input: bool,
    /// True while the daemon reads from the system that the command is blocked reading its input.
    pub waiting_for_input: bool,
    /// True while the command's terminal has echo off, as at a password prompt, so the input line
    /// masks what is typed; read from the terminal's settings, a Windows console's input mode, or
    /// an open prompt's kind, whether or not the command is waiting.
    pub echo_off: bool,
    /// A git or ssh prompt open on the command; absent otherwise.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CommandPrompt")]
    pub prompt: Option<CommandPrompt>,
}

/// `agent.command.subscribe`: the session whose running commands the subscription follows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
}

/// One frame of the running-commands subscription: the whole set in start order (an empty set
/// takes the list away), or a piece of one command's output as it printed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AgentCommandSubscribeFrame {
    /// The whole running set; a command appears at most once.
    Commands {
        /// The session.
        #[garde(skip)]
        session_id: SessionId,
        /// The commands, in start order.
        #[garde(dive)]
        commands: UniqueList<RunningCommand, 0, { usize::MAX }>,
    },
    /// A piece of one command's output.
    Output {
        /// The session.
        #[garde(skip)]
        session_id: SessionId,
        /// The command.
        #[garde(skip)]
        command_id: CommandId,
        /// The output as it printed.
        #[garde(skip)]
        data: String,
    },
}

/// `agent.command.stop`: stops one running command. The agent receives one short message naming it,
/// never a bare failure; `Stop all commands` sends this once per running command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandStopRequest {
    /// The session.
    pub session_id: SessionId,
    /// The command.
    pub command_id: CommandId,
}

/// The provider acknowledged the command's stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandStopResponse {
    /// The command.
    pub command_id: CommandId,
    /// True once the provider acknowledged the stop.
    pub stopped: True,
}

/// What `agent.command.background` moves: a running command the agent waits on, or a provider's
/// own helper the agent waits on, named as the session's agent tree names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AgentCommandBackgroundTarget {
    /// A running command the agent waits on, sent only where its entry reads
    /// `canMoveToBackground`.
    Command {
        /// The command.
        command_id: CommandId,
    },
    /// A provider's own helper the agent waits on: Ctrl+B in the helper's transcript.
    Helper {
        /// The run it runs in.
        run_id: RunId,
        /// Its handle.
        child_handle: ChildHandle,
    },
}

/// `agent.command.background`: moves a command or a helper the agent is waiting on to the
/// background, so the agent's turn continues; a command's output then streams into its row.
/// Where the session's provider moves neither, the control does not exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandBackgroundRequest {
    /// The session.
    pub session_id: SessionId,
    /// The command or the helper.
    pub target: AgentCommandBackgroundTarget,
}

/// The command or the helper no longer holds the agent's turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandBackgroundResponse {
    /// The command or the helper the request named.
    pub target: AgentCommandBackgroundTarget,
    /// Always false.
    pub waiting_in_foreground: False,
}

/// `agent.command.write`: typed input, `End input`, or both, for a command that takes input or has
/// a prompt open, whether or not it is waiting. `text` goes to the command or answers its prompt,
/// and `endOfInput` then ends its input as end of file does on a terminal, or answers an open
/// prompt with nothing. A write carries text, the end of input, or both.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    if request.text.is_some() || request.end_of_input == Some(true) {
        Ok(())
    } else {
        Err(garde::Error::new("a write carries text, the end of input, or both"))
    }
}))]
#[schemars(transform = add_write_carries_something_rule)]
pub struct AgentCommandWriteRequest {
    /// The session.
    pub session_id: SessionId,
    /// The command.
    pub command_id: CommandId,
    /// The typed text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub text: Option<NonEmptyText>,
    /// Whether the input ends after the text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub end_of_input: Option<bool>,
}

/// States in the schema that a write carries text, the end of input, or both.
fn add_write_carries_something_rule(schema: &mut schemars::Schema) {
    schema.insert(
        "anyOf".into(),
        serde_json::json!([
            { "type": "object", "properties": { "text": {} }, "required": ["text"] },
            {
                "type": "object",
                "properties": { "endOfInput": { "const": true } },
                "required": ["endOfInput"],
            },
        ]),
    );
}

/// How a command ended: it finished, it failed or the provider stopped it, or the person stopped
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CommandEnding {
    /// It finished.
    Finished,
    /// It failed, or the provider stopped it.
    Failed,
    /// The person stopped it.
    EndedByPerson,
}

with_machine_content_descriptor! {
    /// The `agent.command.ended` payload: one command's ending, which takes the epoch stamp. A
    /// provider's summary of a command it stopped itself is the event's body, only on a `failed`
    /// ending.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[garde(custom(|payload: &Self, (): &()| {
        if payload.content_length.is_none() || payload.ending == CommandEnding::Failed {
            Ok(())
        } else {
            Err(garde::Error::new("only a failed ending carries the provider's summary"))
        }
    }))]
    #[schemars(extend(
        "dependentRequired" = epoch_stamp_dependent_required(),
        "if" = { "properties": { "contentLength": true }, "required": ["contentLength"] },
        "then" = { "properties": { "ending": { "const": "failed" } } },
    ))]
    pub struct AgentCommandEndedPayload {
        /// The session.
        pub session_id: SessionId,
        /// The run.
        pub run_id: RunId,
        /// The command.
        pub command_id: CommandId,
        /// The tool call that started the command, where the provider named one: the command's
        /// turn is the turn that call opened in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolCallId")]
        pub tool_call_id: Option<ToolCallId>,
        /// How it ended.
        pub ending: CommandEnding,
        /// The process's exit code.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ExitCode")]
        pub exit_code: Option<ExitCode>,
        /// How long it ran, in milliseconds.
        pub duration_ms: SafeInt<0>,
        /// The superseded execution epoch the row was delivered for; comes with `sourcePosition`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SourceEpoch")]
        #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
            check_epoch_stamp(*epoch, self.source_position, true)
        }))]
        pub source_epoch: Option<SourceEpoch>,
        /// The run position the row occupies within its epoch; comes with `sourceEpoch`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SourcePosition")]
        pub source_position: Option<SourcePosition>,
    }
}

/// A process's exit code, any whole number a JavaScript number holds exactly.
pub type ExitCode = SafeSignedInt;

methods! {
    /// The `agent.command.*` methods.
    pub const COMMAND_METHOD_DESCRIPTORS = [
        /// Follows the session's running commands and their output.
        AgentCommandSubscribe = subscription "agent.command.subscribe" {
            mutating: false,
            params: AgentCommandSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: AgentCommandSubscribeFrame,
            refusals: [SessionNotFound],
        },
        /// Stops one running command.
        AgentCommandStop = mutation "agent.command.stop" {
            mutating: true,
            params: AgentCommandStopRequest,
            result: AgentCommandStopResponse,
            refusals: [
                SessionNotFound,
                AgentCommandNotStopped,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// Moves a command or a helper the agent waits on to the background.
        AgentCommandBackground = mutation "agent.command.background" {
            mutating: true,
            params: AgentCommandBackgroundRequest,
            result: AgentCommandBackgroundResponse,
            refusals: [
                SessionNotFound,
                AgentChildRunNotFound,
                ProviderCapabilityUnsupported,
                AgentCommandNotInForeground,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// Writes input to a command, ends its input, or both.
        AgentCommandWrite = mutation "agent.command.write" {
            mutating: true,
            params: AgentCommandWriteRequest,
            result: NullPayload,
            refusals: [
                SessionNotFound,
                AgentCommandTakesNoInput,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
    ];
}

/// The TypeScript module of an agent's running commands.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "command",
    doc: "The shell commands an agent started: one live list, and the acts stop, background, \
          write and end input.",
    definitions: &[
        Definition::read::<CommandId>(),
        Definition::read::<CommandPrompt>(),
        Definition::read::<RunningCommand>(),
        Definition::read::<AgentCommandSubscribeRequest>(),
        Definition::read::<AgentCommandSubscribeFrame>(),
        Definition::read::<AgentCommandStopRequest>(),
        Definition::read::<AgentCommandStopResponse>(),
        Definition::read::<AgentCommandBackgroundTarget>(),
        Definition::read::<AgentCommandBackgroundRequest>(),
        Definition::read::<AgentCommandBackgroundResponse>(),
        Definition::read::<AgentCommandWriteRequest>(),
        Definition::read::<CommandEnding>(),
        Definition::read::<AgentCommandEndedPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&COMMAND_METHOD_DESCRIPTORS],
};

impl ListKey for RunningCommand {
    type Key = CommandId;
    const KEY_MEMBER: Option<&'static str> = Some("commandId");

    fn list_key(&self) -> CommandId {
        self.command_id.clone()
    }

    fn validate_item(&self, parent: &mut dyn FnMut() -> garde::Path, report: &mut garde::Report) {
        garde::Validate::validate_into(self, &(), parent, report);
    }
}

#[cfg(test)]
mod tests {
    use garde::Validate as _;
    use serde_json::{Value, json};

    use super::AgentCommandEndedPayload;

    /// A stored `agent.command.ended` payload ending as `ending`, with a body of `content_length`
    /// bytes where one is given.
    fn ended(ending: &str, content_length: Option<u64>) -> Value {
        let mut payload = json!({
            "sessionId": "0190f2a0-0000-7000-8000-000000000000",
            "runId": "0190f2a0-0000-7000-8000-000000000001",
            "commandId": "toolu_01",
            "ending": ending,
            "durationMs": 120_000,
        });
        if let Some(length) = content_length {
            payload["contentLength"] = json!(length);
        }
        payload
    }

    #[test]
    fn only_a_failed_ending_carries_the_providers_summary() {
        let stopped = ended("failed", Some(42));
        let payload: AgentCommandEndedPayload =
            serde_json::from_value(stopped.clone()).expect("a failed ending with a body reads");
        assert!(payload.validate().is_ok());
        assert_eq!(serde_json::to_value(&payload).expect("it writes"), stopped);

        for ending in ["finished", "endedByPerson"] {
            let without_body: AgentCommandEndedPayload =
                serde_json::from_value(ended(ending, None))
                    .expect("an ending without a body reads");
            assert!(without_body.validate().is_ok(), "{ending}");
            let with_body: AgentCommandEndedPayload =
                serde_json::from_value(ended(ending, Some(42))).expect("the shape reads");
            assert!(with_body.validate().is_err(), "{ending}");
        }
    }
}
