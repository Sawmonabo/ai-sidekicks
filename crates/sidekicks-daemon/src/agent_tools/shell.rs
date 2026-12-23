//! The calling run's commands in its session's shared terminals.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use sidekicks_agent::tools::shell::{ShellRunArguments, ShellWaitArguments};
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalStartFailure;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::posture::{ExecutionPostureService, SharedShellAccess};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunProvider, RunStateReader, read_run_provider};
use sidekicks_session::run::stored_state_change::read_stored_run_state_change;
use sidekicks_shell::command::ShellCommand;
use sidekicks_shell::sandbox::SandboxOwner;
use sidekicks_shell::table::{CommandPreparation, ShellTable};
use sidekicks_shell::write::run_command::{ShellRunCommand, ShellRunStart};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::machine::local::read_local_machine;

use super::AgentToolError;

type Answers = Mutex<HashMap<(SessionId, CommandId), Arc<ShellCommand>>>;

/// Commands remain collectible until their last answer or the end of the initiating run.
pub(crate) struct ShellTools {
    postures: Arc<ExecutionPostureService>,
    shells: Arc<ShellTable>,
    running: Arc<RunningCommandSets>,
    answers: Arc<Answers>,
    _changes: FollowerAttachment,
}

impl ShellTools {
    /// Follows committed run transitions. A command continues in the shell after the run
    /// lets go, even when the provider is gone.
    pub(crate) fn new(
        postures: Arc<ExecutionPostureService>,
        shells: Arc<ShellTable>,
        running: Arc<RunningCommandSets>,
        followers: &Arc<SessionEventFollowers>,
    ) -> Self {
        let answers = Arc::new(Answers::default());
        let commands = Arc::clone(&answers);
        let changes = followers.follow_all(move |event| {
            let envelope = &event.envelope;
            if lock(&commands).is_empty() {
                return Ok(());
            }
            if let Some(change) =
                read_stored_run_state_change(envelope.event_type().as_str(), envelope.payload())?
            {
                let state = RunState::from(change.new_state());
                if state == RunState::Running {
                    return Ok(());
                }
                lock(&commands).retain(|_, command| {
                    if command.run_id() != *change.run_id() {
                        return true;
                    }
                    command.run_idle();
                    !state.is_terminal()
                });
            }
            Ok(())
        });
        Self {
            postures,
            shells,
            running,
            answers,
            _changes: changes,
        }
    }

    /// Describes each open shell in tab order, naming the agent or device holding it.
    pub(super) async fn list(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        run: RunId,
    ) -> Result<String, AgentToolError> {
        let sandbox = self.sandbox_owner(pool, session, run).await?;
        let shells = self.shells.command_list(session, sandbox).await;
        if shells.is_empty() {
            return Ok(
                "This session has no shells open. shell_run opens one when you leave out \
                       terminal_id."
                    .to_owned(),
            );
        }
        let machine = read_local_machine(pool)
            .await
            .map_err(AgentToolError::failed)?;
        pool.read(ReadLength::Short, move |reader| {
            let agents = RunAgentReader::new(reader);
            let mut lines = Vec::with_capacity(shells.len());
            for (shell, reports) in shells {
                let holder = match shell.holder {
                    Some(holder) => {
                        if let Some(run) = holder.holder_run_id {
                            let agent = agents
                                .read_agent_binding(&session, &run)
                                .map_err(AgentToolError::failed)?;
                            format!("held by {}'s run", agent.name.as_str())
                        } else {
                            let id = holder.holder_device_id.as_str();
                            let device = machine
                                .as_ref()
                                .filter(|machine| machine.machine_id.as_str() == id)
                                .map_or(id, |machine| machine.name.as_str());
                            format!("held by the person on {device}")
                        }
                    }
                    None => "held by nobody".to_owned(),
                };
                let marks = if reports { "reports marks" } else { "no marks" };
                lines.push(format!(
                    "{} · {} · {holder} · {marks}",
                    shell.terminal_id.as_str(),
                    shell.title.as_str()
                ));
            }
            Ok(lines.join("\n"))
        })
        .await
    }

