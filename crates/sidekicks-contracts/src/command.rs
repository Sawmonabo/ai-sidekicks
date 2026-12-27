//! The shell commands an agent started: one live list, and the acts stop, background, write and end
//! input. The background act also releases native and bridge waits on agents. The provider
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
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::refusal::RefusalCode;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::NullPayload;
use crate::provider::tool_call::ToolCallId;
use crate::run::id::RunId;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::{SafeInt, SafeSignedInt};
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{NonEmptyText, branded_text};
use crate::wire::{False, True};

ts_constants! {
    /// Backgrounding reached a command that no longer holds the foreground.
    AGENT_COMMAND_NOT_IN_FOREGROUND_CODE = RefusalCode::AgentCommandNotInForeground;
    /// The longest command id the daemon accepts.
    pub const COMMAND_ID_MAX_LEN: usize = 256;
    /// The most bytes a command's live tail keeps. The whole output lands as the tool result.
    pub const COMMAND_OUTPUT_TAIL_BYTES: usize = 65_536;
}

branded_uuid_id! {
    /// One admission of a command wrapper or askpass on its original channel.
    CommandPartyId
}

branded_uuid_id! {
    /// One command's live output, even if the provider reuses its command id.
    CommandOutputId
}

branded_uuid_id! {
    /// One blocking call, independent of any provider's tool call id.
    BridgeWaitId
}

/// The run waiting on a particular delegated run, even on a later turn of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BridgeWait {
    /// This occurrence only.
    pub wait_id: BridgeWaitId,
    /// The run that invoked the wait.
    pub caller_run_id: RunId,
    /// The run selected by the caller's handle.
    pub child_run_id: RunId,
}

branded_text! {
    /// The daemon's id for one running command, opaque to every client.
    pub struct CommandId(1..=COMMAND_ID_MAX_LEN);
}

/// A git or ssh prompt open on a command, in the prompt's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandPrompt {
    /// The admitted askpass instance waiting for this reply.
    pub prompt_id: CommandPartyId,
    /// The prompt's words.
    pub text: NonEmptyText,
}

/// The terminal's latest confirmed echo of a line an agent wrote. Only existing output
/// bytes are marked. The input itself never travels on the command feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandInputEcho {
    /// The first UTF-8 byte of echoed text.
    pub start_offset: SafeInt<0>,
    /// The exclusive UTF-8 byte end, before the line ending.
    pub end_offset: SafeInt<0>,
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
    /// The live output occurrence, valid until the command leaves the set.
    pub output_id: CommandOutputId,
    /// The committed invocation in this session, when the command has been paired.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub opening_sequence: Option<SafeInt<0>>,
    /// Where the agent's last confirmed input appears in this output.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CommandInputEcho")]
    pub input_echo: Option<CommandInputEcho>,
    /// The run that started it.
    pub run_id: RunId,
    /// The tool call that started the command, when the provider reports the association.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ToolCallId")]
    pub tool_call_id: Option<ToolCallId>,
    /// The command as the agent ran it.
    pub name: NonEmptyText,
    /// When it started.
    #[garde(dive)]
    pub started_at: WireInstant,
    /// True only while the provider holds the agent's turn on this command.
    pub waiting_in_foreground: bool,
    /// Whether the person can release the agent's wait on this command.
    pub can_move_to_background: bool,
    /// Whether the provider holds this command's output until it ends or moves to the background.
    pub output_held: bool,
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
        /// Active bridge calls that the person can release independently.
        #[garde(skip)]
        bridge_waits: Vec<BridgeWait>,
        /// Live delegated runs the person released until the next wait.
        #[garde(skip)]
        background_children: Vec<RunId>,
    },
    /// A piece of one command's output.
    Output {
        /// The session.
        #[garde(skip)]
        session_id: SessionId,
        /// The command.
        #[garde(skip)]
        command_id: CommandId,
        /// The occurrence that printed this piece.
        #[garde(skip)]
        output_id: CommandOutputId,
        /// The exclusive byte offset reached by this piece. A slow reader may miss a prefix.
        #[garde(skip)]
        end_offset: SafeInt<0>,
        /// The live body reader still holds everything printed through this end.
        #[garde(skip)]
        full_output_available: bool,
        /// The output as it printed.
        #[garde(skip)]
        data: String,
    },
}

