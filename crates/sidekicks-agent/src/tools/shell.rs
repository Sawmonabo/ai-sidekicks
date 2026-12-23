//! Commands run in a terminal shared with the person in the calling session.

use schemars::JsonSchema;
use serde::Deserialize;
use sidekicks_contracts::command::{COMMAND_ID_MAX_LEN, CommandId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::terminal::{TERMINAL_ID_MAX_LEN, TerminalId};
use sidekicks_contracts::wire::text::NonEmptyText;

use super::gate::CallbackToolGate;
use super::group::AgentTool;
use super::session::ToolDescription;

/// List only the terminals belonging to the caller's session.
pub const LIST: &str = "shell_list";
pub use sidekicks_provider::driver::agent_tools::{SHELL_RUN as RUN, SHELL_WAIT as WAIT};

/// The tools in listing order. Only the command can write to the shell.
pub const TOOLS: [AgentTool; 3] = [
    AgentTool::of::<EmptyPayload>(
        ToolDescription {
            name: LIST,
            summary: "List this session's shells, the terminals the person has open in it: each \
                one's terminal id, title, who holds it now, and whether it reports command marks, \
                which shell_run needs. Use it to pick a shell before shell_run.",
            body: "",
        },
        CallbackToolGate::Read,
    ),
    AgentTool::of::<ShellRunArguments>(
        ToolDescription {
            name: RUN,
            summary: "Run one command in one of this session's shells, where the person sees it \
                and can type into it. Use it for a command that asks questions or needs a terminal, \
                and for a server, a watcher or anything meant to keep running until someone stops it.",
            body: "{\"terminal_id\": \"t-2\", \"command\": \"pnpm dev\"}\n\n\
                The command runs in that shell as if the person typed it, so it changes the shell: \
                a cd, an export or an alias holds for the next command. When sandboxed use your \
                native command tool instead. Pick the shell with \
                shell_list. When the session has none open, leave terminal_id out and one is \
                opened for the command, as the person would open it. The call waits up to 120 \
                seconds. A command still running then answers with its output so far and its \
                command_id, and shell_wait waits on it again.",
        },
        CallbackToolGate::SharedShell,
    ),
    AgentTool::of::<ShellWaitArguments>(
        ToolDescription {
            name: WAIT,
            summary: "Wait again on a command shell_run started that was still running, or \
                collect the answer of one that ended while no call waited on it. Like shell_run, \
                it waits up to 120 seconds.",
            body: "{\"command_id\": \"toolu_01Xy…\"}",
        },
        CallbackToolGate::Read,
    ),
];

/// One command in a named shell, or in the first shell opened for the session.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ShellRunArguments {
    /// A shell already open in the calling session.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "TerminalId", description = format!(
        "A shell's terminal id, from shell_list (1 to {TERMINAL_ID_MAX_LEN} characters). \
         Leave it out only when the session has no shell open. One is then opened for the command."
    ))]
    pub terminal_id: Option<TerminalId>,
    /// The text to type at the prompt.
    #[schemars(
        description = "One nonempty line of text with no terminal control keys, as you would type it at the prompt. \
        To run several commands, join them with ; or &&, or pass them to bash -c."
    )]
    pub command: NonEmptyText,
}

impl ShellRunArguments {
    /// Prevent an embedded return, interrupt or cursor key from changing the approved line.
    pub fn validate_line(&self) -> Result<(), &'static str> {
        let text = self.command.as_str();
        if text.contains(['\n', '\r']) {
            return Err(
                "Not run: the command has a line break, and the shell would run each line as its own command. Join the lines with ; or &&, or pass them to bash -c.",
            );
        }
        if text.chars().any(char::is_control) {
            return Err("Not run: use one line of text without terminal control keys.");
        }
        Ok(())
    }
}

/// The command to wait on in this session.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ShellWaitArguments {
    /// The handle returned for a command that kept running.
    #[schemars(description = format!(
        "The command_id from shell_run's answer (1 to {COMMAND_ID_MAX_LEN} characters)."
    ))]
    pub command_id: CommandId,
}