    /// Starts a single line on a marked, idle prompt and collects its first answer.
    pub(super) async fn run(
        &self,
        pool: &DatabaseReadPool,
        providers: &ProviderRegistry,
        call: &CallbackToolInvocation,
        access: SharedShellAccess,
        arguments: ShellRunArguments,
    ) -> Result<String, AgentToolError> {
        let session = call.session_id;
        let run = call.run_id;
        let sandboxed = access.is_sandboxed();
        let provider = active_provider(pool, session, run).await?;
        let id = CommandId::new(call.tool_call_id.as_str().to_owned())
            .expect("a tool call id fits a command id");
        if self
            .running
            .running_starts(session)
            .iter()
            .any(|row| row.command_id == id)
        {
            return Err(duplicate());
        }
        let can_move_to_background = providers
            .supports(&provider.provider, DriverCapabilityFlag::CommandBackground)
            .map_err(AgentToolError::failed)?
            == Some(true);
        let start = CommandStart {
            session_id: session,
            run_id: run,
            command_id: id.clone(),
            tool_call_id: Some(call.tool_call_id.clone()),
            binding_id: provider.binding_id.clone(),
            name: arguments.command,
            started_at: WireInstant::now(),
            line: None,
            process_id: None,
            is_backgrounded: false,
            can_move_to_background,
            holds_output_while_waiting: false,
            accepts_input: true,
        };
        let prepared = self
            .shells
            .prepare_command(
                start,
                arguments.terminal_id,
                &self.running,
                access,
                providers
                    .lookup(&provider.provider)
                    .map_err(AgentToolError::failed)?,
            )
            .await
            .map_err(command_error)?;
        let command = match prepared {
            CommandPreparation::Ready(command) => command,
            CommandPreparation::SelectionRequired => {
                return Err(AgentToolError::Refused(
                    "Not run: this session has shells open, so name one. Call shell_list to see \
                     them."
                        .to_owned(),
                ));
            }
            CommandPreparation::DidNotStart(cause) => {
                let shell = if sandboxed {
                    "sandboxed shell"
                } else {
                    "shell"
                };
                let reason = match cause {
                    TerminalStartFailure::SystemLimitReached {} => {
                        "The system cannot allocate another terminal or process."
                    }
                    TerminalStartFailure::WorkingFolderGone {} => {
                        "The session's working folder is missing or no longer a directory."
                    }
                    TerminalStartFailure::ServiceStopping {} => {
                        "The background service is stopping."
                    }
                    TerminalStartFailure::DiskFull {} => "There is no room for the startup files.",
                    TerminalStartFailure::WorkingFolderAccessDenied {} => {
                        "Access to the session's working folder was denied."
                    }
                    TerminalStartFailure::ProgramNotFound { .. } => {
                        "The shell program was not found."
                    }
                    TerminalStartFailure::Other {} => "The background service logged the failure.",
                };
                return Err(AgentToolError::Refused(format!(
                    "Not run: the {shell} could not start. {reason}"
                )));
            }
            CommandPreparation::Exited => {
                return Err(AgentToolError::Refused(
                    "Not run: the shell exited before it could accept the command.".to_owned(),
                ));
            }
        };
        let key = (session, id);
        match lock(&self.answers).entry(key.clone()) {
            Entry::Occupied(_) => return Err(duplicate()),
            Entry::Vacant(entry) => {
                entry.insert(Arc::clone(&command));
            }
        }
        let mut reservation = Reservation {
            answers: &self.answers,
            command: &command,
            key: Some(key),
        };
        // Close the race with a run ending while the shell opened, now that the follower sees it.
        if active_provider(pool, session, run).await?.binding_id != provider.binding_id {
            return Err(access_refused());
        }
        let terminal = command.terminal_id.as_str();
        let started = match self
            .shells
            .run_command(Arc::clone(&command))
            .await
            .map_err(command_error)?
        {
            ShellRunStart::ReportsNoMarks => {
                return Err(AgentToolError::Refused(format!(
                    "Not run: shell {terminal} reports no command marks, so a command in it cannot \
                     be followed. Pick a shell that reports marks from shell_list."
                )));
            }
            ShellRunStart::Busy => {
                return Err(AgentToolError::Refused(format!(
                    "Not run: shell {terminal} is busy with a command that has not ended. Wait on \
                     it with shell_wait, or pick another shell."
                )));
            }
            ShellRunStart::NotIdle => {
                return Err(AgentToolError::Refused(format!(
                    "Not run: someone typed into shell {terminal} since its last prompt, and your \
                     command would join their half-typed line. Pick another shell, or ask the \
                     person."
                )));
            }
            ShellRunStart::Started(started) => started,
        };
        reservation.key = None;
        self.collect(session, &command, Some(started)).await
    }

