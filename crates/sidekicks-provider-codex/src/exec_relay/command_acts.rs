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
use sidekicks_provider::command::running_set::takes_no_input;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::running_command_publisher::{
    RunningCommandParams, StopCommandParams, WriteCommandInputParams,
};
use sidekicks_std::mutex_lock::lock;

use crate::exec_relay::executor::CodexExecutor;
use crate::exec_relay::methods::PROCESS_WRITE_METHOD;
use crate::exec_relay::terminate_hold::WrapperStop;
use crate::exec_relay::{CodexExecRelay, RelayedCommand};
use crate::lifecycle::CodexDriver;
use crate::service::supervisor::CodexService;
use crate::session::background_terminals::terminate_codex_running_command;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::lifecycle_call::CodexRunningCommandReading;
use crate::session::lifecycle_call::call_codex_lifecycle;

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

// A command's background terminal as Codex reported it on the command's item.
struct CommandTerminal {
    thread_id: String,
    process_id: String,
}

impl CommandTerminal {
    // The terminal `reading` names; `None` where the item named no process.
    fn of(reading: CodexRunningCommandReading) -> Option<Self> {
        Some(Self {
            process_id: reading.terminal_process_id?,
            thread_id: reading.thread_id,
        })
    }

    // Asks `service`, the one the command runs on, to terminate the terminal, answering Codex's
    // `terminated`. Fails as the service has no connection or its request fails.
    async fn terminate(&self, service: &CodexService) -> Result<bool, CodexError> {
        let connection = service.connection()?;
        terminate_codex_running_command(&connection, &self.thread_id, &self.process_id).await
    }
}

impl CodexDriver {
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
        let params = params.command;
        let Some((service, relay, command)) =
            self.find_relayed(&params, CodexExecRelay::relayed_command)
        else {
            match self.find_relayed(&params, CodexExecRelay::exited_command) {
                // Its process ended on its own while its item is still open: the stop is done
                // whatever Codex's terminate answers for the terminal it let go, and with none
                // where the terminal cannot be named.
                Some((service, _relay, _command)) => {
                    let reading = self.read_running_command(&params).await?;
                    if let Some(terminal) = reading.and_then(CommandTerminal::of) {
                        terminal.terminate(&service).await?;
                    }
                }
                None => self.stop_background_terminal(&params).await?,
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
        // Taken first, so a process that ends during the read below is still seen.
        let exited = executor
            .as_ref()
            .and_then(|executor| executor.watch_started_exit(&command.executor_process_id));
        // Read before the wrapper ends the command, since the item's end then drops its record.
        let reading = self.read_running_command(&params).await;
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
                    Ok(reading) => match reading.and_then(CommandTerminal::of) {
                        Some(terminal) => terminal.terminate(&service).await.map(drop),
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
            WrapperStop::UseExecutor => match reading? {
                Some(reading) => {
                    let terminal = CommandTerminal::of(reading);
                    Some(terminal.ok_or_else(|| not_stopped(&params.command_id))?)
                }
                None => None,
            },
        };
        let is_terminated = match terminal {
            Some(terminal) => terminal.terminate(&service).await?,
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
            .and_then(|(_service, relay, command)| Some((relay.executor()?, command)));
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
        params: &RunningCommandParams,
    ) -> Result<(), DriverError> {
        let Some(reading) = self.read_running_command(params).await? else {
            return Ok(());
        };
        let Some(process_id) = reading.terminal_process_id else {
            return Err(not_stopped(&params.command_id).into());
        };
        let connection = reading.connection?;
        let is_terminated =
            terminate_codex_running_command(&connection, &reading.thread_id, &process_id).await?;
        if is_terminated {
            Ok(())
        } else {
            Err(not_stopped(&params.command_id).into())
        }
    }

    // The session's record of the command item `params` names, with the terminal id Codex
    // reported for it; `None` where the session holds no open row for the item. Fails as the
    // session's live record is missing or its task does not answer.
    async fn read_running_command(
        &self,
        params: &RunningCommandParams,
    ) -> Result<Option<CodexRunningCommandReading>, CodexError> {
        let inbound = match self.agents.for_binding(&params.binding_id) {
            Some(parts) => parts.slots.require_live(params.session_id)?,
            None => self.sessions.slots.require_live(params.session_id)?,
        };
        let item_id = params.command_id.as_str().to_owned();
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::ReadRunningCommand {
            item_id,
            reply,
        })
        .await
    }

    // The service, relay and record of the command `params` names that `read` answers from a
    // relay, among every service's relay.
    fn find_relayed(
        &self,
        params: &RunningCommandParams,
        read: impl Fn(&CodexExecRelay, SessionId, &CommandId) -> Option<RelayedCommand>,
    ) -> Option<(Arc<CodexService>, Arc<CodexExecRelay>, RelayedCommand)> {
        self.registry.services().into_iter().find_map(|service| {
            let relay = service.exec_relay()?;
            let command = read(&relay, params.session_id, &params.command_id)?;
            Some((service, relay, command))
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

// The refusal of a stop whose command still runs.
fn not_stopped(command_id: &CommandId) -> DomainError {
    DomainError::new(
        "The command is still running.",
        RefusalCode::AgentCommandNotStopped,
    )
    .with_detail(json!({ "commandId": command_id }))
}
