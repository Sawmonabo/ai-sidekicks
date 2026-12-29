//! The shell and Monitor tasks Claude Code reports, as rows of the session's running commands: a
//! task's start, its move to the background, its end and the whole set of background tasks it
//! re-sends. A helper's, a workflow's and a tool server's task are no command. Each command's
//! line is read off the Bash or Monitor call that started it. The command's wrapper pairs with
//! its row by the call id. The channel opens before each process starts so the wrapper reaches
//! the daemon. A process apart from the session's own, such as a staged review's, has a channel of
//! its own whose commands are rows under that process's one run.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock, Weak};

use lru::LruCache;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::command::running_set::COMMAND_CALLS_KEPT;
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::running_command_publisher::{
    CommandStart, ProviderCommandEnd, ProviderCommandOutcome, ReseedScope, RunningCommandPublisher,
    RunningCommandStart,
};
use sidekicks_provider::record_readers::filter_non_empty;

use crate::command_shape::bash_line_text;
use crate::delivery::mcp_tasks::{CLAUDE_SETTLED_CALLS_MAX, ClaudeCallEvidence, ClaudeTaskRun};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::hooks::command_capture::CLAUDE_BASH_TOOLS;
use crate::run::routes::ClaudeBoundRun;

mod apart_run;
mod channel;
mod wakes;
pub(crate) use channel::{
    ClaudeCommandChannel, ClaudeCommandChannels, ClaudeCommandPrograms, ClaudeSessionChannel,
};

pub(crate) use self::apart_run::ClaudeApartCommand;

/// The `task_type` of a helper's task.
pub(crate) const CLAUDE_HELPER_TASK_TYPE: &str = "local_agent";

/// The `task_type` of a tool server's call Claude Code runs in the background.
pub(crate) const CLAUDE_TOOL_SERVER_TASK_TYPE: &str = "mcp_task";

// Bash commands and Monitor watches both use this native task type.
const COMMAND_TASK: &str = "local_bash";

/// The members of a `task_*` or `background_tasks_changed` frame the rows read.
#[derive(Deserialize)]
pub(crate) struct ClaudeTaskFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    task_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    parent_task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    owned_by_subagent: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    run_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    is_backgrounded: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    patch: Option<ClaudeTaskPatch>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    duration_ms: Option<u64>,
    #[serde(default, deserialize_with = "read_lenient")]
    summary: Option<String>,
    /// The files a tool server's finished task returned by reference, relayed unread.
    #[serde(default)]
    resource_links: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    tasks: Option<LenientList<ClaudeListedTask>>,
    #[serde(default, deserialize_with = "read_lenient")]
    ambient: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    skip_transcript: Option<bool>,
}

#[derive(Deserialize)]
struct ClaudeTaskPatch {
    #[serde(default, deserialize_with = "read_lenient")]
    is_backgrounded: Option<bool>,
}

/// One entry of the native background task list, shared with helper routing.
#[derive(Deserialize)]
pub(crate) struct ClaudeListedTask {
    #[serde(default, deserialize_with = "read_lenient")]
    parent_task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    task_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default)]
    run_id: Option<LenientElement<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    ambient: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    skip_transcript: Option<bool>,
}

impl ClaudeListedTask {
    /// Lists normally omit the call id. Respect it if the provider supplies one.
    pub(crate) fn matches_mcp_call(&self, saved: &str) -> bool {
        self.task_type.as_deref() == Some(CLAUDE_TOOL_SERVER_TASK_TYPE)
            && self.tool_use_id.as_deref().is_none_or(|id| id == saved)
    }

    /// Whether the entry supplies a specific tool call.
    pub(crate) fn names_call(&self) -> bool {
        self.tool_use_id.is_some()
    }

    /// The parent task, when the list identifies one.
    pub(super) fn parent_task_id(&self) -> Option<&str> {
        filter_non_empty(self.parent_task_id.as_deref())
    }

