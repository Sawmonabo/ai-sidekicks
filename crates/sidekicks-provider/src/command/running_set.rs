//! The commands each session's agents run, provider-neutral: one row per command the provider
//! reports, in start order, paired with the wrapper that runs it where one does, so its output,
//! input wait and askpass prompt reach its row. Every change reaches the session's subscribers as
//! the whole set. Live output stays within a session budget. Each command's ending is appended
//! once, after its run if need be, on the binding of the run that started the command.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::command::{
    AgentCommandEndedPayload, CommandEnding, CommandId, CommandOutputId, ExitCode, RunningCommand,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::TransportId;
use sidekicks_std::elapsed::elapsed_ms_since;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::appender::SessionEventAppender;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::command::channel::PartyId;
use crate::command::channel::endpoint::CommandEndpoint;
use crate::command::channel::memory::ToolMemoryLimits;
use crate::command::channel::records::NotedWrapperCall;
use crate::command::channel::stop::StoppedCommandParties;
use crate::command::waiting_checks::WaitingState;
use crate::port::inbound_dispatch::InboundDispatch;
use crate::port::running_command_publisher::{
    CommandStart, ProviderCommandEnd, ProviderCommandOutcome, ReseedScope, RunningCommandPublisher,
    RunningCommandStart,
};
use crate::run::delivery::{InboundDelivery, LateAppendableRow};

use self::drawing::drawn_row;
use self::feed::OutputRing;

mod actions;
mod drawing;
mod feed;
mod openings;
mod refusals;
pub mod shell;
mod stop;
#[cfg(any(test, feature = "test-support"))]
mod test_support;
mod waits;
mod wrappers;

pub(crate) use feed::RunningCommandFeed;
#[cfg(test)]
pub(crate) use feed::{next_sent_frame, next_sent_set_where};
pub use openings::COMMAND_CALLS_KEPT;
pub use refusals::{not_stopped, takes_no_input};
#[cfg(any(test, feature = "test-support"))]
pub use test_support::{
    TEST_COMMAND_BINDING, TestCommandStart, test_bound_running_command_sets,
    unbound_running_command_sets,
};
pub use waits::{BridgeWaitRegistration, should_wait_for_child};

/// A session's current binding for usage readings without a known run.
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
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WrapperCommand {
    /// A command on a channel with pre-tool notes. Without a unique caller it stays unpaired.
    ToolCall(Option<NotedWrapperCall>),
    /// A command whose shell line runs this text.
    Line(String),
    /// A command the provider's executor names by this process.
    Process(String),
}

/// What the person writes to a command: its text, and whether its input then ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandInput {
    /// The calling device, stamped by the gateway.
    pub device_id: DeviceId,
    /// The authenticated connection the person wrote through, for a shared shell's lease.
    pub transport_id: TransportId,
    /// The exact askpass instance to answer, absent for terminal input.
    pub prompt_id: Option<PartyId>,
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
    // A transfer needs the ending in the transcript even after the live row goes.
    pending_endings: usize,
    drained: Option<watch::Sender<()>>,
    waits: waits::BridgeWaits,
    openings: openings::Openings,
    unpaired: Vec<UnpairedWrapper>,
    /// Counts each change to the set as drawn, so a feed sends the set once per change it saw.
    commands_version: u64,
    /// Raised on every change, the set's or a command's output, waking each feed.
    changed: watch::Sender<()>,
    /// The runs of the session's processes apart from its own, such as a staged review's, whose
    /// rows its own process's whole list and its end leave alone.
    apart_runs: HashSet<RunId>,
}

struct CommandRow {
    // A provider can reuse a command id while a request for the old row is in flight.
    identity: CommandOutputId,
    opening_sequence: Option<SafeInt<0>>,
    shell: Option<shell::ShellJob>,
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
    // A session can follow several providers and relay executors at once.
    channel: Weak<CommandEndpoint>,
    // Set once the wrapper reported its command exited.
    exit: Option<WrapperExit>,
    waiting: Option<WaitingState>,
    // Where a confirmed, unmasked terminal wait began, consumed by one write.
    echo_start: Option<u64>,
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

/// A wrapper seen before its command was named, through the channel that admitted it.
pub struct WrapperAdmission {
    party: PartyId,
    /// When the wrapper's start reached the set.
    pub admitted_at: Timestamp,
    // Keep the original endpoint through the stop even if its record follower leaves.
    channel: Option<Arc<CommandEndpoint>>,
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
    /// on. `binding_of` supplies the current binding for unattributed usage.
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

