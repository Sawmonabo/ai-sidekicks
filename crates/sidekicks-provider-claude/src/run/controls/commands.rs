//! Controls tied to one Claude command, including commands in a separate review process.

use std::sync::Arc;

use sidekicks_provider::command::channel::stop::{COMMAND_STOP_WAIT, StoppedCommandParties};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::running_command_publisher::{
    CommandStopCause, RunningCommandStart, StopCommandParams,
};

use super::{ClaudeRunControls, confirmed_move};
use crate::delivery::commands::{ClaudeHeldCommand, ClaudeTaskOwner};
use crate::intervention::{request_claude_background_task, stop_on_cut_write};
use crate::run::start::claude_session_unavailable;
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::control::ClaudeControlRequest;

struct Target {
    process: Arc<dyn ClaudeProcessChannel>,
    command: ClaudeHeldCommand,
    current: Arc<dyn Fn() -> Option<ClaudeHeldCommand> + Send + Sync>,
}

impl Target {
    fn guard(&self, can_send: fn(&ClaudeHeldCommand) -> bool) -> ClaudeControlGuard {
        let current = Arc::clone(&self.current);
        Arc::new(move || current().is_some_and(|command| can_send(&command)))
    }
}

impl ClaudeRunControls {
    /// Stops a running command with Claude Code's `stop_task` to the process that runs it, the
    /// session's own or one apart from it such as a staged review's, then through its wrapper's
    /// channel to the wrapper and every party under it, answering once Claude Code acknowledged
    /// the stop, with the parties the wrapper's stop reached. The command's row ends on the task's
    /// own notification; for the person's stop the run that started it is then told the person
    /// stopped it, and an undo's tells no run, since the undo cuts its turns. Fails
    /// `NoLiveSession`, as Claude Code refuses or the request fails, and as the wrapper's stop
    /// cannot be written; a request whose write was cut stops that process first.
    pub(crate) async fn stop_command(
        &self,
        params: &StopCommandParams,
    ) -> Result<StoppedCommandParties, DriverError> {
        let StopCommandParams { command, cause } = params;
        let task_id = command.command_id.as_str();
        let stop = ClaudeControlRequest::StopTask {
            task_id: task_id.to_owned(),
        };
        let target = self.command_target(command).ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveRun,
                command.session_id,
                Some(command.run_id),
            )
        })?;
        let process = &target.process;
        // Read before the stop, whose notification ends the row and lets its wrapper go, so the
        // processes of the wrapper and of each party under it are pinned while they still run.
        let wrapper = self
            .command_channels
            .command_output
            .port()
            .and_then(|sets| sets.command_wrapper(command));
        let wrapper = match wrapper {
            Some((channel, party)) => channel
                .prepare_stop(party)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            None => None,
        };
        if let Err(error) = process
            .send_control_request_if(stop, Some(target.guard(|_| true)), None)
            .await
        {
            stop_on_cut_write(&**process, &error).await;
            return Err(error.into());
        }
        // After the stop Claude Code answered, so the task is marked stopped before its shell ends.
        let parties = match wrapper {
            Some(parties) => parties
                .stop(COMMAND_STOP_WAIT)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            None => StoppedCommandParties::default(),
        };
        if *cause == CommandStopCause::Person {
            self.tell_command_stopped(command.session_id, &target.command, process)
                .await;
        }
        Ok(parties)
    }

    // Resolve the process that owns this exact task, including a staged review.
    fn command_target(&self, params: &RunningCommandStart) -> Option<Target> {
        let params = params.clone();
        let channels = Arc::downgrade(&self.command_channels);
        let slots = self.start.slots.clone();
        let streams = Arc::downgrade(&self.start.streams);
        let resolve = move || {
            let task_id = params.command_id.as_str();
            let matches_start = |held: &ClaudeHeldCommand| params.identifies(&held.start);
            if let Some(apart) =
                channels
                    .upgrade()?
                    .apart_command(params.session_id, task_id, matches_start)
            {
                return Some((apart.process, apart.command));
            }
            let live = slots.live_session(params.session_id)?;
            let held = streams
                .upgrade()?
                .get(params.session_id)?
                .held_command(task_id)
                .filter(matches_start)?;
            let (ClaudeTaskOwner::Lead(account) | ClaudeTaskOwner::Helper(account, _)) =
                &held.owner
            else {
                return None;
            };
            live.account
                .admission()
                .filter(|(_, current)| current.ptr_eq(account))?;
            slots
                .live_session(params.session_id)
                .filter(|now| Arc::ptr_eq(now, &live))?;
            Some((Arc::clone(&live.channel), held))
        };
        let (process, command) = resolve()?;
        let original = Arc::downgrade(&process);
        let held = command.clone();
        let current = Arc::new(move || {
            let (process, task) = resolve()?;
            (original.ptr_eq(&Arc::downgrade(&process)) && held.same_task(&task)).then_some(task)
        });
        Some(Target {
            process,
            command,
            current,
        })
    }

    /// Move a foreground command through the process running its tool call. A provider task
    /// update can confirm a missing receipt only while that exact command is still running.
    pub(crate) async fn move_command_to_background(
        &self,
        params: &RunningCommandStart,
    ) -> Result<bool, DriverError> {
        let Some(target) = self.command_target(params) else {
            return Ok(false);
        };
        let command = &target.command;
        let Some(call) = command.start.tool_call_id.as_ref() else {
            return Ok(false);
        };
        if !command.start.can_move_to_background {
            return Ok(false);
        }
        let guard = target.guard(|held| held.start.can_move_to_background);
        let moved =
            request_claude_background_task(&*target.process, call.as_str(), Some(guard), None)
                .await;
        confirmed_move(moved, || {
            (target.current)().is_some_and(|held| command.moved(&held))
        })
    }
}