    /// The numbered run, when the list identifies one.
    pub(crate) fn run_id(&self) -> Option<&str> {
        filter_non_empty(self.run_id.as_ref()?.0.as_deref())
    }

    /// Only a complete, unambiguous membership list can establish that a helper left.
    pub(crate) fn helper_runs(
        tasks: &[LenientElement<Self>],
    ) -> Option<HashMap<String, Option<String>>> {
        let mut seen = HashSet::new();
        let mut runs = HashMap::new();
        for task in tasks {
            let task = task.0.as_ref()?;
            let id = filter_non_empty(task.task_id.as_deref())?;
            let kind = filter_non_empty(task.task_type.as_deref())?;
            if id.trim().is_empty()
                || kind.trim().is_empty()
                || !seen.insert(id)
                || (task.run_id.is_some() && task.run_id().is_none_or(|run| run.trim().is_empty()))
            {
                return None;
            }
            if kind == CLAUDE_HELPER_TASK_TYPE {
                runs.insert(id.to_owned(), task.run_id().map(str::to_owned));
            }
        }
        Some(runs)
    }

    fn is_ambient(&self) -> bool {
        self.ambient == Some(true) || self.skip_transcript == Some(true)
    }
}

// The `command` of a Bash or Monitor call's input.
#[derive(Deserialize)]
struct ClaudeCommandCallInput {
    #[serde(default, deserialize_with = "read_lenient")]
    command: Option<String>,
}

lenient_object!(
    ClaudeTaskFrame,
    ClaudeTaskPatch,
    ClaudeListedTask,
    ClaudeCommandCallInput
);

impl ClaudeTaskFrame {
    /// Reads one frame's text; `None` when it is no JSON object.
    pub(crate) fn read(text: &str) -> Option<Self> {
        <Self as Lenient>::read(&mut serde_json::Deserializer::from_str(text))
            .ok()
            .flatten()
    }

    fn is_ambient(&self) -> bool {
        self.ambient == Some(true) || self.skip_transcript == Some(true)
    }

    /// The task, where the frame names one.
    pub(crate) fn task_id(&self) -> Option<&str> {
        filter_non_empty(self.task_id.as_deref())
    }

    /// The task's kind as Claude Code names it, where the frame names one.
    pub(crate) fn task_type(&self) -> Option<&str> {
        filter_non_empty(self.task_type.as_deref())
    }

    /// The tool call that started the task, where the frame names it.
    pub(crate) fn tool_use_id(&self) -> Option<&str> {
        filter_non_empty(self.tool_use_id.as_deref())
    }

    /// The helper's task that started this one, where a helper did.
    pub(crate) fn parent_task_id(&self) -> Option<&str> {
        filter_non_empty(self.parent_task_id.as_deref())
    }

    /// The run of the task the frame reports, where it names one; a task's runs sort, in plain
    /// string order, in the order they opened.
    pub(crate) fn run_id(&self) -> Option<&str> {
        filter_non_empty(self.run_id.as_deref())
    }

    /// The tasks a background list names, by id; `None` for a frame that carries no list.
    pub(crate) fn listed_task_ids(&self) -> Option<impl Iterator<Item = &str>> {
        self.tasks
            .is_some()
            .then(|| self.listed_entries().map(|(task_id, _)| task_id))
    }

    /// An omitted tool id leaves the task's saved opening in force.
    pub(crate) fn matches_mcp_call(&self, saved: &str) -> bool {
        self.task_type
            .as_deref()
            .is_none_or(|kind| kind == CLAUDE_TOOL_SERVER_TASK_TYPE)
            && self.tool_use_id.as_deref().is_none_or(|id| id == saved)
    }

    /// Each task a background list names by a non-empty id, with its entry.
    pub(crate) fn listed_entries(&self) -> impl Iterator<Item = (&str, &ClaudeListedTask)> {
        self.tasks
            .iter()
            .flat_map(|tasks| &tasks.0)
            .filter_map(|entry| Some((filter_non_empty(entry.task_id.as_deref())?, entry)))
    }

