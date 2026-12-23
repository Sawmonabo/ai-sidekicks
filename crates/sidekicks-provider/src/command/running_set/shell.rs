//! Commands a session's own terminal runs. These survive a provider's list refresh or exit.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;

use super::{CommandInput, RowEnd, RowState, RunningCommandSets};
use crate::command::waiting_checks::{WaitingState, is_marked_waiting};
use crate::port::running_command_publisher::CommandStart;

/// Where the person's actions on a command in a shared shell are sent.
pub trait ShellCommandControl: Send + Sync {
    /// Sends a stop to the command's foreground job. Fails if the terminal refuses it.
    fn stop(self: Arc<Self>) -> BoxFuture<'static, Result<(), HandlerError>>;
    /// Hands input to the job while it is still running. Fails if the job ended.
    fn write(&self, input: CommandInput) -> BoxFuture<'_, Result<(), HandlerError>>;
    /// Returns the running command's handle to the waiting agent.
    fn background(&self);
}

impl RunningCommandSets {
    /// Begins the command at its shell's start mark, with actions sent to that shell.
    pub fn shell_started(&self, start: CommandStart, control: Arc<dyn ShellCommandControl>) {
        let mut sessions = self.lock();
        let commands = sessions.entry(start.session_id).or_default();
        let state = if start.is_backgrounded {
            RowState::Background
        } else {
            RowState::Foreground
        };
        Self::add_row(commands, start, state);
        let row = commands.rows.last_mut().expect("the command was added");
        row.shell = Some(control);
        row.facts.waiting = Some(WaitingState {
            is_waiting: false,
            is_echo_off: true,
        });
    }

    /// Updates the shell command's foreground state as calls start and stop waiting.
    pub fn shell_waiting(&self, session: SessionId, command: &CommandId, waiting: bool) {
        self.update_row(session, command, |row| {
            if row.shell.is_none() {
                return;
            }
            if let RowState::Stopping { was_foreground } = &mut row.state {
                *was_foreground = waiting;
            } else {
                row.state = if waiting {
                    RowState::Foreground
                } else {
                    RowState::Background
                };
            }
        });
    }

    /// Records a change in whether the shell job waits for input or echoes what it reads.
    pub fn shell_input(
        &self,
        session: SessionId,
        command: &CommandId,
        reading: sidekicks_platforms::InputWaitReading,
    ) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session)
            && let Some(row) = commands.row_mut(command)
            && row.shell.is_some()
        {
            let state = WaitingState {
                is_waiting: is_marked_waiting(reading, row.output.read_from(0)),
                is_echo_off: reading.is_echo_off,
            };
            if row.facts.waiting != Some(state) {
                row.facts.waiting = Some(state);
                commands.publish_commands();
            }
        }
    }

    /// Stores the rendered output with the ending and returns whether the person stopped the job.
    pub fn shell_ended(
        &self,
        session: SessionId,
        command: &CommandId,
        code: Option<ExitCode>,
        output: String,
    ) -> bool {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session) else {
            return false;
        };
        let Some(index) = commands.index(command) else {
            return false;
        };
        let stopped = matches!(commands.rows[index].state, RowState::Stopping { .. });
        self.end_row(commands, index, RowEnd::Shell(code, output));
        stopped
    }
}