    async fn sandbox_owner(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        run: RunId,
    ) -> Result<Option<SandboxOwner>, AgentToolError> {
        let posture = self
            .postures
            .resolved_posture_for(&run)
            .ok_or_else(access_refused)?;
        if posture.permission_level() == PermissionLevel::Sandboxed {
            Ok(Some((
                run,
                active_provider(pool, session, run).await?.binding_id,
            )))
        } else {
            Ok(None)
        }
    }

    /// A sandbox command and its output stay with the run that owns its terminal.
    pub(super) async fn wait(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        run: RunId,
        arguments: ShellWaitArguments,
    ) -> Result<String, AgentToolError> {
        let sandbox = self.sandbox_owner(pool, session, run).await?;
        let command = lock(&self.answers)
            .get(&(session, arguments.command_id.clone()))
            .filter(|command| command.visible_to(sandbox.as_ref()))
            .cloned()
            .ok_or_else(|| unknown(&arguments.command_id))?;
        self.collect(session, &command, None).await
    }

    async fn collect(
        &self,
        session: SessionId,
        command: &Arc<ShellCommand>,
        started: Option<ShellRunCommand>,
    ) -> Result<String, AgentToolError> {
        let result = command.wait(started).await;
        if result.is_err() || matches!(&result, Ok(Some(answer)) if answer.ended) {
            release_answer(&self.answers, (session, command.id().clone()), command);
        }
        let answer = result
            .map_err(command_error)?
            .ok_or_else(|| unknown(command.id()))?;
        if answer.failed {
            Err(AgentToolError::Refused(answer.words))
        } else {
            Ok(answer.words)
        }
    }
}

// A canceled admission must not leave a command waiting for a write that will never happen.
struct Reservation<'tools> {
    answers: &'tools Answers,
    command: &'tools Arc<ShellCommand>,
    key: Option<(SessionId, CommandId)>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            release_answer(self.answers, key, self.command);
        }
    }
}

// A run can end and free its command id while an earlier caller is still waiting.
fn release_answer(answers: &Answers, key: (SessionId, CommandId), command: &Arc<ShellCommand>) {
    if let Entry::Occupied(entry) = lock(answers).entry(key)
        && Arc::ptr_eq(entry.get(), command)
    {
        entry.remove();
    }
}

/// A command lost the authority it held when the approval started.
pub(super) fn access_refused() -> AgentToolError {
    AgentToolError::Refused(SharedShellAccess::REFUSAL.to_owned())
}

async fn active_provider(
    pool: &DatabaseReadPool,
    session: SessionId,
    run: RunId,
) -> Result<RunProvider, AgentToolError> {
    let inactive =
        || AgentToolError::Refused("Not run: the calling run is no longer active.".to_owned());
    pool.read(ReadLength::Short, move |reader| {
        let current = RunStateReader::new(reader).read_run(&run)?;
        if !current.is_some_and(|current| {
            current.session_id == session && current.state == RunState::Running
        }) {
            return Err(inactive());
        }
        read_run_provider(reader, &run)?.ok_or_else(inactive)
    })
    .await
}

fn unknown(id: &CommandId) -> AgentToolError {
    AgentToolError::Refused(format!(
        "No command \"{}\" waits for an answer in this session.",
        id.as_str()
    ))
}

fn duplicate() -> AgentToolError {
    AgentToolError::Refused("Not run: this command id is already in use.".to_owned())
}

fn command_error(error: HandlerError) -> AgentToolError {
    match error {
        HandlerError::Canceled => access_refused(),
        HandlerError::Refused(refusal) if refusal.code == RefusalCode::TerminalNotFound => {
            AgentToolError::Refused(format!(
                "Not run: {}. Call shell_list to see the available shells.",
                refusal.message
            ))
        }
        HandlerError::Refused(refusal) => AgentToolError::Refused(refusal.message),
        HandlerError::Internal(error) => AgentToolError::Failed(error),
    }
}