    /// How a finished task ended: `completed`, `failed` or `stopped`.
    pub(crate) fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// Claude Code's summary of a task: a finished one's, or a running one's progress.
    pub(crate) fn summary(&self) -> Option<&str> {
        filter_non_empty(self.summary.as_deref())
    }

    /// The files a tool server's finished task returned by reference, as sent.
    pub(crate) fn resource_links(&self) -> Option<&RawValue> {
        self.resource_links.as_deref()
    }
}

/// What one task frame changes in the session's running commands.
pub(crate) enum ClaudeCommandFact {
    /// A command started.
    Started(CommandStart),
    /// A command moved to the background.
    MovedToBackground(CommandStart),
    /// A command ended.
    Ended {
        /// The original command.
        command: ClaudeHeldCommand,
        /// A listing may first identify its tool at the terminal notification.
        closing_call: Option<ToolCallId>,
        /// How Claude Code reported it ended.
        end: ProviderCommandEnd,
    },
    /// Every command running in the background now.
    Listed {
        /// The session.
        session_id: SessionId,
        /// The tasks this process held before receiving the list.
        previous: Vec<RunningCommandStart>,
        /// The commands.
        listed: Vec<CommandStart>,
        /// The background commands whose absence closed their windows.
        removed: Vec<ClaudeHeldCommand>,
    },
}

impl ClaudeCommandFact {
    /// Only validated native endings and omissions can close a command's capture.
    pub(crate) fn close_windows(
        &self,
        windows: &crate::hooks::command_capture::ClaudeCommandWindows,
        process: Option<sidekicks_provider::process_identity::ProviderProcessIdentity>,
    ) {
        let (closed, closing_call) = match self {
            Self::Ended {
                command,
                closing_call,
                ..
            } => (std::slice::from_ref(command), closing_call.as_ref()),
            Self::Listed { removed, .. } => (removed.as_slice(), None),
            Self::Started(_) | Self::MovedToBackground(_) => return,
        };
        for task in closed {
            if task.evidence.matches()
                && let Some(call) = task.start.tool_call_id.as_ref().or(closing_call)
                && let Some(closing) = windows.take_task_end(
                    task.start.session_id,
                    call.as_str(),
                    process,
                    task.start.run_id,
                    task.parent.as_deref(),
                )
            {
                windows.close(closing);
            }
        }
    }

    /// An active shell's notification can wake the original independent run.
    pub(crate) fn waking_run(&self) -> Option<RunId> {
        let Self::Ended { command, .. } = self else {
            return None;
        };
        (command.start.is_backgrounded && !command.ambient).then_some(command.start.run_id)
    }

    /// Hands the fact to the session's running commands.
    pub(crate) fn publish(self, publisher: &dyn RunningCommandPublisher) {
        match self {
            Self::Started(start) => publisher.command_started(start),
            Self::MovedToBackground(start) => publisher.command_moved_to_background(start),
            Self::Ended { command, end, .. } => {
                publisher.command_ended(&RunningCommandStart::from(&command.start), end);
            }
            Self::Listed {
                session_id,
                previous,
                listed,
                ..
            } => {
                publisher.commands_listed(
                    session_id,
                    &previous,
                    ReseedScope::BackgroundCommands,
                    listed,
                );
            }
        }
    }
}

/// The initiating process or helper invocation. A payer change invalidates
/// the account even if the same process later moves back.
#[derive(Clone)]
pub(crate) enum ClaudeTaskOwner {
    /// A session's lead process.
    Lead(Weak<()>),
    /// The original account and the helper's invocation.
    Helper(Weak<()>, Weak<OnceLock<()>>),
    /// A dedicated process, including a staged review.
    Apart,
    /// The review's own process runs this task, but only its helper may hear about it.
    ApartHelper,
}

