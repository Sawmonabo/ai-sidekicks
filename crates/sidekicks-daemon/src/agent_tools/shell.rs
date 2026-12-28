//! The calling run's commands in its session's shared terminals.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use sidekicks_agent::tools::shell;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::{TerminalAction, TerminalStartFailure};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::posture::{SharedShellAccess, ShellPermission};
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

type AnswerKey = (SessionId, RunId, CommandId);
type Answers = Mutex<HashMap<AnswerKey, Arc<ShellCommand>>>;

/// Commands remain collectible until their last answer or the end of the initiating run.
pub(crate) struct ShellTools {
    shells: Arc<ShellTable>,
    running: Arc<RunningCommandSets>,
    answers: Arc<Answers>,
    _changes: FollowerAttachment,
}

impl ShellTools {
    /// Follows committed run transitions. A command continues in the shell after the run
    /// lets go, even when the provider is gone.
    pub(crate) fn new(
        shells: Arc<ShellTable>,
        running: Arc<RunningCommandSets>,
        followers: &Arc<SessionEventFollowers>,
    ) -> Self {
        let answers = Arc::new(Answers::default());
        let commands = Arc::clone(&answers);
        let openings = Arc::downgrade(&running);
        let changes = followers.follow_all(move |event| {
            if let Some(running) = openings.upgrade() {
                running.observe_command_event(event);
            }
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
            shells,
            running,
            answers,
            _changes: changes,
        }
    }

    /// Access was captured before the approval wait. No tool arguments get
    /// interpreted again here, and no other terminal is a fallback.
    pub(super) async fn call(
        &self,
        pool: &DatabaseReadPool,
        providers: &ProviderRegistry,
        call: &CallbackToolInvocation,
        access: SharedShellAccess,
    ) -> Result<String, AgentToolError> {
        let session = call.session_id;
        let run = call.run_id;
        if call.terminal.is_some() || !access.belongs_to(run) {
            return Err(access_refused());
        }
        let provider = active_provider(pool, session, run).await?;
        access.admit(|| ()).ok_or_else(access_refused)?;
        let answer = match access.permission() {
            ShellPermission::Collect(id) if call.tool_name.as_str() == shell::WAIT => {
                let owner = (run, provider.binding_id);
                let command =
                    lock(&self.answers)
                        .iter()
                        .find_map(|((session_id, _, _), command)| {
                            (*session_id == session && command.issued() == Some(id))
                                .then(|| Arc::clone(command))
                        });
                let command = command
                    .filter(|command| command.authorize_wait(&owner, &access))
                    .ok_or_else(unknown)?;
                self.collect(session, &command, None, &access).await
            }
            ShellPermission::Directed { terminal, command } => {
                match (terminal.action, call.tool_name.as_str()) {
                    (TerminalAction::List, shell::LIST) => {
                        let sandbox = access.is_sandboxed().then_some((run, provider.binding_id));
                        self.list(pool, session, sandbox.as_ref(), &access).await
                    }
                    (TerminalAction::Read, shell::READ) => {
                        let sandbox = access.is_sandboxed().then_some((run, provider.binding_id));
                        self.shells
                            .command_output(session, sandbox.as_ref(), &access)
                            .map_err(command_error)
                    }
                    (TerminalAction::Run | TerminalAction::OpenAndRun, shell::RUN) => {
                        self.run(
                            pool,
                            providers,
                            call,
                            &access,
                            provider,
                            command.clone().ok_or_else(access_refused)?,
                        )
                        .await
                    }
                    _ => Err(access_refused()),
                }
            }
            ShellPermission::Collect(_) => Err(access_refused()),
        };
        access.admit(|| answer).ok_or_else(access_refused)?
    }

    async fn list(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        sandbox: Option<&SandboxOwner>,
        access: &SharedShellAccess,
    ) -> Result<String, AgentToolError> {
        let (shell, reports) = self
            .shells
            .command_entry(session, sandbox, access)
            .await
            .map_err(command_error)?;
        let machine = read_local_machine(pool)
            .await
            .map_err(AgentToolError::failed)?;
        let access = access.clone();
        pool.read(ReadLength::Short, move |reader| {
            access.admit(|| ()).ok_or_else(access_refused)?;
            let agents = RunAgentReader::new(reader);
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
            Ok(format!(
                "{} · {} · {holder} · {marks}",
                shell.terminal_id.as_str(),
                shell.title.as_str()
            ))
        })
        .await
    }

    /// Starts a single line on a marked, idle prompt and collects its first answer.
    async fn run(
        &self,
        pool: &DatabaseReadPool,
        providers: &ProviderRegistry,
        call: &CallbackToolInvocation,
        access: &SharedShellAccess,
        provider: RunProvider,
        command: NonEmptyText,
    ) -> Result<String, AgentToolError> {
        let session = call.session_id;
        let run = call.run_id;
        let sandboxed = access.is_sandboxed();
        let id = CommandId::new(call.tool_call_id.as_str().to_owned())
            .expect("a tool call id fits a command id");
        if self
            .running
            .running_starts(session)
            .iter()
            .any(|row| row.command_id == id && row.run_id == run)
        {
            return Err(duplicate());
        }
        let can_move_to_background = providers
            .supports(&provider.provider, DriverCapabilityFlag::CommandBackground)
            .map_err(AgentToolError::failed)?
            == Some(true);
        let start = CommandStart {
            provider: provider.provider.clone(),
            session_id: session,
            run_id: run,
            command_id: id.clone(),
            tool_call_id: Some(call.tool_call_id.clone()),
            expected_invocation: None,
            binding_id: provider.binding_id.clone(),
            name: command,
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
                &self.running,
                access.clone(),
                providers
                    .lookup(&provider.provider)
                    .map_err(AgentToolError::failed)?,
            )
            .await
            .map_err(command_error)?;
        let command = match prepared {
            CommandPreparation::Ready(command) => command,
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
        let key = (session, run, id);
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
                    "Shell {terminal} reports no command marks, so the command cannot be tracked."
                )));
            }
            ShellRunStart::Busy => {
                return Err(AgentToolError::Refused(format!(
                    "Shell {terminal} is busy with another command."
                )));
            }
            ShellRunStart::NotIdle => {
                return Err(AgentToolError::Refused(format!(
                    "Someone has already typed part of a command in shell {terminal}."
                )));
            }
            ShellRunStart::Started(started) => started,
        };
        reservation.key = None;
        self.collect(session, &command, Some(started), access).await
    }

    async fn collect(
        &self,
        session: SessionId,
        command: &Arc<ShellCommand>,
        started: Option<ShellRunCommand>,
        access: &SharedShellAccess,
    ) -> Result<String, AgentToolError> {
        let first = started.is_some();
        let result = command.wait(started, access).await;
        if first && result.is_err() || matches!(&result, Ok(Some(answer)) if answer.ended) {
            release_answer(
                &self.answers,
                (session, command.run_id(), command.id().clone()),
                command,
            );
        }
        let answer = result.map_err(command_error)?.ok_or_else(unknown)?;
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
    key: Option<AnswerKey>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            release_answer(self.answers, key, self.command);
        }
    }
}

// A run can end and free its command id while an earlier caller is still waiting.
fn release_answer(answers: &Answers, key: AnswerKey, command: &Arc<ShellCommand>) {
    if let Entry::Occupied(entry) = lock(answers).entry(key)
        && Arc::ptr_eq(entry.get(), command)
    {
        entry.remove();
    }
}

/// A command lost the authority it held when the approval started.
pub(super) fn access_refused() -> AgentToolError {
    AgentToolError::Denied(SharedShellAccess::REFUSAL.to_owned())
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

fn unknown() -> AgentToolError {
    AgentToolError::Refused("No output is available for this command handle.".to_owned())
}

fn duplicate() -> AgentToolError {
    AgentToolError::Refused("Not run: this command id is already in use.".to_owned())
}

fn command_error(error: HandlerError) -> AgentToolError {
    match error {
        HandlerError::Canceled => access_refused(),
        HandlerError::Refused(refusal) => AgentToolError::Refused(refusal.message),
        HandlerError::Internal(error) => AgentToolError::Failed(error),
    }
}
