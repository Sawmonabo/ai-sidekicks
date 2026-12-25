//! Where a driver reports the shell commands its agent runs, to the session's running set: each
//! start, move to the background, end and reseed the provider sends, and a command's output as it
//! prints; and what the set hands the driver's command acts. Output is never stored: the command's
//! whole output lands as its tool call's result.

use serde_json::json;
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;

use crate::driver::contract::error::PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE;

/// A command the provider reports running, from its start or from a list that names it.
#[derive(Clone)]
pub struct CommandStart {
    /// The session.
    pub session_id: SessionId,
    /// The provider's own id for the command.
    pub command_id: CommandId,
    /// The run that started it.
    pub run_id: RunId,
    /// The tool call that started it, where the provider named one, which its ending carries so
    /// the ending finds its opening.
    pub tool_call_id: Option<ToolCallId>,
    /// The binding of the run that started the command, which its ending is appended on.
    pub binding_id: RuntimeBindingId,
    /// The command as the agent ran it.
    pub name: NonEmptyText,
    /// When it started.
    pub started_at: WireInstant,
    /// The text the provider's shell line runs for it, which its wrapper names at its start, where
    /// the provider runs it through a shell prefix.
    pub line: Option<String>,
    /// The process the provider's executor names it by, where the provider runs it through one.
    pub process_id: Option<String>,
    /// Whether it runs in the background from its start.
    pub is_backgrounded: bool,
    /// Whether the provider can move it to the background while the agent waits on it.
    pub can_move_to_background: bool,
    /// Whether the foreground command returns output only when it ends.
    pub holds_output_while_waiting: bool,
    /// Whether it takes typed input for its whole run.
    pub accepts_input: bool,
}

impl CommandStart {
    /// The notice the initiating agent reads when the person stops this command.
    pub fn stopped_message(&self) -> String {
        let named = self.line.as_deref().unwrap_or_else(|| self.name.as_str());
        format!("The user stopped `{named}`.")
    }
}

/// How a provider described the task when it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderCommandOutcome {
    /// The task completed successfully.
    Finished,
    /// The task failed.
    Failed,
    /// The provider stopped the task itself, even if its process exited successfully.
    Stopped,
}

/// The command's result and timing as the provider reported them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCommandEnd {
    /// The process's exit code.
    pub exit_code: Option<ExitCode>,
    /// The provider's own task status, if supplied.
    pub outcome: Option<ProviderCommandOutcome>,
    /// The full duration in milliseconds, including time before the start was reported.
    pub duration_ms: Option<SafeInt<0>>,
    /// The provider's summary of a command it stopped itself, stored as the ending's body.
    pub summary: Option<String>,
}

/// Which commands a provider's list of its running commands covers: a command it covers and does
/// not list has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReseedScope {
    /// Only the commands running in the background.
    BackgroundCommands,
    /// Every command.
    EveryCommand,
}

/// The running command one of the person's acts addresses: its session, the binding the session
/// runs on now and the provider's own id for the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningCommandParams {
    /// The session.
    pub session_id: SessionId,
    /// The binding.
    pub binding_id: RuntimeBindingId,
    /// The provider's own id for the command.
    pub command_id: CommandId,
}

/// Why a running command is stopped: the person's stop, whose run is told it, or an undo's, which
/// tells no run, since the undo cuts the turns that started the command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandStopCause {
    /// The person stopped the command.
    Person,
    /// An undo stops the command before it cuts the conversation; its ending is recorded
    /// `EndedByPerson` all the same, since the person asked for the undo.
    Undo,
}

/// Params of a running command's stop: the command, and why it is stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopCommandParams {
    /// The command.
    pub command: RunningCommandParams,
    /// Why it is stopped.
    pub cause: CommandStopCause,
}

/// The identity of one running command. A move must still address this start on its original
/// binding, even when another run now owns the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningCommandStart {
    /// The session.
    pub session_id: SessionId,
    /// The runtime binding of the run that started it.
    pub binding_id: RuntimeBindingId,
    /// The provider's own id for the command.
    pub command_id: CommandId,
    /// The run that started it.
    pub run_id: RunId,
    /// The tool call that started it, where the provider named one.
    pub tool_call_id: Option<ToolCallId>,
    /// When it started.
    pub started_at: WireInstant,
}

impl From<&CommandStart> for RunningCommandStart {
    fn from(start: &CommandStart) -> Self {
        Self {
            session_id: start.session_id,
            binding_id: start.binding_id.clone(),
            command_id: start.command_id.clone(),
            run_id: start.run_id,
            tool_call_id: start.tool_call_id.clone(),
            started_at: start.started_at.clone(),
        }
    }
}

/// Params of the person's write to a running command: the command, the typed text and whether the
/// command's input then ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteCommandInputParams {
    /// The command.
    pub command: RunningCommandParams,
    /// The typed text.
    pub text: Option<String>,
    /// Whether the input ends after the text.
    pub is_end_of_input: bool,
}

/// The running-commands intake, registered through a `PortRegistration`. It never blocks or fails
/// back into the provider's stream; a fact about a command the set holds no row for is dropped,
/// except where it adds the row.
pub trait RunningCommandPublisher: Send + Sync {
    /// Publishes `data`, a piece of `command_id`'s output in `session_id` as it printed, as the
    /// stream's output frame.
    fn publish_output(&self, session_id: SessionId, command_id: CommandId, data: String);

    /// Adds the command `start` names; a command the set already holds is left as it is.
    fn command_started(&self, start: CommandStart);

    /// Moves the command `start` names to the background, adding it there when its start was
    /// missed.
    fn command_moved_to_background(&self, start: CommandStart);

    /// Ends `command_id` as the provider reported it, appending its ending once.
    fn command_ended(&self, session_id: SessionId, command_id: CommandId, end: ProviderCommandEnd);

    /// Takes the provider's whole list of `session_id`'s running commands over `scope`: a listed
    /// command the set lacks is added in the background, one a list of the background commands
    /// names moves there, and one held in scope but not listed ends.
    fn commands_listed(&self, session_id: SessionId, scope: ReseedScope, listed: Vec<CommandStart>);

    /// Ends every command of `session_id`: its provider's process exited.
    fn provider_exited(&self, session_id: SessionId);
}

#[cfg(any(test, feature = "test-support"))]
impl StopCommandParams {
    /// The command stopped, for another crate's test driver to read.
    pub fn command_id(&self) -> &CommandId {
        &self.command.command_id
    }

    /// Why it is stopped, for another crate's test driver to read.
    pub fn cause(&self) -> CommandStopCause {
        self.cause
    }
}

/// The refusal of an act on `command_id` the provider cannot carry out
/// (`provider.capability.unsupported`).
pub fn command_act_unsupported(command_id: &CommandId) -> DomainError {
    DomainError::new(
        PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
        RefusalCode::ProviderCapabilityUnsupported,
    )
    .with_detail(json!({ "commandId": command_id }))
}