/// A running command a process's tasks hold: its row's start, and the tool call that started it
/// where Claude Code named it.
#[derive(Clone)]
pub(crate) struct ClaudeHeldCommand {
    /// Its row's start.
    pub(crate) start: CommandStart,
    /// The original recipient of a person's Stop notice.
    pub(crate) owner: ClaudeTaskOwner,
    // A later task with a reused provider id is a different command.
    identity: Arc<()>,
    parent: Option<String>,
    evidence: ClaudeCallEvidence,
    ambient: bool,
}

impl ClaudeHeldCommand {
    fn observe(&mut self, report: &CommandReport<'_>) -> bool {
        let agrees = report.command
            && report
                .parent
                .is_none_or(|id| self.parent.as_deref() == Some(id))
            && report.tool.is_none_or(|id| {
                self.start
                    .tool_call_id
                    .as_ref()
                    .is_none_or(|call| id == call.as_str())
            });
        if !self
            .evidence
            .observe(report.run, agrees, report.tool.is_some())
        {
            return false;
        }
        self.ambient |= report.ambient;
        true
    }

    /// A reused native task id can refer to a different command, even in the same run.
    pub(crate) fn same_task(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &current.identity)
    }

    /// Whether the provider has now reported this same task running in the background.
    pub(crate) fn moved(&self, current: &Self) -> bool {
        self.same_task(current) && current.start.is_backgrounded
    }
}

// A single task's evidence from an event or one complete list.
struct CommandReport<'a> {
    task: &'a str,
    command: bool,
    parent: Option<&'a str>,
    run: Option<&'a str>,
    tool: Option<&'a str>,
    description: Option<&'a str>,
    ambient: bool,
    background: bool,
}

impl<'a> CommandReport<'a> {
    fn listed(task: &'a str, entry: &'a ClaudeListedTask) -> Self {
        Self {
            task,
            command: entry.task_type.as_deref() == Some(COMMAND_TASK),
            parent: entry.parent_task_id(),
            run: entry.run_id(),
            tool: filter_non_empty(entry.tool_use_id.as_deref()),
            description: entry.description.as_deref(),
            ambient: entry.is_ambient(),
            background: true,
        }
    }

    // Compare only runs of this same task in the process's single list.
    fn merge(&mut self, other: Self) {
        if let (Some(current), Some(next)) = (self.run, other.run)
            && current != next
        {
            if next > current {
                *self = other;
            }
            return;
        }
        self.command &= other.command
            && self.parent.zip(other.parent).is_none_or(|(a, b)| a == b)
            && self.tool.zip(other.tool).is_none_or(|(a, b)| a == b);
        self.run = self.run.or(other.run);
        self.parent = self.parent.or(other.parent);
        self.tool = self.tool.or(other.tool);
        self.ambient |= other.ambient;
    }
}

/// One session's command tasks: the lines of the Bash and Monitor calls its agents started, each
/// command task by its id while it runs, and the ids of the tasks running no command the latest
/// background set listed.
pub(crate) struct ClaudeCommandTasks {
    calls: VecDeque<(RunId, String, String)>,
    tasks: HashMap<String, ClaudeHeldCommand>,
    settled: LruCache<String, ClaudeTaskRun>,
    wakes: LruCache<CommandId, wakes::WakeTarget>,
    listed_other_task_ids: Vec<(String, bool)>,
}

impl Default for ClaudeCommandTasks {
    fn default() -> Self {
        Self {
            calls: VecDeque::new(),
            tasks: HashMap::new(),
            settled: LruCache::new(CLAUDE_SETTLED_CALLS_MAX),
            wakes: LruCache::new(CLAUDE_SETTLED_CALLS_MAX),
            listed_other_task_ids: Vec::new(),
        }
    }
}

impl ClaudeCommandTasks {
    // A late start or list cannot reopen a finished command under a later lead.
    // Unnumbered reports still use the live task and its original call evidence.
    fn already_ended(&self, report: &CommandReport<'_>) -> bool {
        report.run.is_some_and(|run| {
            self.settled
                .peek(report.task)
                .is_some_and(|last| !last.compare_report(run).is_gt())
        })
    }