    /// Whether a command still owns the session, from an unnamed wrapper or a provider
    /// report through appending the command's ending.
    pub fn has_running_commands(&self, session_id: SessionId) -> bool {
        self.lock()
            .get(&session_id)
            .is_some_and(SessionCommands::is_busy)
    }

    /// Watch through the last command, unnamed wrapper and ending. The channel closes
    /// when they drain. Check again before releasing the process.
    pub fn command_hold(&self, session_id: SessionId) -> Option<watch::Receiver<()>> {
        let mut sessions = self.lock();
        let commands = sessions.get_mut(&session_id)?;
        commands.is_busy().then(|| {
            commands
                .drained
                .get_or_insert_with(|| watch::Sender::new(()))
                .subscribe()
        })
    }

    /// Whether the original command is still held, including while an approval
    /// supplies its executor or a sandbox retry replaces it.
    pub fn has_running_command(&self, start: &RunningCommandStart) -> bool {
        self.lock()
            .get(&start.session_id)
            .is_some_and(|commands| commands.rows.iter().any(|row| row.owns(start)))
    }

    /// Pin the unique command that matches the executor. The predicate runs under the set lock.
    pub fn command_start(
        &self,
        session_id: SessionId,
        command_id: &CommandId,
        owner: impl Fn(&RunningCommandStart) -> bool,
    ) -> Option<RunningCommandStart> {
        self.lock()
            .get(&session_id)?
            .row(command_id, |row| owner(&row.capture()))
            .map(CommandRow::capture)
    }

    /// Every command of `session_id`'s set, one whose stop is under way included, in start order.
    pub fn running_starts(&self, session_id: SessionId) -> Vec<RunningCommandStart> {
        self.lock()
            .get(&session_id)
            .map_or_else(Vec::new, SessionCommands::running_starts)
    }

    /// Reads starts and unnamed wrappers together so that a wrapper pairing with a new row
    /// between the read and a stop cannot disappear from both lists.
    pub fn commands_and_wrappers(
        &self,
        session_id: SessionId,
    ) -> (Vec<RunningCommandStart>, Vec<WrapperAdmission>) {
        let sessions = self.lock();
        let Some(commands) = sessions.get(&session_id) else {
            return Default::default();
        };
        let wrappers = commands
            .unpaired
            .iter()
            .map(|wrapper| WrapperAdmission {
                party: wrapper.party,
                admitted_at: wrapper.admitted_at,
                channel: wrapper.facts.channel.upgrade(),
            })
            .collect();
        (commands.running_starts(), wrappers)
    }

    /// The session's current binding for an otherwise unattributed usage reading.
    pub fn binding_now(&self, session_id: &SessionId) -> Option<RuntimeBindingId> {
        (self.binding_of)(session_id)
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
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&session_id) {
            commands.apart_runs.remove(&run_id);
            SessionCommands::prune(&mut sessions, session_id);
        }
    }

    // Adds a row for `start` in `state`, paired with a wrapper already waiting for it, whose
    // output then starts.
    fn add_row(commands: &mut SessionCommands, start: CommandStart, state: RowState) {
        let mut row = CommandRow::new(start, state, mint_output_id());
        row.opening_sequence = commands.openings.take(&row.start);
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
            output_id: row.identity,
            opening_sequence: row.opening_sequence,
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
        let sessions = Arc::clone(&self.sessions);
        commands.pending_endings += 1;
        tokio::spawn(async move {
            endings.append(binding_id, payload, summary).await;
            let mut sessions = lock(&sessions);
            if let Some(commands) = sessions.get_mut(&session_id) {
                commands.pending_endings -= 1;
                SessionCommands::prune(&mut sessions, session_id);
            }
        });
    }
}

/// Mint one opaque identity per admission, including a pending terminal lease.
pub fn mint_output_id() -> CommandOutputId {
    CommandOutputId::try_from(mint_uuid_v7()).expect("a minted UUID is a command output id")
}

impl CommandRow {
    fn new(start: CommandStart, state: RowState, identity: CommandOutputId) -> Self {
        Self {
            identity,
            opening_sequence: None,
            shell: None,
            start,
            started: Instant::now(),
            state,
            wrapper: RowWrapper::Waiting,
            facts: WrapperFacts::default(),
            output: OutputRing::default(),
            stop_answer: None,
        }
    }

