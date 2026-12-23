//! The commands each session's agents run, provider-neutral: one row per command the provider
//! reports, in start order, paired with the wrapper that runs it where one does, so its output,
//! input wait and askpass prompt reach its row. Every change reaches the session's subscribers as
//! the whole set, a command's output is kept only as its live tail, and each command's ending is
//! appended once, after its run if need be, on the binding of the run that started the command.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use serde_json::json;
use sidekicks_contracts::command::{
    AgentCommandEndedPayload, CommandEnding, CommandId, ExitCode, RunningCommand,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::elapsed::elapsed_ms_since;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::appender::SessionEventAppender;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::command::channel::PartyId;
use crate::command::channel::endpoint::CommandEndpoint;
use crate::command::channel::memory::ToolMemoryLimits;
use crate::command::channel::stop::StoppedCommandParties;
use crate::command::waiting_checks::WaitingState;
use crate::driver::contract::ProviderDriver;
use crate::port::inbound_dispatch::InboundDispatch;
use crate::port::running_command_publisher::{
    CommandStart, CommandStopCause, ProviderCommandEnd, ProviderCommandOutcome, ReseedScope,
    RunningCommandParams, RunningCommandPublisher, RunningCommandStart, StopCommandParams,
    WriteCommandInputParams, command_act_unsupported,
};
use crate::run::delivery::{InboundDelivery, LateAppendableRow};

use self::drawing::drawn_row;
use self::feed::OutputRing;
use self::refusals::not_in_foreground;

mod drawing;
mod feed;
mod refusals;
pub mod shell;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
mod wrappers;

pub(crate) use feed::RunningCommandFeed;
#[cfg(test)]
pub(crate) use feed::{next_sent_frame, next_sent_set_where};
pub use refusals::takes_no_input;
#[cfg(any(test, feature = "test-support"))]
pub use test_support::{
    TEST_COMMAND_BINDING, TestCommandStart, test_bound_running_command_sets,
    unbound_running_command_sets,
};

/// The binding a session runs on now, where it has one, which the person's acts on its commands go
/// to.
pub type SessionBindingLookup = Arc<dyn Fn(&SessionId) -> Option<RuntimeBindingId> + Send + Sync>;

/// Where a command's ending is appended: the session's event log, on the binding of the run that
/// started the command, after that run if need be.
pub trait CommandEndingAppender: Send + Sync {
    /// Appends `ending` on `binding_id`, `summary` as its body; a failure is logged, since the
    /// provider's stream cannot take it back.
    fn append(
        &self,
        binding_id: RuntimeBindingId,
        ending: AgentCommandEndedPayload,
        summary: Option<String>,
    ) -> BoxFuture<'_, ()>;
}

/// The wrapper a channel record comes from, and what it says of its command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WrapperCommand {
    /// A command whose shell line runs this text.
    Line(String),
    /// A command the provider's executor names by this process.
    Process(String),
}

/// What the person writes to a command: its text, and whether its input then ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandInput {
    /// The typed text.
    pub text: Option<String>,
    /// Whether the input ends after the text.
    pub is_end_of_input: bool,
}

/// Where an askpass prompt's answer goes, called once; one dropped unanswered, as a prompt closed
/// by its command's exit or never shown is, answers empty, so its git or ssh never waits on it.
pub(crate) struct PromptAnswer(Option<Box<dyn FnOnce(String) + Send>>);

/// The running commands of every session, and what their subscribers read.
pub struct RunningCommandSets {
    /// The service listening for a command to request its limit.
    pub(super) memory_cap: Option<ToolMemoryLimits>,
    sessions: Arc<Mutex<HashMap<SessionId, SessionCommands>>>,
    binding_of: SessionBindingLookup,
    endings: Arc<dyn CommandEndingAppender>,
}

struct SessionCommands {
    rows: Vec<CommandRow>,
    unpaired: Vec<UnpairedWrapper>,
    /// Counts each change to the set as drawn, so a feed sends the set once per change it saw.
    commands_version: u64,
    /// Raised on every change, the set's or a command's output, waking each feed.
    changed: watch::Sender<()>,
    /// The runs of the session's processes apart from its own, such as a staged review's, whose
    /// rows its own process's whole list and its end leave alone.
    apart_runs: HashSet<RunId>,
    /// The channel each of the session's processes is followed on, by the run it runs alone, `None`
    /// for the session's own, which a stop of a wrapper reaches it through.
    channels: HashMap<Option<RunId>, Weak<CommandEndpoint>>,
}