    fn remember_end(&mut self, task: &ClaudeHeldCommand) {
        if let Some(run) = task.evidence.numbered_run() {
            self.settled
                .put(task.start.command_id.as_str().to_owned(), run.clone());
        }
    }

    /// Keeps the line of each Bash or Monitor call `frame` starts, the lead's or a helper's.
    pub(crate) fn observe_calls(&mut self, frame: &ClaudeMessageFrame, run: RunId) {
        for (call_id, tool_name, input) in frame.tool_uses() {
            if !CLAUDE_BASH_TOOLS.contains(&tool_name) {
                continue;
            }
            let command = input
                .and_then(|input| {
                    <ClaudeCommandCallInput as Lenient>::read(
                        &mut serde_json::Deserializer::from_str(input.get()),
                    )
                    .ok()
                    .flatten()
                })
                .and_then(|input| input.command)
                .filter(|command| !command.is_empty());
            if let Some(command) = command {
                if self.calls.len() == COMMAND_CALLS_KEPT {
                    self.calls.pop_front();
                }
                self.calls.push_back((run, call_id.to_owned(), command));
            }
        }
    }

    /// The running command `task_id`: its row's start, and the tool call that started it where
    /// Claude Code named it.
    pub(crate) fn held_command(&self, task_id: &str) -> Option<ClaudeHeldCommand> {
        self.tasks
            .get(task_id)
            .filter(|task| task.evidence.matches())
            .cloned()
    }

    /// Even a disputed command prevents stopping an MCP call under its id.
    pub(crate) fn has_task(&self, task_id: &str) -> bool {
        self.tasks.contains_key(task_id)
    }

