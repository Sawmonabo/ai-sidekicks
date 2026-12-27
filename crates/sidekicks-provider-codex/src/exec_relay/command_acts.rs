//! The person's acts on a Codex command, and an undo's stop of one. A stop of a command the wrapper
//! runs takes the wrapper's end ladder, then Codex's own terminate, so Codex records the terminal
//! stopped; any other is Codex's own background terminal, stopped through the service and answered
//! done only when Codex says it terminated. Every terminate names the terminal by the conversation
//! and the `processId` Codex reported on the command's item, read from the session's open row.
//! Typed input goes to the executor, sent again under the same write id when its answer is late,
//! which the executor takes once.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::COMMAND_TERMINAL_END_OF_INPUT;
use sidekicks_provider::command::channel::stop::{COMMAND_STOP_WAIT, StoppedCommandParties};
use sidekicks_provider::command::running_set::{not_stopped, takes_no_input};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::running_command_publisher::{
    RunningCommandStart, StopCommandParams, WriteCommandInputParams,
};
use sidekicks_std::mutex_lock::lock;

use crate::exec_relay::executor::CodexExecutor;
use crate::exec_relay::methods::PROCESS_WRITE_METHOD;
use crate::exec_relay::terminate_hold::WrapperStop;
use crate::exec_relay::{CodexExecRelay, RelayedCommand};
use crate::lifecycle::CodexDriver;
use crate::session::background_terminals::terminate_codex_running_command;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::lifecycle_call::CodexRunningCommandReading;
use crate::session::lifecycle_call::call_codex_lifecycle;
use crate::transport::connection::CodexRequests;

/// How long one write waits for the executor's answer before it is sent again.
const WRITE_WAIT: Duration = Duration::from_secs(5);

/// The existing end-of-input act sent on a command's streamed input.
const STREAM_END_OF_INPUT: &str = "\u{4}";

// The executor's answer to a write.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum WriteStatus {
    Accepted,
    UnknownProcess,
    StdinClosed,
    Starting,
}

#[derive(Deserialize)]
struct WriteAnswer {
    status: WriteStatus,
}

impl CodexRunningCommandReading {
    // Use the connection the owning queue returned, even if the service changes
    // while the wrapper is stopping.
    async fn terminate(
        self,
        driver: &CodexDriver,
        start: &RunningCommandStart,
    ) -> Result<bool, CodexError> {
        let connection = self.connection?;
        let verify = || {
            if driver.holds_attempt(start) {
                Ok(())
            } else {
                Err(CodexError::Driver(not_stopped(&start.command_id).into()))
            }
        };
        match terminate_codex_running_command(
            CodexRequests::for_command(&connection, &verify),
            &self.thread_id,
            start.command_id.as_str(),
            self.terminal_process_id.as_deref(),
        )
        .await
        {
            Err(CodexError::Driver(DriverError::Refused(error)))
                if error.code == RefusalCode::AgentCommandNotStopped =>
            {
                Ok(false)
            }
            result => result,
        }
    }
}

impl CodexDriver {
    // A retry keeps its output but replaces its executor. A replacement command
    // can reuse both native ids while the terminal list is in flight.
    fn holds_attempt(&self, start: &RunningCommandStart) -> bool {
        self.ports.command_output.port().is_some_and(|sets| {
            sets.command_start(start.session_id, &start.command_id, |held| {
                held.output_id == start.output_id && held.process_id == start.process_id
            })
            .is_some()
        })
    }

