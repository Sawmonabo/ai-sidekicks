//! A command's stop, shared by the callers who asked while it was running or pending.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use tokio::sync::watch;

use super::{RowState, RunningCommandSets, StopAnswer};
use crate::command::channel::stop::StoppedCommandParties;
use crate::driver::contract::ProviderDriver;
use crate::port::running_command_publisher::{CommandStopCause, StopCommandParams};

impl RunningCommandSets {
    /// A stop for `cause`, carried out by the session's `driver`: answered once the provider
    /// acknowledged it, with the parties of the command's wrapper it reached; at once and with no
    /// parties for a command that is not running; and for a command whose stop was already sent
    /// as that stop is answered, with the parties it reached. Fails with the provider's refusal,
    /// the row then drawn as it was.
    pub async fn stop(
        &self,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        command_id: &CommandId,
        cause: CommandStopCause,
    ) -> Result<StoppedCommandParties, HandlerError> {
        let sent = {
            let mut sessions = self.lock();
            let Some(commands) = sessions.get_mut(&session_id) else {
                return Ok(StoppedCommandParties::default());
            };
            let Some(row) = commands.row_mut(command_id) else {
                return Ok(StoppedCommandParties::default());
            };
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
                    commands.publish_commands();
                    Ok((answer, shell))
                }
            }
        };
        let (answer, shell) = match sent {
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
            match self.command_params(session_id, command_id) {
                Ok(command) => driver
                    .stop_command(StopCommandParams { command, cause })
                    .await
                    .map_err(HandlerError::from),
                Err(refusal) => Err(refusal.into()),
            }
        };
        let error = match stopped {
            Ok(parties) => {
                pending.answer.send_replace(Some(Ok(parties.clone())));
                return Ok(parties);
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

impl Drop for PendingStop<'_> {
    fn drop(&mut self) {
        if matches!(*self.answer.borrow(), Some(Ok(_))) {
            return;
        }
        self.sets
            .update_row(self.session_id, self.command_id, |row| {
                if let RowState::Stopping { was_foreground } = row.state
                    && row
                        .stop_answer
                        .as_ref()
                        .is_some_and(|answer| answer.same_channel(&self.answer.subscribe()))
                {
                    row.state = if was_foreground {
                        RowState::Foreground
                    } else {
                        RowState::Background
                    };
                    row.stop_answer = None;
                }
            });
    }
}