    /// The ids of the running command tasks that belong to `run_id`.
    pub(crate) fn command_ids_of_run(&self, run_id: RunId) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|(_, task)| task.start.run_id == run_id)
            .map(|(task_id, _)| task_id.clone())
            .collect()
    }

    /// What `frame`, of `kind`, changes in `session_id`'s running commands; `owner` resolves the run a
    /// task it starts belongs to, and the binding its ending is appended on. A task of a helper, a
    /// workflow or a tool server is no command. A later start of a task the
    /// background set already listed gives that task the line of the call that started it, and its
    /// start again.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only the task frames reach this read, and any other kind changes no command"
    )]
    pub(crate) fn read_frame(
        &mut self,
        kind: &ClaudeWireFrameKind,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        owner: impl Fn(Option<&str>) -> Option<(ClaudeBoundRun, ClaudeTaskOwner)>,
    ) -> Option<ClaudeCommandFact> {
        if *kind == ClaudeWireFrameKind::SystemBackgroundTasksChanged {
            frame.tasks.as_ref()?;
            return Some(self.list(frame, session_id, owner));
        }
        let task = frame.task_id()?;
        let report = CommandReport {
            task,
            command: frame
                .task_type
                .as_deref()
                .is_none_or(|kind| kind == COMMAND_TASK),
            parent: frame.parent_task_id(),
            run: frame.run_id(),
            tool: frame.tool_use_id(),
            description: frame.description.as_deref(),
            ambient: frame.is_ambient(),
            background: frame.is_backgrounded == Some(true),
        };
        if self.already_ended(&report) {
            return None;
        }
        if *kind == ClaudeWireFrameKind::SystemTaskStarted {
            // A helper can start a command after the lead released its turn. Such a
            // start still identifies its notification even if no live row can bind.
            self.observe_wake_target(frame, &report);
            return self
                .start(&report, session_id, owner, frame.task_type.is_some())
                .map(ClaudeCommandFact::Started);
        }
        let current = self.tasks.get_mut(task)?;
        if !current.observe(&report) {
            return None;
        }
        match kind {
            ClaudeWireFrameKind::SystemTaskUpdated => {
                let patch = frame.patch.as_ref()?;
                if patch.is_backgrounded != Some(true) {
                    return None;
                }
                current.start.is_backgrounded = true;
                current.start.can_move_to_background = false;
                Some(ClaudeCommandFact::MovedToBackground(current.start.clone()))
            }
            ClaudeWireFrameKind::SystemTaskNotification => {
                let task = self.tasks.remove(task)?;
                self.remember_end(&task);
                // Claude Code stops a task itself at its time limit, at the agent's `TaskStop`
                // and when its process restarted; each ends the command failed, with the summary.
                let outcome = match frame.status() {
                    Some("completed") => Some(ProviderCommandOutcome::Finished),
                    Some("failed") => Some(ProviderCommandOutcome::Failed),
                    Some("stopped") => Some(ProviderCommandOutcome::Stopped),
                    _ => None,
                };
                Some(ClaudeCommandFact::Ended {
                    command: task,
                    closing_call: tool_call_id_of(report.tool, session_id),
                    end: ProviderCommandEnd {
                        exit_code: None,
                        outcome,
                        duration_ms: frame.duration_ms.and_then(SafeInt::new),
                        summary: frame
                            .summary()
                            .filter(|_| outcome == Some(ProviderCommandOutcome::Stopped))
                            .map(str::to_owned),
                    },
                })
            }
            _ => None,
        }
    }

    /// The ids of the tasks running no command, a helper's, a workflow's or a tool server's, the
    /// latest background set listed.
    pub(crate) fn listed_other_tasks(&self) -> impl Iterator<Item = &str> {
        self.listed_other_task_ids.iter().map(|(id, _)| id.as_str())
    }

    /// Watchers still hold the process but are not activity.
    pub(crate) fn has_activity(&self) -> bool {
        self.tasks.values().any(|command| !command.ambient)
            || self
                .listed_other_task_ids
                .iter()
                .any(|(_, ambient)| !ambient)
    }

    /// Whether any command task still runs.
    pub(crate) fn has_running_task(&self) -> bool {
        !self.tasks.is_empty()
    }

    fn starts(&self) -> Vec<RunningCommandStart> {
        self.tasks
            .values()
            .map(|task| RunningCommandStart::from(&task.start))
            .collect()
    }

    /// Forgets every command task: the session's process is gone, and its commands with it.
    pub(crate) fn forget(&mut self) -> Vec<RunningCommandStart> {
        let starts = self.starts();
        self.calls.clear();
        self.tasks.clear();
        self.settled.clear();
        self.wakes.clear();
        self.listed_other_task_ids.clear();
        starts
    }

    fn start(
        &mut self,
        report: &CommandReport<'_>,
        session_id: SessionId,
        resolve: impl Fn(Option<&str>) -> Option<(ClaudeBoundRun, ClaudeTaskOwner)>,
        declared: bool,
    ) -> Option<CommandStart> {
        let existing = self.tasks.get_mut(report.task);
        let (run_id, origin) = if let Some(task) = existing {
            if !task.observe(report) {
                return None;
            }
            (task.start.run_id, None)
        } else {
            if !report.command {
                return None;
            }
            let origin = resolve(report.parent)?;
            (origin.0.run_id, Some(origin))
        };
        let command = report.tool.and_then(|id| {
            let index = self
                .calls
                .iter()
                .position(|(run, call, _)| *run == run_id && call == id)?;
            self.calls.remove(index).map(|(_, _, command)| command)
        });
        let call = tool_call_id_of(report.tool, session_id);
        if let Some(task) = self.tasks.get_mut(report.task) {
            // A listing or an incomplete start can precede the call id or line.
            if task.start.tool_call_id.is_none() {
                task.start.tool_call_id = call;
            }
            if task.start.line.is_none() {
                task.start.line = command.as_deref().map(bash_line_text);
            }
            task.start.is_backgrounded |= report.background;
            task.start.can_move_to_background =
                !task.start.is_backgrounded && task.start.tool_call_id.is_some();
            return Some(task.start.clone());
        }
        // Only a known Bash or Monitor opening can disambiguate an untyped start.
        if !declared && command.is_none() {
            return None;
        }
        let (run, owner) = origin?;
        let start = CommandStart {
            provider: crate::DESCRIPTOR.provider_id(),
            session_id,
            command_id: CommandId::new(report.task.to_owned())?,
            run_id,
            can_move_to_background: !report.background && call.is_some(),
            tool_call_id: call,
            expected_invocation: None,
            binding_id: run.binding_id,
            name: command_name(report.description, command.as_deref(), report.task)?,
            started_at: WireInstant::now(),
            line: command.as_deref().map(bash_line_text),
            process_id: None,
            is_backgrounded: report.background,
            holds_output_while_waiting: true,
            accepts_input: false,
        };
        let mut evidence = ClaudeCallEvidence::default();
        evidence.observe(report.run, true, report.tool.is_some());
        self.tasks.insert(
            report.task.to_owned(),
            ClaudeHeldCommand {
                start: start.clone(),
                owner,
                identity: Arc::new(()),
                parent: report.parent.map(str::to_owned),
                evidence,
                ambient: report.ambient,
            },
        );
        Some(start)
    }

    // A complete list replaces the background set. A late or contradictory entry cannot
    // turn the original task into a different command or close it by omission.
    fn list(
        &mut self,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        resolve: impl Fn(Option<&str>) -> Option<(ClaudeBoundRun, ClaudeTaskOwner)>,
    ) -> ClaudeCommandFact {
        let previous = self.starts();
        let mut reports = HashMap::<_, CommandReport<'_>>::new();
        for (id, entry) in frame.listed_entries() {
            let report = CommandReport::listed(id, entry);
            if let Some(known) = reports.get_mut(id) {
                known.merge(report);
            } else {
                reports.insert(id, report);
            }
        }
        let removed: Vec<_> = self
            .tasks
            .extract_if(|id, task| task.start.is_backgrounded && !reports.contains_key(id.as_str()))
            .map(|(_, task)| task)
            .collect();
        for task in &removed {
            self.remember_end(task);
        }
        self.listed_other_task_ids.clear();
        let mut listed = Vec::new();
        // Preserve the provider's list order, emitting each task only once.
        for (id, _) in frame.listed_entries() {
            let Some(report) = reports.remove(id) else {
                continue;
            };
            let ended = self.already_ended(&report);
            if !ended && let Some(start) = self.start(&report, session_id, &resolve, true) {
                listed.push(start);
            } else if let Some(task) = self.tasks.get(id) {
                if task.start.is_backgrounded {
                    listed.push(task.start.clone());
                }
            } else if !ended {
                self.listed_other_task_ids
                    .push((id.to_owned(), report.ambient));
            }
        }
        ClaudeCommandFact::Listed {
            session_id,
            previous,
            listed,
            removed,
        }
    }
}

// The tool call a command task's `frame` names as its start, where it names one a row can carry;
// one it cannot carry is logged, as the row's ending then names no call.
fn tool_call_id_of(tool: Option<&str>, session_id: SessionId) -> Option<ToolCallId> {
    let tool_use_id = tool?;
    ToolCallId::new(tool_use_id.to_owned())
        .inspect_err(|_| {
            tracing::warn!(
                session_id = %session_id,
                tool_use_id = %tool_use_id,
                "a Claude Code command task's call id is not one a tool call can carry, so its \
                 ending names no call"
            );
        })
        .ok()
}

// A command's name on its row: Claude Code's description of it, else its line, else its id.
fn command_name(
    description: Option<&str>,
    command: Option<&str>,
    task_id: &str,
) -> Option<NonEmptyText> {
    [description, command, Some(task_id)]
        .into_iter()
        .flatten()
        .find_map(|text| NonEmptyText::new(text.to_owned()))
}

#[cfg(test)]
mod tests;
