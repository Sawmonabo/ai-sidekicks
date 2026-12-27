//! Commands a session's own terminal runs. These survive a provider's list refresh or exit.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::command::{CommandOutputId, ExitCode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use tokio::time::Instant;

use super::{CommandInput, CommandRow, RowEnd, RowState, RunningCommandSets};
use crate::command::waiting_checks::{WaitingState, is_marked_waiting};
use crate::port::running_command_publisher::CommandStart;

/// Where the person's actions on a command in a shared shell are sent.
pub trait ShellCommandControl: Send + Sync {
    /// Whether the job has already ended, even if its capture is still closing.
    /// Called under the running set's lock, so this cannot wait for an output reader.
    fn is_closed(&self) -> bool;
    /// Cancels a reserved line before submission. Called under the running set's lock.
    fn cancel_pending(&self);
    /// Sends a stop to the command's foreground job. Fails if the terminal refuses it.
    fn stop(self: Arc<Self>) -> BoxFuture<'static, Result<(), HandlerError>>;
    /// Hands input to the job while it is still running. Fails if the job ended.
    fn write(self: Arc<Self>, input: CommandInput) -> BoxFuture<'static, Result<(), HandlerError>>;
    /// Returns the running command's handle to the waiting agent.
    fn background(&self);
}

/// The shell's Stop target from reservation through the end mark.
pub(super) struct ShellJob {
    /// The command held until its ending is collected.
    pub(super) control: Arc<dyn ShellCommandControl>,
    phase: Phase,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Pending,
    Submitted,
    Started,
}

impl ShellJob {
    /// Whether Stop can still cancel the line before submission.
    pub(super) fn is_pending(&self) -> bool {
        self.phase == Phase::Pending
    }

    /// Whether the shell has reported the start mark for this command.
    pub(super) fn is_started(&self) -> bool {
        self.phase == Phase::Started
    }
}

impl RunningCommandSets {
    /// Registers Stop before the terminal announces the lease. The row stays out of the
    /// subscription until the shell marks the start. Returns false for a duplicate command.
    pub fn reserve_shell(
        &self,
        start: CommandStart,
        output_id: CommandOutputId,
        control: Arc<dyn ShellCommandControl>,
    ) -> bool {
        let mut sessions = self.lock();
        let commands = sessions.entry(start.session_id).or_default();
        if commands.rows.iter().any(|row| {
            row.identity == output_id
                || (row.start.command_id == start.command_id && row.start.run_id == start.run_id)
        }) {
            return false;
        }
        let mut row = CommandRow::new(start, RowState::Foreground, output_id);
        row.opening_sequence = commands.openings.take(&row.start);
        row.shell = Some(ShellJob {
            control,
            phase: Phase::Pending,
        });
        commands.rows.push(row);
        true
    }

    /// Commits the line to the terminal under the same lock as Stop. A canceled command
    /// never reaches the shell.
    pub fn submit_shell(&self, session: SessionId, command: CommandOutputId) -> bool {
        let mut sessions = self.lock();
        let Some(row) = sessions
            .get_mut(&session)
            .and_then(|commands| commands.rows.iter_mut().find(|row| row.identity == command))
        else {
            return false;
        };
        if matches!(row.state, RowState::Stopping { .. }) {
            return false;
        }
        let Some(job) = row.shell.as_mut().filter(|job| job.is_pending()) else {
            return false;
        };
        job.phase = Phase::Submitted;
        true
    }

    /// Publishes a reserved command at the shell's start mark, preserving an in-flight stop.
    pub fn shell_started(&self, session: SessionId, command: CommandOutputId) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session) else {
            return;
        };
        let Some(index) = commands.output_index(command) else {
            return;
        };
        let row = &mut commands.rows[index];
        let Some(job) = &mut row.shell else { return };
        job.phase = Phase::Started;
        row.start.started_at = WireInstant::now();
        row.started = Instant::now();
        row.facts.waiting = Some(WaitingState {
            is_waiting: false,
            is_echo_off: true,
        });
        // Commands that started during capture precede this one in the live list.
        commands.rows[index..].rotate_left(1);
        commands.publish_commands();
    }

    /// Publishes only terminal bytes on this command, keeping provider events with the
    /// same id out of the shell's live tail.
    pub fn shell_output(&self, session: SessionId, command: CommandOutputId, data: &str) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session)
            && let Some(index) = commands.output_index(command)
            && commands.rows[index].shell.is_some()
        {
            commands.publish_output(index, data);
        }
    }

    /// Updates the shell command's foreground state as calls start and stop waiting.
    pub fn shell_waiting(&self, session: SessionId, command: CommandOutputId, waiting: bool) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session)
            && let Some(row) = commands.rows.iter_mut().find(|row| row.identity == command)
            && row.shell.is_some()
        {
            if let RowState::Stopping { was_foreground } = &mut row.state {
                *was_foreground = waiting;
            } else {
                row.state = if waiting {
                    RowState::Foreground
                } else {
                    RowState::Background
                };
            }
            commands.publish_commands();
        }
    }

    /// Records a change in whether the shell job waits for input or echoes what it reads.
    pub fn shell_input(
        &self,
        session: SessionId,
        command: CommandOutputId,
        reading: sidekicks_platforms::InputWaitReading,
    ) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session)
            && let Some(row) = commands.rows.iter_mut().find(|row| row.identity == command)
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
        command: CommandOutputId,
        code: Option<ExitCode>,
        output: String,
    ) -> bool {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session) else {
            return false;
        };
        let Some(index) = commands.output_index(command) else {
            return false;
        };
        if commands.rows[index].shell.is_none() {
            return false;
        }
        let stopped = matches!(commands.rows[index].state, RowState::Stopping { .. });
        if stopped || commands.rows[index].is_started() {
            self.end_row(commands, index, RowEnd::Shell(code, output));
        } else {
            // An unstarted line has no command ending or output to append.
            commands.rows.remove(index);
        }
        super::SessionCommands::prune(&mut sessions, session);
        stopped
    }
}