struct CommandRow {
    shell: Option<Arc<dyn shell::ShellCommandControl>>,
    start: CommandStart,
    started: Instant,
    state: RowState,
    wrapper: RowWrapper,
    facts: WrapperFacts,
    output: OutputRing,
    // The stop under way or answered, which a later stop answers as, the parties it reached kept.
    stop_answer: Option<watch::Receiver<Option<StopAnswer>>>,
}

/// How the provider answered a stop: done, with the parties it reached, or refused with its code
/// and words.
type StopAnswer = Result<StoppedCommandParties, (RefusalCode, String)>;

// The wrapper that runs a row's command: none yet, this one, or one that has ended, after which
// no other pairs with the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowWrapper {
    Waiting,
    Paired(PartyId),
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowState {
    Foreground,
    Background,
    // The person's stop was sent; the state it was sent from is kept for the row's drawing and for
    // a refused stop.
    Stopping { was_foreground: bool },
}

#[derive(Default)]
struct WrapperFacts {
    // Set once the wrapper reported its command exited.
    exit: Option<WrapperExit>,
    waiting: Option<WaitingState>,
    prompt: Option<OpenPrompt>,
    // Set once the person ended the command's input, after which its prompts answer empty at once.
    is_input_ended: bool,
}

// How the wrapper's command exited: its code, absent for a signal's end.
struct WrapperExit {
    code: Option<ExitCode>,
}

struct OpenPrompt {
    askpass: PartyId,
    text: NonEmptyText,
    is_masked: bool,
    answer: PromptAnswer,
}

struct UnpairedWrapper {
    party: PartyId,
    // When its start reached the set, the record that admitted it.
    admitted_at: Timestamp,
    // The run its channel's process runs alone; `None` for the session's own process's channel.
    apart_run: Option<RunId>,
    command: WrapperCommand,
    facts: WrapperFacts,
    // Raised once the wrapper pairs with its row.
    paired: watch::Sender<bool>,
}

// Why a row ends.
enum RowEnd {
    // The terminal reported the end of a shared shell command.
    Shell(Option<ExitCode>, String),
    // The provider's own end of it.
    Provider(ProviderCommandEnd),
    // The provider's list of its commands no longer names it.
    Unlisted,
    // The provider's process exited.
    ProviderExited,
}

impl RunningCommandSets {
    /// Running sets that append each ending through `endings` on the binding its command started
    /// on; `binding_of` answers the binding a session runs on now, which its commands' acts go to.
    pub fn new(binding_of: SessionBindingLookup, endings: Arc<dyn CommandEndingAppender>) -> Self {
        Self {
            memory_cap: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            binding_of,
            endings,
        }
    }

