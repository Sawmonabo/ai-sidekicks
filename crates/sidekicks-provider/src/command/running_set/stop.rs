//! A command's stop, shared by the callers who asked while it was running or pending.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use tokio::sync::watch;

use super::{CommandRow, RowState, RunningCommandSets, StopAnswer, not_stopped};
use crate::command::channel::stop::StoppedCommandParties;
use crate::driver::registry::ProviderRegistry;
use crate::port::running_command_publisher::{
    CommandStopCause, RunningCommandStart, StopCommandParams,
};

impl RunningCommandSets {
    /// A stop for `cause`, carried out by the starting provider: answered once the provider
    /// acknowledged it, with the parties of the command's wrapper it reached; at once and with no
    /// parties for a command that is not running; and for a command whose stop was already sent
    /// as that stop is answered, with the parties it reached. Fails with the provider's refusal,
    /// the row then drawn as it was.
    pub async fn stop(
        &self,
        providers: &ProviderRegistry,
        target: &RunningCommandStart,
        cause: CommandStopCause,
    ) -> Result<StoppedCommandParties, HandlerError> {
        let session_id = target.session_id;
        let command_id = &target.command_id;
        let sent = {
            let mut sessions = self.lock();
            let Some(commands) = sessions.get_mut(&session_id) else {
                return Ok(StoppedCommandParties::default());
            };
            let Some(row) = commands
                .row_mut(command_id)
                .filter(|row| target.same_command(&row.start))
            else {
                return Ok(StoppedCommandParties::default());
            };
            if !target.identifies(&row.start) {
                return Err(not_stopped(command_id).into());
            }
            match row.state {
                RowState::Stopping { .. } => Err(row
                    .stop_answer
                    .clone()
                    .expect("a stopping row holds its stop's answer")),
                RowState::Foreground | RowState::Background => {
                    if row
                        .shell
                        .as_ref()
                        .is_some_and(|job| job.control.is_closed())
                    {
                        return Ok(StoppedCommandParties::default());
                    }
                    let was_foreground = row.state == RowState::Foreground;
                    let (answer, answered) = watch::channel(None);
                    row.state = RowState::Stopping { was_foreground };
                    row.stop_answer = Some(answered);
                    if let Some(job) = row.shell.as_ref().filter(|job| job.is_pending()) {
                        // Submission checks this same state before handing the line to the PTY.
                        job.control.cancel_pending();
                        let stopped = StoppedCommandParties::default();
                        answer.send_replace(Some(Ok(stopped.clone())));
                        return Ok(stopped);
                    }
                    let shell = row.shell.as_ref().map(|job| Arc::clone(&job.control));
                    let command = RunningCommandStart::from(&row.start);
                    commands.publish_commands();
                    Ok((answer, shell, command))
                }
            }
        };
        let (answer, shell, command) = match sent {
            Ok(sent) => sent,
            Err(answered) => return Self::answered_stop(answered, command_id).await,
        };
        let pending = PendingStop {
            sets: self,
            session_id,
            command_id,
            answer,
        };
        let stopped = if let Some(shell) = shell {
            shell
                .stop()
                .await
                .map(|()| StoppedCommandParties::default())
        } else {
            match providers.lookup(&command.provider) {
                Ok(driver) => driver
                    .stop_command(StopCommandParams { command, cause })
                    .await
                    .map_err(HandlerError::from),
                Err(refusal) => Err(refusal.into()),
            }
        };
        let error = match stopped {
            Ok(parties) => {
                // A retry can replace an ended attempt while the provider's
                // reply is in flight. Settle all waiters under the same lock
                // that changes the attempt, without affecting its next Stop.
                let sessions = self.lock();
                if sessions
                    .get(&session_id)
                    .and_then(|commands| commands.row(command_id))
                    .is_some_and(|row| target.same_command(&row.start) && !pending.owns(row))
                {
                    HandlerError::from(not_stopped(command_id))
                } else {
                    pending.answer.send_replace(Some(Ok(parties.clone())));
                    return Ok(parties);
                }
            }
            Err(error) => error,
        };
        pending.answer.send_replace(Some(Err(match &error {
            HandlerError::Refused(refusal) => (refusal.code, refusal.message.clone()),
            HandlerError::Internal(_) | HandlerError::Canceled => (
                RefusalCode::ProviderUnavailable,
                "The provider did not take the stop.".to_owned(),
            ),
        })));
        Err(error)
    }

    // A later stop of a command whose stop was sent: answered as that stop is, once it is, with
    // the parties it reached.
    async fn answered_stop(
        mut answered: watch::Receiver<Option<StopAnswer>>,
        command_id: &CommandId,
    ) -> Result<StoppedCommandParties, HandlerError> {
        let answer = answered
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|answer| answer.clone());
        match answer {
            Some(Ok(parties)) => Ok(parties),
            Some(Err((code, message))) => Err(DomainError::new(message, code)
                .with_detail(json!({ "commandId": command_id }))
                .into()),
            // The first stop's caller went away before the provider answered.
            None => Err(DomainError::new(
                "The provider did not answer the stop.",
                RefusalCode::ProviderUnavailable,
            )
            .with_detail(json!({ "commandId": command_id }))
            .into()),
        }
    }
}

// A canceled call has no answer. As on refusal, let the person try again, preserving a
// foreground change and leaving any new command that reused this id alone.
struct PendingStop<'call> {
    sets: &'call RunningCommandSets,
    session_id: SessionId,
    command_id: &'call CommandId,
    answer: watch::Sender<Option<StopAnswer>>,
}

impl CommandRow {
    pub(super) fn clear_stop(&mut self) {
        if let RowState::Stopping { was_foreground } = self.state {
            self.state = if was_foreground {
                RowState::Foreground
            } else {
                RowState::Background
            };
            self.stop_answer = None;
        }
    }
}

impl PendingStop<'_> {
    fn owns(&self, row: &CommandRow) -> bool {
        row.stop_answer
            .as_ref()
            .is_some_and(|answer| answer.same_channel(&self.answer.subscribe()))
    }
}

impl Drop for PendingStop<'_> {
    fn drop(&mut self) {
        if matches!(*self.answer.borrow(), Some(Ok(_))) {
            return;
        }
        self.sets
            .update_row(self.session_id, self.command_id, |row| {
                if self.owns(row) {
                    row.clear_stop();
                }
            });
    }
}