    /// Stops the command `params` names, whatever its cause, since Codex is told no words of it:
    /// through its wrapper where one runs it, then with Codex's terminate of the terminal its
    /// item's `processId` names, answered done once it ended, a terminal Codex no longer holds
    /// included, with the parties the wrapper's stop reached; otherwise as Codex's background
    /// terminal, answered done only on Codex's `terminated: true`. A command whose item already
    /// ended, or whose process exited while its item is still open, is answered done, and so is
    /// one whose item ended during the stop once its process ended within the wait. A command its
    /// wrapper ended is answered done with the parties the stop reached even where Codex could not
    /// be told its terminal stopped, which is logged. Refused `agent.command.notStopped` when it
    /// still runs, or when its wrapper did not end it and its open item names no terminal; fails as
    /// the session's live record is missing there, as the command's item cannot be read, so Codex
    /// would not be told of its end, and as the service's request fails. A command whose start is
    /// still held for its before-capture is answered done: its start is refused and never runs.
    pub(crate) async fn stop_command(
        &self,
        params: StopCommandParams,
    ) -> Result<StoppedCommandParties, DriverError> {
        let mut params = params.command;
        // Approval can fill the original executor after the provisional row
        // was captured. An already paired command can still use its wrapper
        // when the conversation no longer answers.
        let reading = self.read_running_command(&params).await;
        if params.process_id.is_none()
            && let Ok(Some(held)) = &reading
        {
            params.process_id.clone_from(&held.executor_process_id);
        }
        if !self.holds_attempt(&params) {
            self.require_command_gone(&params)?;
            return Ok(StoppedCommandParties::default());
        }
        let Some((relay, command)) = self.find_relayed(&params, CodexExecRelay::relayed_command)
        else {
            match self.find_relayed(&params, CodexExecRelay::exited_command) {
                // Its process ended on its own while its item is still open: the stop is done
                // whatever Codex's terminate answers for the terminal it let go, and with none
                // where the terminal cannot be named.
                Some((_relay, _command)) => {
                    if let Some(terminal) = reading? {
                        terminal.terminate(self, &params).await?;
                    }
                }
                None => {
                    self.stop_background_terminal(&params, reading?).await?;
                }
            }
            return Ok(StoppedCommandParties::default());
        };
        // A start still held for its before-capture is answered with an error and never runs;
        // the stop answers once its window closed empty.
        if let Some(settled) = relay.stop_held_start(&command.executor_process_id) {
            // The hold's task drops its sender once settled, so the wait ends as it closes.
            settled.await.unwrap_or_default();
            return Ok(StoppedCommandParties::default());
        }
        let executor = relay.executor();
        // Keep observing this process even if its item ends during the stop.
        let exited = executor
            .as_ref()
            .and_then(|executor| executor.watch_started_exit(&command.executor_process_id));
        let (stop, parties) = match executor {
            Some(executor) => {
                relay
                    .stop_through_wrapper(
                        &executor,
                        params.command_id.as_str(),
                        &command,
                        COMMAND_STOP_WAIT,
                    )
                    .await
            }
            None => (WrapperStop::UseExecutor, StoppedCommandParties::default()),
        };
        let terminal = match stop {
            // A command still running after its wrapper was asked is refused before Codex's
            // terminate, which would kill the wrapper while it ends its command's group.
            WrapperStop::StillRunning => return Err(not_stopped(&params.command_id).into()),
            // The command ended: the terminate only has Codex record its terminal stopped, so a
            // failure there leaves the stop done, with the parties it reached.
            WrapperStop::Ended => {
                let recorded = match reading {
                    Ok(reading) => match reading {
                        Some(terminal) => terminal.terminate(self, &params).await.map(drop),
                        None => Ok(()),
                    },
                    Err(error) => Err(error),
                };
                if let Err(error) = recorded {
                    tracing::warn!(
                        session_id = %params.session_id,
                        command_id = params.command_id.as_str(),
                        error = &error as &(dyn Error + 'static),
                        "codex could not be told a command its wrapper ended stopped its terminal"
                    );
                }
                return Ok(parties);
            }
            // With no open row the item ended during the stop, so only the end checks below tell
            // whether its process still runs.
            WrapperStop::UseExecutor => reading?,
        };
        let is_terminated = match terminal {
            Some(terminal) => terminal.terminate(self, &params).await?,
            None => false,
        };
        if is_terminated {
            return Ok(parties);
        }
        // The terminal can end while the service is answering the stop. Match its own process
        // even if the provider closes its item before the stop receives the answer.
        if relay
            .exited_command(params.session_id, &params.command_id)
            .is_some_and(|ended| ended == command)
        {
            return Ok(parties);
        }
        if let Some(mut exited) = exited
            && tokio::time::timeout(COMMAND_STOP_WAIT, exited.wait_for(Option::is_some))
                .await
                .is_ok_and(|result| result.is_ok())
        {
            return Ok(parties);
        }
        Err(not_stopped(&params.command_id).into())
    }

    /// Writes the person's input to the command `params` names, its end of input as the byte a
    /// terminal reads as one. Refused `agent.command.takesNoInput` for a command the relay does not
    /// hold, whose input closed or that the executor no longer runs, and `provider.timeout` when
    /// neither the write nor its one resend was answered in time.
    pub(crate) async fn write_command_input(
        &self,
        params: WriteCommandInputParams,
    ) -> Result<(), DriverError> {
        let command_id = &params.command.command_id;
        let found = self
            .find_relayed(&params.command, CodexExecRelay::relayed_command)
            .and_then(|(relay, command)| Some((relay.executor()?, command)));
        let Some((executor, command)) = found else {
            return Err(takes_no_input(command_id).into());
        };
        let mut text = params.text.unwrap_or_default();
        if params.is_end_of_input {
            text.push_str(if command.has_terminal {
                COMMAND_TERMINAL_END_OF_INPUT
            } else {
                STREAM_END_OF_INPUT
            });
        }
        write_input(&executor, &command, &text, command_id).await
    }

    // Stops the command `params` names, which the relay does not hold, as Codex's background
    // terminal, reading where it runs from the session's open row.
    async fn stop_background_terminal(
        &self,
        params: &RunningCommandStart,
        reading: Option<CodexRunningCommandReading>,
    ) -> Result<(), DriverError> {
        if let Some(reading) = reading
            && reading.terminate(self, params).await?
        {
            return Ok(());
        }
        self.require_command_gone(params)
    }

    // The command can also end during the read. A missing reading alone
    // does not prove that a command on another queue has stopped.
    fn require_command_gone(&self, params: &RunningCommandStart) -> Result<(), DriverError> {
        if self
            .ports
            .command_output
            .port()
            .is_some_and(|sets| !sets.has_running_command(params))
        {
            return Ok(());
        }
        Err(not_stopped(&params.command_id).into())
    }

    // The session's record of the command item `params` names, with the terminal id Codex
    // reported for it; `None` where the session holds no open row for the item. Fails as the
    // session's live record is missing or its task does not answer.
    async fn read_running_command(
        &self,
        params: &RunningCommandStart,
    ) -> Result<Option<CodexRunningCommandReading>, CodexError> {
        let inbound = match self.agents.for_binding(&params.binding_id) {
            Some(parts) => parts.slots.require_live(params.session_id)?,
            None => self.sessions.slots.require_live(params.session_id)?,
        };
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::ReadRunningCommand {
            start: params.clone(),
            reply,
        })
        .await
    }