    /// Reads the configured memory cap at each command start and records system notices.
    #[must_use]
    pub fn with_memory_cap(
        mut self,
        appender: Arc<SessionEventAppender>,
        read: impl Fn() -> Option<SafeInt<1>> + Send + Sync + 'static,
    ) -> Self {
        self.memory_cap = Some(ToolMemoryLimits {
            appender,
            read: Box::new(read),
        });
        self
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, SessionCommands>> {
        lock(&self.sessions)
    }

    /// Follows `session_id`'s running commands: the feed sends the whole set at once, then after
    /// every change, and each command's output from the start of its live tail.
    pub fn subscribe(&self, session_id: SessionId) -> RunningCommandFeed {
        let changed = self
            .lock()
            .entry(session_id)
            .or_default()
            .changed
            .subscribe();
        RunningCommandFeed::new(Arc::clone(&self.sessions), session_id, changed)
    }

    /// Whether a command of `session_id` still runs: one the provider reported, or one whose
    /// wrapper started before the provider named it.
    pub fn has_running_commands(&self, session_id: SessionId) -> bool {
        self.lock()
            .get(&session_id)
            .is_some_and(|commands| !commands.rows.is_empty() || !commands.unpaired.is_empty())
    }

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
                    let was_foreground = row.state == RowState::Foreground;
                    let (answer, answered) = watch::channel(None);
                    row.state = RowState::Stopping { was_foreground };
                    row.stop_answer = Some(answered);
                    let shell = row.shell.clone();
                    commands.publish_commands();
                    Ok((answer, shell))
                }
            }
        };
        let (answer, shell) = match sent {
            Ok(sent) => sent,
            Err(answered) => return Self::answered_stop(answered, command_id).await,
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
                answer.send_replace(Some(Ok(parties.clone())));
                return Ok(parties);
            }
            Err(error) => error,
        };
        answer.send_replace(Some(Err(match &error {
            HandlerError::Refused(refusal) => (refusal.code, refusal.message.clone()),
            HandlerError::Internal(_) | HandlerError::Canceled => (
                RefusalCode::ProviderUnavailable,
                "The provider did not take the stop.".to_owned(),
            ),
        })));
        // Restored to where the row stands now, which a move while the stop was out may have
        // changed.
        self.update_row(session_id, command_id, |row| {
            if let RowState::Stopping { was_foreground } = row.state {
                row.state = if was_foreground {
                    RowState::Foreground
                } else {
                    RowState::Background
                };
                row.stop_answer = None;
            }
        });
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

    /// The person's move to the background, carried out by the session's `driver`, for a command
    /// the agent waits on. Refused with `agent.command.notInForeground` for any other, with
    /// `provider.capability.unsupported` where the provider cannot move it, and with the
    /// provider's refusal.
    pub async fn move_to_background(
        &self,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        command_id: &CommandId,
    ) -> Result<(), HandlerError> {
        let shell = {
            let sessions = self.lock();
            let row = sessions
                .get(&session_id)
                .and_then(|commands| commands.row(command_id))
                .filter(|row| row.state == RowState::Foreground)
                .ok_or_else(|| not_in_foreground(command_id))?;
            if !row.start.can_move_to_background {
                return Err(command_act_unsupported(command_id).into());
            }
            row.shell.clone()
        };
        if let Some(shell) = shell {
            shell.background();
        } else {
            let params = self.command_params(session_id, command_id)?;
            if !driver.move_command_to_background(params).await? {
                return Err(not_in_foreground(command_id).into());
            }
        }
        self.update_row(session_id, command_id, |row| {
            if row.state == RowState::Foreground {
                row.state = RowState::Background;
            }
        });
        Ok(())
    }

    /// The person's input: an open askpass prompt takes it as its answer, the end of input alone
    /// answering it empty and every later prompt of the command at once; otherwise the session's
    /// `driver` writes it to a command that takes input. Refused with `agent.command.takesNoInput`
    /// for any other command, and with the provider's refusal.
    pub async fn write(
        &self,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        command_id: &CommandId,
        input: CommandInput,
    ) -> Result<(), HandlerError> {
        let shell = {
            let mut sessions = self.lock();
            let Some(commands) = sessions.get_mut(&session_id) else {
                return Err(takes_no_input(command_id).into());
            };
            let Some(row) = commands.row_mut(command_id) else {
                return Err(takes_no_input(command_id).into());
            };
            if let Some(prompt) = row.facts.prompt.take() {
                row.facts.is_input_ended = input.is_end_of_input;
                prompt.answer.answer(input.text.unwrap_or_default());
                commands.publish_commands();
                return Ok(());
            }
            if !row.start.accepts_input {
                return Err(takes_no_input(command_id).into());
            }
            row.shell.clone()
        };
        if let Some(shell) = shell {
            return shell.write(input).await;
        }
        let command = self.command_params(session_id, command_id)?;
        driver
            .write_command_input(WriteCommandInputParams {
                command,
                text: input.text,
                is_end_of_input: input.is_end_of_input,
            })
            .await?;
        Ok(())
    }

    /// Every command of `session_id`'s set, one whose stop is under way included, in start order.
    pub fn running_starts(&self, session_id: SessionId) -> Vec<RunningCommandStart> {
        self.lock()
            .get(&session_id)
            .map_or_else(Vec::new, |commands| {
                commands
                    .rows
                    .iter()
                    .map(|row| RunningCommandStart {
                        command_id: row.start.command_id.clone(),
                        run_id: row.start.run_id,
                        tool_call_id: row.start.tool_call_id.clone(),
                        started_at: row.start.started_at.clone(),
                    })
                    .collect()
            })
    }

    /// The binding the session runs on now, which a stop of its commands goes to.
    pub fn binding_now(&self, session_id: &SessionId) -> Option<RuntimeBindingId> {
        (self.binding_of)(session_id)
    }

    // What an act on `command_id` hands the driver: the session's binding now. Refused
    // `provider.unavailable` for a session bound to no provider now.
    fn command_params(
        &self,
        session_id: SessionId,
        command_id: &CommandId,
    ) -> Result<RunningCommandParams, DomainError> {
        let binding_id = self.binding_now(&session_id).ok_or_else(|| {
            DomainError::new(
                "The session runs on no provider now.",
                RefusalCode::ProviderUnavailable,
            )
            .with_detail(json!({ "commandId": command_id }))
        })?;
        Ok(RunningCommandParams {
            session_id,
            binding_id,
            command_id: command_id.clone(),
        })
    }

    /// Marks `run_id` as a process of `session_id` apart from its own, whose rows the session's
    /// own whole list and process end leave alone until `apart_run_ended`.
    pub fn apart_run_started(&self, session_id: SessionId, run_id: RunId) {
        self.lock()
            .entry(session_id)
            .or_default()
            .apart_runs
            .insert(run_id);
    }

    /// Clears the mark `apart_run_started` set, once the apart process ended its rows.
    pub fn apart_run_ended(&self, session_id: SessionId, run_id: RunId) {
        if let Some(commands) = self.lock().get_mut(&session_id) {
            commands.apart_runs.remove(&run_id);
            commands.channels.remove(&Some(run_id));
        }
    }

    fn update_row(
        &self,
        session_id: SessionId,
        command_id: &CommandId,
        change: impl FnOnce(&mut CommandRow),
    ) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session_id)
            && let Some(row) = commands.row_mut(command_id)
        {
            change(row);
            commands.publish_commands();
        }
    }

    // Adds a row for `start` in `state`, paired with a wrapper already waiting for it, whose
    // output then starts.
    fn add_row(commands: &mut SessionCommands, start: CommandStart, state: RowState) {
        let mut row = CommandRow {
            shell: None,
            start,
            started: Instant::now(),
            state,
            wrapper: RowWrapper::Waiting,
            facts: WrapperFacts::default(),
            output: OutputRing::default(),
            stop_answer: None,
        };
        commands.pair_waiting_wrapper(&mut row);
        commands.rows.push(row);
        commands.publish_commands();
    }

    // Removes the row at `index` and appends its ending: the person's stop ends it by the person;
    // a row the provider stopped or no longer lists fails. Prefer the provider's exit code,
    // then the wrapper's, then the provider's status for commands with no exit code.
    fn end_row(&self, commands: &mut SessionCommands, index: usize, end: RowEnd) {
        let row = commands.rows.remove(index);
        let wrapper_code = row.facts.exit.and_then(|exit| exit.code);
        let (exit_code, outcome, duration, summary) = match end {
            RowEnd::Shell(code, output) => (code, None, None, Some(output)),
            RowEnd::Provider(end) => (
                end.exit_code.or(wrapper_code),
                end.outcome,
                end.duration_ms,
                end.summary,
            ),
            RowEnd::Unlisted => (None, None, None, None),
            RowEnd::ProviderExited => (wrapper_code, None, None, None),
        };
        let finished = outcome != Some(ProviderCommandOutcome::Stopped)
            && exit_code.map_or(outcome == Some(ProviderCommandOutcome::Finished), |code| {
                code.get() == 0
            });
        let ending = match row.state {
            RowState::Stopping { .. } => CommandEnding::EndedByPerson,
            RowState::Foreground | RowState::Background if finished => CommandEnding::Finished,
            RowState::Foreground | RowState::Background => CommandEnding::Failed,
        };
        let session_id = row.start.session_id;
        commands.publish_commands();
        let payload = AgentCommandEndedPayload {
            session_id,
            run_id: row.start.run_id,
            command_id: row.start.command_id,
            tool_call_id: row.start.tool_call_id,
            ending,
            exit_code,
            duration_ms: duration.unwrap_or_else(|| elapsed_ms_since(row.started)),
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        };
        let summary = summary.filter(|_| row.shell.is_some() || ending == CommandEnding::Failed);
        let binding_id = row.start.binding_id;
        let endings = Arc::clone(&self.endings);
        tokio::spawn(async move { endings.append(binding_id, payload, summary).await });
    }
}