    fn capture(&self) -> RunningCommandStart {
        RunningCommandStart {
            output_id: Some(self.identity),
            opening_sequence: self.opening_sequence,
            ..RunningCommandStart::from(&self.start)
        }
    }

    fn owns(&self, target: &RunningCommandStart) -> bool {
        // A shell reservation keeps its identity when its start mark sets the clock.
        if self.shell.is_some() {
            return target.output_id == Some(self.identity);
        }
        target.output_id.is_none_or(|id| self.identity == id) && target.same_command(&self.start)
    }

    fn matches_start(&self, target: &RunningCommandStart) -> bool {
        target.output_id.is_none_or(|id| self.identity == id)
            && self.start.process_id == target.process_id
            && self.start.tool_call_id == target.tool_call_id
            && target.identifies(&self.start)
    }

    fn is_started(&self) -> bool {
        self.shell.as_ref().is_none_or(shell::ShellJob::is_started)
    }

    // A listing may lack the call id that a later start supplies. Two known, different calls
    // cannot update one another even if the provider reused a command id.
    fn accepts_update(&self, start: &CommandStart) -> bool {
        self.shell.is_none()
            && self.start.provider == start.provider
            && self.start.session_id == start.session_id
            && self.start.run_id == start.run_id
            && self.start.binding_id == start.binding_id
            && self
                .start
                .process_id
                .as_ref()
                .zip(start.process_id.as_ref())
                .is_none_or(|(held, supplied)| held == supplied)
            && self
                .start
                .tool_call_id
                .as_ref()
                .zip(start.tool_call_id.as_ref())
                .is_none_or(|(held, supplied)| held == supplied)
    }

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
    fn publish_output(&self, start: &RunningCommandStart, data: String) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&start.session_id)
            && let Some(index) = commands.matching(start)
        {
            commands.publish_output(index, &data);
        }
    }

    fn observe_agent_input(&self, start: &RunningCommandStart, input: &str) {
        let mut sessions = self.lock();
        if let Some(commands) = sessions.get_mut(&start.session_id)
            && let Some(index) = commands.matching(start)
            && commands.rows[index].mark_input_echo(input)
        {
            commands.publish_commands();
        }
    }

    fn command_started(&self, start: CommandStart) {
        let mut sessions = self.lock();
        let commands = sessions.entry(start.session_id).or_default();
        if let Some(index) = commands.provider_index(&start) {
            if !commands.rows[index].accepts_update(&start) {
                return;
            }
            // A row the background list showed first takes what only the start names: its line
            // and process, so its wrapper can pair with it, and its call, which its ending names.
            // The set is sent again only when the row changed.
            let mut row = commands.rows.remove(index);
            let is_linked = row.start.tool_call_id.is_none() && start.tool_call_id.is_some();
            let is_filled = (row.start.line.is_none() && start.line.is_some())
                || (row.start.process_id.is_none() && start.process_id.is_some())
                || is_linked;
            row.start.line = row.start.line.take().or(start.line);
            row.start.process_id = row.start.process_id.take().or(start.process_id);
            if is_linked {
                row.start.tool_call_id = start.tool_call_id;
                row.opening_sequence = commands.openings.take(&row.start);
                row.start.can_move_to_background = start.can_move_to_background;
            }
            let is_moved = start.is_backgrounded && row.move_to_background();
            let was_waiting = row.wrapper == RowWrapper::Waiting;
            commands.pair_waiting_wrapper(&mut row);
            let is_paired = was_waiting && row.wrapper != RowWrapper::Waiting;
            commands.rows.insert(index, row);
            if is_filled || is_paired || is_moved {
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
        match commands
            .provider_index(&start)
            .map(|index| &mut commands.rows[index])
        {
            Some(row) if !row.accepts_update(&start) => {}
            Some(row) => {
                if row.move_to_background() {
                    commands.publish_commands();
                }
            }
            None => Self::add_row(commands, start, RowState::Background),
        }
    }

    fn command_ended(&self, start: &RunningCommandStart, end: ProviderCommandEnd) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&start.session_id) else {
            return;
        };
        if let Some(index) = commands.matching(start) {
            self.end_row(commands, index, RowEnd::Provider(end));
            SessionCommands::prune(&mut sessions, start.session_id);
        }
    }

    fn commands_listed(
        &self,
        session_id: SessionId,
        previous: &[RunningCommandStart],
        scope: ReseedScope,
        listed: Vec<CommandStart>,
    ) {
        let mut sessions = self.lock();
        let commands = sessions.entry(session_id).or_default();
        let mut index = 0;
        while let Some(row) = commands.rows.get(index) {
            let is_covered = row.shell.is_none()
                && previous.iter().any(|start| row.matches_start(start))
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
                .any(|start| start.command_id == row.start.command_id && row.accepts_update(start));
            if is_covered && !is_listed {
                self.end_row(commands, index, RowEnd::Unlisted);
            } else {
                index += 1;
            }
        }
        for start in listed {
            match commands
                .provider_index(&start)
                .map(|index| &mut commands.rows[index])
            {
                Some(row) if !row.accepts_update(&start) => {}
                // A list of the background commands puts a listed one the agent waited on there.
                Some(row) => {
                    let is_linked =
                        row.start.tool_call_id.is_none() && start.tool_call_id.is_some();
                    if is_linked {
                        row.start.tool_call_id = start.tool_call_id;
                        row.opening_sequence = commands.openings.take(&row.start);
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
        SessionCommands::prune(&mut sessions, session_id);
    }

    fn provider_exited(&self, session_id: SessionId, previous: &[RunningCommandStart]) {
        let mut sessions = self.lock();
        let Some(commands) = sessions.get_mut(&session_id) else {
            return;
        };
        let mut index = 0;
        while let Some(row) = commands.rows.get(index) {
            if row.shell.is_some()
                || commands.apart_runs.contains(&row.start.run_id)
                || !previous.iter().any(|start| row.matches_start(start))
            {
                index += 1;
            } else {
                self.end_row(commands, index, RowEnd::ProviderExited);
            }
        }
        SessionCommands::prune(&mut sessions, session_id);
    }
}

impl Default for SessionCommands {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            pending_endings: 0,
            drained: None,
            waits: waits::BridgeWaits::default(),
            openings: openings::Openings::default(),
            unpaired: Vec::new(),
            commands_version: 0,
            changed: watch::Sender::new(()),
            apart_runs: HashSet::new(),
        }
    }
}

impl SessionCommands {
    fn is_busy(&self) -> bool {
        !self.rows.is_empty() || !self.unpaired.is_empty() || self.pending_endings != 0
    }

    // Remove the watch only after every owner has released the same session.
    fn prune(sessions: &mut HashMap<SessionId, Self>, session: SessionId) {
        if sessions.get_mut(&session).is_some_and(|commands| {
            if commands.is_busy() {
                return false;
            }
            commands.drained = None;
            commands.waits.is_empty()
                && commands.apart_runs.is_empty()
                && commands.openings.is_empty()
                && commands.changed.receiver_count() == 0
        }) {
            sessions.remove(&session);
        }
    }

    fn running_starts(&self) -> Vec<RunningCommandStart> {
        self.rows.iter().map(CommandRow::capture).collect()
    }

    fn output_index(&self, output_id: CommandOutputId) -> Option<usize> {
        self.rows.iter().position(|row| row.identity == output_id)
    }

    fn provider_index(&self, start: &CommandStart) -> Option<usize> {
        self.rows.iter().position(|row| {
            row.shell.is_none()
                && row.start.command_id == start.command_id
                && row.start.run_id == start.run_id
                && row.start.provider == start.provider
                && row.start.binding_id == start.binding_id
        })
    }

    fn matching(&self, start: &RunningCommandStart) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.shell.is_none() && row.matches_start(start))
    }

    fn row(
        &self,
        command_id: &CommandId,
        owner: impl Fn(&CommandRow) -> bool,
    ) -> Option<&CommandRow> {
        let mut rows = self
            .rows
            .iter()
            .filter(|row| &row.start.command_id == command_id && owner(row));
        let row = rows.next()?;
        rows.next().is_none().then_some(row)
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

    fn running_commands(&self) -> Vec<RunningCommand> {
        self.rows
            .iter()
            .filter(|row| row.is_started())
            .map(drawn_row)
            .collect()
    }
}

// Whether `row` is the command a wrapper reports running.
fn row_runs(row: &CommandRow, command: &WrapperCommand) -> bool {
    match command {
        WrapperCommand::ToolCall(call) => call.as_ref().is_some_and(|call| {
            row.start.tool_call_id.as_ref() == Some(&call.tool_call_id)
                && call
                    .executing_run_id
                    .is_none_or(|run| run == row.start.run_id)
        }),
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