    // The relay and record of the command `params` names that `read` answers from a
    // relay, among every service's relay.
    fn find_relayed(
        &self,
        params: &RunningCommandStart,
        read: impl Fn(&CodexExecRelay, SessionId, &CommandId) -> Option<RelayedCommand>,
    ) -> Option<(Arc<CodexExecRelay>, RelayedCommand)> {
        self.registry.services().into_iter().find_map(|service| {
            let relay = service.exec_relay()?;
            let command = read(&relay, params.session_id, &params.command_id)?;
            command.owns_start(params).then_some((relay, command))
        })
    }
}

impl CodexExecRelay {
    /// The executor the relay runs now.
    pub(super) fn executor(&self) -> Option<Arc<CodexExecutor>> {
        lock(&self.executor).clone()
    }
}

/// Sends `text` to `command`'s process, once more under the same write id when the first answer
/// is late or the process still starts. Refused as [`CodexDriver::write_command_input`] says.
pub(super) async fn write_input(
    executor: &CodexExecutor,
    command: &RelayedCommand,
    text: &str,
    command_id: &CommandId,
) -> Result<(), DriverError> {
    let params = json!({
        "processId": command.executor_process_id,
        "chunk": STANDARD.encode(text),
        "writeId": mint_uuid_v7().to_string(),
    });
    for _attempt in 0..2 {
        let Some(answer) = executor
            .request_within(PROCESS_WRITE_METHOD, &params, WRITE_WAIT)
            .await?
        else {
            continue;
        };
        let status = serde_json::from_str::<WriteAnswer>(answer.get())
            .map_err(|error| CodexError::Transport {
                detail: "The Codex executor's answer to a write is unreadable.".to_owned(),
                cause: Some(Box::new(error)),
            })?
            .status;
        match status {
            WriteStatus::Accepted => return Ok(()),
            WriteStatus::UnknownProcess | WriteStatus::StdinClosed => {
                return Err(takes_no_input(command_id).into());
            }
            WriteStatus::Starting => {}
        }
    }
    Err(DomainError::new(
        "The Codex executor did not take the input in time.",
        RefusalCode::ProviderTimeout,
    )
    .with_detail(json!({ "commandId": command_id }))
    .into())
}