impl CommandRow {
    // Moves the row to the background, a stop under way included so a refused stop leaves it
    // there; `false` when it already ran there.
    fn move_to_background(&mut self) -> bool {
        match self.state {
            RowState::Foreground => {
                self.state = RowState::Background;
                true
            }
            RowState::Stopping {
                was_foreground: true,
            } => {
                self.state = RowState::Stopping {
                    was_foreground: false,
                };
                true
            }
            RowState::Background
            | RowState::Stopping {
                was_foreground: false,
            } => false,
        }
    }
}

impl PromptAnswer {
    /// The answer that `answer` takes.
    pub(crate) fn new(answer: impl FnOnce(String) + Send + 'static) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn answer(mut self, text: String) {
        if let Some(answer) = self.0.take() {
            answer(text);
        }
    }

    // Drops the answer unsent, for a prompt whose askpass has ended.
    fn dismiss(mut self) {
        self.0.take();
    }
}

impl Drop for PromptAnswer {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(String::new());
        }
    }
}

impl<Dispatch: InboundDispatch + ?Sized> CommandEndingAppender for Dispatch {
    fn append(
        &self,
        binding_id: RuntimeBindingId,
        ending: AgentCommandEndedPayload,
        summary: Option<String>,
    ) -> BoxFuture<'_, ()> {
        let dispatched = self.dispatch(InboundDelivery::AfterRunRow {
            binding_id,
            row: LateAppendableRow::AgentCommandEnded(ending),
            content: summary,
        });
        async move {
            if let Err(error) = dispatched.await {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "a command's ending was not appended"
                );
            }
        }
        .boxed()
    }
}

