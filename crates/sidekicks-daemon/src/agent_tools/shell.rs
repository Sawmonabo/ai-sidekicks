//! The calling run's commands in its session's shared terminals.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use sidekicks_agent::tools::shell::{ShellRunArguments, ShellWaitArguments};
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::callback_tools::host::CallbackToolApprovalBasis;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::posture::{ExecutionPostureService, SharedShellAccess};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_provider};
use sidekicks_session::run::stored_state_change::read_stored_run_state_change;
use sidekicks_shell::command::ShellCommand;
use sidekicks_shell::table::ShellTable;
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
    ) -> Result<String, AgentToolError> {
        let shells = self.shells.command_list(session).await;
        if shells.is_empty() {
            return Ok("This session has no shells open. shell_run opens one when you leave out terminal_id.".to_owned());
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
        basis: CallbackToolApprovalBasis,
        arguments: ShellRunArguments,
    ) -> Result<String, AgentToolError> {
        let session = call.session_id;
        let run = call.run_id;
        let access = SharedShellAccess::new(Arc::clone(&self.postures), run, basis)
            .ok_or_else(|| AgentToolError::Refused(SharedShellAccess::REFUSAL.to_owned()))?;
        let inactive =
            || AgentToolError::Refused("Not run: the calling run is no longer active.".to_owned());
        let provider = pool
            .read(ReadLength::Short, move |reader| {
                let current = RunStateReader::new(reader).read_run(&run)?;
                if !current.is_some_and(|current| {
                    current.session_id == session && current.state == RunState::Running
                }) {
                    return Err(inactive());
                }
                read_run_provider(reader, &run)?.ok_or_else(inactive)
            })
            .await?;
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
            binding_id: provider.binding_id,
            name: arguments.command,
            started_at: WireInstant::now(),
            line: None,
            process_id: None,
            is_backgrounded: false,
            can_move_to_background,
            holds_output_while_waiting: false,
            accepts_input: true,
        };
        let terminal = arguments.terminal_id;
        let prepared = self
            .shells
            .prepare_command(start, terminal.clone(), &self.running, access)
            .await;
        let command = match prepared {
            Ok(Some(command)) => command,
            Ok(None) => return Err(AgentToolError::Refused(
                "Not run: this session has shells open, so name one. Call shell_list to see them."
                    .to_owned(),
            )),
            Err(HandlerError::Refused(_)) => {
                let reason = terminal.map_or_else(
                    || "Not run: this session cannot open a shell.".to_owned(),
                    |terminal| {
                        format!(
                            "No shell \"{}\" in this session. Call shell_list to see them.",
                            terminal.as_str()
                        )
                    },
                );
                return Err(AgentToolError::Refused(reason));
            }
            Err(error) => return Err(AgentToolError::failed(error)),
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
            key: Some(key),
        };
        // Close the race with a run ending while the shell opened, now that the follower sees it.
        let current = pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, AgentToolError>(RunStateReader::new(reader).read_run(&run)?)
            })
            .await?;
        if !current.is_some_and(|current| current.state == RunState::Running) {
            return Err(inactive());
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
                    "Not run: shell {terminal} reports no command marks, so a command in it cannot be followed. Pick a shell that reports marks from shell_list."
                )));
            }
            ShellRunStart::Busy => {
                return Err(AgentToolError::Refused(format!(
                    "Not run: shell {terminal} is busy with a command that has not ended. Wait on it with shell_wait, or pick another shell."
                )));
            }
            ShellRunStart::NotIdle => {
                return Err(AgentToolError::Refused(format!(
                    "Not run: someone typed into shell {terminal} since its last prompt, and your command would join their half-typed line. Pick another shell, or ask the person."
                )));
            }
            ShellRunStart::Started(started) => started,
        };
        reservation.key = None;
        self.collect(session, &command, Some(started)).await
    }

    /// Reads another answer only from a command belonging to the calling session.
    pub(super) async fn wait(
        &self,
        session: SessionId,
        arguments: ShellWaitArguments,
    ) -> Result<String, AgentToolError> {
        let command = lock(&self.answers)
            .get(&(session, arguments.command_id.clone()))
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
            let key = (session, command.id().clone());
            if let Entry::Occupied(entry) = lock(&self.answers).entry(key)
                && Arc::ptr_eq(entry.get(), command)
            {
                entry.remove();
            }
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
    key: Option<(SessionId, CommandId)>,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            lock(self.answers).remove(&key);
        }
    }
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
        HandlerError::Refused(refusal) => AgentToolError::Refused(refusal.message),
        error => AgentToolError::failed(error),
    }
}
