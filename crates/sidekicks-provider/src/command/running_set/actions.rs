//! Actions on the exact live command the person selected.

use std::sync::Arc;

use sidekicks_contracts::command::AgentCommandRequest;
use sidekicks_ipc::registry::HandlerError;

use super::refusals::not_in_foreground;
use super::{CommandInput, CommandRow, RowState, RunningCommandSets, takes_no_input};
use crate::driver::capabilities::DriverCapabilityFlag;
use crate::driver::registry::ProviderRegistry;
use crate::port::running_command_publisher::{
    RunningCommandStart, WriteCommandInputParams, command_act_unsupported,
};

impl CommandRow {
    fn selected(&self, request: &AgentCommandRequest) -> bool {
        self.identity == request.output_id && self.start.command_id == request.command_id
    }
}

impl RunningCommandSets {
    /// Pin a selected command before a transcript lookup or a stop.
    pub fn selected_command(&self, request: &AgentCommandRequest) -> Option<RunningCommandStart> {
        self.lock()
            .get(&request.session_id)?
            .rows
            .iter()
            .find(|row| row.selected(request))
            .map(CommandRow::capture)
    }

    /// The person's move to the background, carried out by the original driver, for a command
    /// the agent waits on. Refused with `agent.command.notInForeground` for any other, with
    /// `provider.capability.unsupported` where the provider cannot move it, and with the
    /// provider's refusal.
    pub async fn move_to_background(
        &self,
        providers: &ProviderRegistry,
        request: AgentCommandRequest,
    ) -> Result<(), HandlerError> {
        let session_id = request.session_id;
        let command_id = &request.command_id;
        let (shell, start) = {
            let sessions = self.lock();
            let row = sessions
                .get(&session_id)
                .and_then(|commands| commands.rows.iter().find(|row| row.selected(&request)))
                .filter(|row| row.is_started() && row.state == RowState::Foreground)
                .ok_or_else(|| not_in_foreground(command_id))?;
            if !row.start.can_move_to_background {
                return Err(command_act_unsupported(command_id).into());
            }
            let shell = row.shell.as_ref().map(|job| Arc::clone(&job.control));
            (shell, row.capture())
        };
        providers.check_capability(&start.provider, DriverCapabilityFlag::CommandBackground)?;
        if let Some(shell) = shell {
            shell.background();
        } else if !providers
            .lookup(&start.provider)?
            .move_command_to_background(start)
            .await?
        {
            return Err(not_in_foreground(command_id).into());
        }
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session_id)
            && let Some(row) = commands.rows.iter_mut().find(|row| row.selected(&request))
            && row.move_to_background()
        {
            commands.publish_commands();
        }
        Ok(())
    }

    /// The person's input: an open askpass prompt takes it as its answer, the end of input alone
    /// answering it empty and every later prompt of the command at once; otherwise the starting
    /// driver writes it to a command that takes input. Refused with `agent.command.takesNoInput`
    /// for any other command, and with the provider's refusal.
    pub async fn write(
        &self,
        providers: &ProviderRegistry,
        request: AgentCommandRequest,
        input: CommandInput,
    ) -> Result<(), HandlerError> {
        let session_id = request.session_id;
        let command_id = &request.command_id;
        let (shell, command) = {
            let mut sessions = self.lock();
            let Some(commands) = sessions.get_mut(&session_id) else {
                return Err(takes_no_input(command_id).into());
            };
            let Some(row) = commands.rows.iter_mut().find(|row| row.selected(&request)) else {
                return Err(takes_no_input(command_id).into());
            };
            // A delayed answer must never reach a new prompt or ordinary stdin.
            if matches!(row.state, RowState::Stopping { .. })
                || row.facts.prompt.as_ref().map(|prompt| prompt.askpass) != input.prompt_id
            {
                return Err(takes_no_input(command_id).into());
            }
            row.facts.echo_start = None;
            if let Some(prompt) = row.facts.prompt.take() {
                row.facts.is_input_ended = input.is_end_of_input;
                prompt.answer.answer(input.text.unwrap_or_default());
                commands.publish_commands();
                return Ok(());
            }
            if !row.is_started() || !row.start.accepts_input {
                return Err(takes_no_input(command_id).into());
            }
            (
                row.shell.as_ref().map(|job| Arc::clone(&job.control)),
                row.capture(),
            )
        };
        if let Some(shell) = shell {
            return shell.write(input).await;
        }
        providers
            .lookup(&command.provider)?
            .write_command_input(WriteCommandInputParams {
                command,
                text: input.text,
                is_end_of_input: input.is_end_of_input,
            })
            .await?;
        Ok(())
    }
}