impl RunningCommandPublisher for RunningCommandSets {
    fn publish_output(&self, session_id: SessionId, command_id: CommandId, data: String) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session_id)
            && let Some(index) = commands.index(&command_id)
        {
            commands.publish_output(index, &data);
        }
    }

    fn command_started(&self, start: CommandStart) {
        let mut sessions = self.lock();
        let commands = sessions.entry(start.session_id).or_default();
        if let Some(index) = commands.index(&start.command_id) {
            if commands.rows[index].shell.is_some() {
                return;
            }
            // A row the background list showed first takes what only the start names: its line
            // and process, so its wrapper can pair with it, and its call, which its ending names.
            // The set is sent again only when the row changed.
            let mut row = commands.rows.remove(index);
            let is_filled = (row.start.line.is_none() && start.line.is_some())
                || (row.start.process_id.is_none() && start.process_id.is_some())
                || (row.start.tool_call_id.is_none() && start.tool_call_id.is_some());
            row.start.line = row.start.line.take().or(start.line);
            row.start.process_id = row.start.process_id.take().or(start.process_id);
            row.start.tool_call_id = row.start.tool_call_id.take().or(start.tool_call_id);
            let was_waiting = row.wrapper == RowWrapper::Waiting;
            commands.pair_waiting_wrapper(&mut row);
            let is_paired = was_waiting && row.wrapper != RowWrapper::Waiting;
            commands.rows.insert(index, row);
            if is_filled || is_paired {
                commands.publish_commands();
            }
            return;
        }
        let state = if start.is_backgrounded {
            RowState::Background
        } else {
            RowState::Foreground
        };
        Self::add_row(commands, start, state);
    }

    fn command_moved_to_background(&self, start: CommandStart) {
        let mut sessions = self.lock();
        let commands = sessions.entry(start.session_id).or_default();
        match commands.row_mut(&start.command_id) {
            Some(row) if row.shell.is_some() => {}
            Some(row) => {
                if row.move_to_background() {
                    commands.publish_commands();
                }
            }
            None => Self::add_row(commands, start, RowState::Background),
        }
    }

    fn command_ended(&self, session_id: SessionId, command_id: CommandId, end: ProviderCommandEnd) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session_id) else {
            return;
        };
        if let Some(index) = commands.index(&command_id)
            && commands.rows[index].shell.is_none()
        {
            self.end_row(commands, index, RowEnd::Provider(end));
        }
    }

    fn commands_listed(
        &self,
        session_id: SessionId,
        scope: ReseedScope,
        listed: Vec<CommandStart>,
    ) {
        let mut sessions = self.lock();
        let commands = sessions.entry(session_id).or_default();
        let mut index = 0;
        while let Some(row) = commands.rows.get(index) {
            let is_covered = row.shell.is_none()
                && !commands.apart_runs.contains(&row.start.run_id)
                && match scope {
                    ReseedScope::EveryCommand => true,
                    ReseedScope::BackgroundCommands => matches!(
                        row.state,
                        RowState::Background
                            | RowState::Stopping {
                                was_foreground: false
                            }
                    ),
                };
            let is_listed = listed
                .iter()
                .any(|start| start.command_id == row.start.command_id);
            if is_covered && !is_listed {
                self.end_row(commands, index, RowEnd::Unlisted);
            } else {
                index += 1;
            }
        }
        for start in listed {
            match commands.row_mut(&start.command_id) {
                Some(row) if row.shell.is_some() => {}
                // A list of the background commands puts a listed one the agent waited on there.
                Some(row) => {
                    let is_linked =
                        row.start.tool_call_id.is_none() && start.tool_call_id.is_some();
                    if is_linked {
                        row.start.tool_call_id = start.tool_call_id;
                    }
                    let is_moved =
                        scope == ReseedScope::BackgroundCommands && row.move_to_background();
                    if is_moved || is_linked {
                        commands.publish_commands();
                    }
                }
                None => Self::add_row(commands, start, RowState::Background),
            }
        }
    }

    fn provider_exited(&self, session_id: SessionId) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session_id) else {
            return;
        };
        let mut index = 0;
        while let Some(row) = commands.rows.get(index) {
            if row.shell.is_some() || commands.apart_runs.contains(&row.start.run_id) {
                index += 1;
            } else {
                self.end_row(commands, index, RowEnd::ProviderExited);
            }
        }
    }
}