/// The running command to locate in the transcript or to stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandRequest {
    /// The session.
    pub session_id: SessionId,
    /// The command.
    pub command_id: CommandId,
    /// The occurrence the person selected.
    pub output_id: CommandOutputId,
}

/// The opening of a command, for a session window or a child run's forward page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandLocation {
    /// The row's own cursor, for a read around the row.
    pub cursor: EventCursor,
    /// The cursor directly before it, for a forward read that includes the row.
    pub after_cursor: EventCursor,
}

/// The provider acknowledged the stop or the selected command is already gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCommandStopResponse {
    /// The command.
    pub command_id: CommandId,
    /// True once the provider acknowledged the stop or the selected command is gone.
    pub stopped: True,
}

/// The exact command, provider helper or bridge wait holding the foreground.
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
        /// The occurrence the person selected.
        output_id: CommandOutputId,
    },
    /// A provider's own helper the agent waits on: Ctrl+B in the helper's transcript.
    Helper {
        /// The run it runs in.
        run_id: RunId,
        /// Its handle.
        child_handle: ChildHandle,
    },
    /// A daemon wait, independent of the provider's own helper controls.
    Bridge {
        /// The occurrence offered on the session's live subscription.
        wait: BridgeWait,
    },
}

/// `agent.command.background`: moves a command or a helper the agent is waiting on to the
/// background, so the agent's turn continues; a command's output then streams into its row.
/// A bridge wait can be released even on a provider without native background controls.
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
    /// The occurrence the person selected.
    pub output_id: CommandOutputId,
    /// Required for the open askpass prompt. Omitted for ordinary command input.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CommandPartyId")]
    pub prompt_id: Option<CommandPartyId>,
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
    /// shared shell supplies the rendered output as the body. A provider may supply its own
    /// summary when it stopped the command.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[garde(allow_unvalidated)]
    #[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
    pub struct AgentCommandEndedPayload {
        /// The session.
        pub session_id: SessionId,
        /// The run.
        pub run_id: RunId,
        /// The command.
        pub command_id: CommandId,
        /// The ended occurrence. Its live output expires with the command.
        pub output_id: CommandOutputId,
        /// The tool call that started the command, where the provider named one: the command's
        /// turn is the turn that call opened in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolCallId")]
        pub tool_call_id: Option<ToolCallId>,
        /// The committed invocation in this session, when the command has been paired.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<0>")]
        pub opening_sequence: Option<SafeInt<0>>,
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
        /// Finds the tool call that started one running command in this session.
        AgentCommandLocate = query "agent.command.locate" {
            mutating: false,
            params: AgentCommandRequest,
            result: AgentCommandLocation,
            refusals: [SessionNotFound, TranscriptRowNotFound],
        },
        /// Stops one running command.
        AgentCommandStop = mutation "agent.command.stop" {
            mutating: true,
            params: AgentCommandRequest,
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
                TerminalControlNotHeld,
                TerminalWriteLimitReached,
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
        Definition::read::<CommandPartyId>(),
        Definition::read::<CommandOutputId>(),
        Definition::read::<BridgeWaitId>(),
        Definition::read::<BridgeWait>(),
        Definition::read::<CommandInputEcho>(),
        Definition::read::<CommandPrompt>(),
        Definition::read::<RunningCommand>(),
        Definition::read::<AgentCommandSubscribeRequest>(),
        Definition::read::<AgentCommandSubscribeFrame>(),
        Definition::read::<AgentCommandRequest>(),
        Definition::read::<AgentCommandLocation>(),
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
    type Key = CommandOutputId;
    const KEY_MEMBER: Option<&'static str> = Some("outputId");

    fn list_key(&self) -> CommandOutputId {
        self.output_id
    }

    fn validate_item(&self, parent: &mut dyn FnMut() -> garde::Path, report: &mut garde::Report) {
        garde::Validate::validate_into(self, &(), parent, report);
    }
}
