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
            summary: "List the available terminals in this session only when the person asks \
                for that list. Returns each terminal's id, title, current holder and whether \
                it reports command marks.",
            body: "",
        },
        CallbackToolGate::Read,
    ),
    AgentTool::of::<ShellRunArguments>(
        ToolDescription {
            name: RUN,
            summary: "Run one command in a shared terminal only when the person explicitly \
                asks you to use that terminal for this task. Use your native tools for ordinary \
                commands, including long jobs and servers.",
            body: "{\"terminal_id\": \"t-2\", \"command\": \"pwd\"}\n\n\
                Ask the person if the target is unclear. Omit terminal_id only when asked to \
                open a new terminal. The person can see and type in the terminal. Changes such \
                as cd and export persist. Sandboxed runs can use only their own sandbox's \
                terminals. After 120 seconds a running command stays there and returns its \
                output so far and command_id.",
        },
        CallbackToolGate::SharedShell,
    ),
    AgentTool::of::<ShellWaitArguments>(
        ToolDescription {
            name: WAIT,
            summary: "Wait up to 120 seconds or collect a result only when the person asks \
                you to wait for that command or collect its output for this task. Use the \
                authorized command_id returned by shell_run.",
            body: "{\"command_id\": \"toolu_01Xy…\"}",
        },
        CallbackToolGate::Read,
    ),
];

/// One command in a named terminal or one the person asked to open.
#[derive(Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ShellRunArguments {
    /// A shell already open in the calling session.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    #[schemars(with = "TerminalId", description = format!(
        "The requested terminal's id (1 to {TERMINAL_ID_MAX_LEN} characters). \
         Omit only when the person asks to open a new terminal."
    ))]
    pub terminal_id: Option<TerminalId>,
    /// The text to type at the prompt.
    #[schemars(
        description = "Only the requested command, on one nonempty line without control keys."
    )]
    pub command: NonEmptyText,
}

impl ShellRunArguments {
    /// Prevent an embedded return, interrupt or cursor key from changing the approved line.
    pub fn validate_line(&self) -> Result<(), &'static str> {
        let text = self.command.as_str();
        if text.chars().any(char::is_control) {
            return Err("The command needs one line of text without terminal control keys.");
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
        "The authorized command_id from shell_run (1 to {COMMAND_ID_MAX_LEN} characters)."
    ))]
    pub command_id: CommandId,
}