impl Default for SessionCommands {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            unpaired: Vec::new(),
            commands_version: 0,
            changed: watch::Sender::new(()),
            apart_runs: HashSet::new(),
            channels: HashMap::new(),
        }
    }
}

impl SessionCommands {
    fn index(&self, command_id: &CommandId) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| &row.start.command_id == command_id)
    }

    // The channel of the process that runs `run` apart from the session's own where one does,
    // else the session's own; `None` while that channel is not followed.
    fn run_channel(&self, run: Option<RunId>) -> Option<Arc<CommandEndpoint>> {
        let apart_run = run.filter(|run| self.apart_runs.contains(run));
        self.channels.get(&apart_run)?.upgrade()
    }

    fn row(&self, command_id: &CommandId) -> Option<&CommandRow> {
        self.index(command_id).map(|index| &self.rows[index])
    }

    fn row_mut(&mut self, command_id: &CommandId) -> Option<&mut CommandRow> {
        self.index(command_id).map(|index| &mut self.rows[index])
    }

    fn unpaired_mut(&mut self, party: PartyId) -> Option<&mut UnpairedWrapper> {
        self.unpaired
            .iter_mut()
            .find(|unpaired| unpaired.party == party)
    }

    // Pairs `row`, while it waits for its wrapper, with an unpaired wrapper of its channel that
    // runs it, taking the wrapper's facts so far.
    fn pair_waiting_wrapper(&mut self, row: &mut CommandRow) {
        if row.wrapper != RowWrapper::Waiting {
            return;
        }
        if let Some(index) = self.unpaired.iter().position(|unpaired| {
            is_channel_row(row, unpaired.apart_run, &self.apart_runs)
                && row_runs(row, &unpaired.command)
        }) {
            let unpaired = self.unpaired.remove(index);
            row.wrapper = RowWrapper::Paired(unpaired.party);
            row.facts = unpaired.facts;
            unpaired.paired.send_replace(true);
        }
    }

    // Marks the set changed, so every feed sends it.
    fn publish_commands(&mut self) {
        self.commands_version += 1;
        self.changed.send_replace(());
    }

    // Keeps `data` in the live tail of the row at `index` and wakes every feed.
    fn publish_output(&mut self, index: usize, data: &str) {
        self.rows[index].output.push(data);
        self.changed.send_replace(());
    }

    fn running_commands(&self) -> Vec<RunningCommand> {
        self.rows.iter().map(drawn_row).collect()
    }
}

// Whether `row` is the command a wrapper reports running.
fn row_runs(row: &CommandRow, command: &WrapperCommand) -> bool {
    match command {
        WrapperCommand::Line(line) => row.start.line.as_deref() == Some(line),
        WrapperCommand::Process(process) => row.start.process_id.as_deref() == Some(process),
    }
}

// Whether `row` is a command of the process whose channel serves `apart_run` alone, or for `None`
// of the session's own process, which runs every run not apart from it.
fn is_channel_row(row: &CommandRow, apart_run: Option<RunId>, apart_runs: &HashSet<RunId>) -> bool {
    match apart_run {
        Some(run_id) => row.start.run_id == run_id,
        None => !apart_runs.contains(&row.start.run_id),
    }
}
#[cfg(test)]
mod tests;
