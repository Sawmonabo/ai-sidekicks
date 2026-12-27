//! The shell and Monitor tasks Claude Code reports, as rows of the session's running commands: a
//! task's start, its move to the background, its end and the whole set of background tasks it
//! re-sends. A helper's, a workflow's and a tool server's task are no command. Each command's
//! line is read off the Bash or Monitor call that started it. The command's wrapper pairs with
//! its row by the call id. The channel opens before each process starts so the wrapper reaches
//! the daemon. A process apart from the session's own, such as a staged review's, has a channel of
//! its own whose commands are rows under that process's one run.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock, Weak};

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::running_command_publisher::{
    CommandStart, ProviderCommandEnd, ProviderCommandOutcome, ReseedScope, RunningCommandPublisher,
    RunningCommandStart,
};
use sidekicks_provider::record_readers::filter_non_empty;

use crate::command_shape::bash_line_text;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::hooks::command_capture::CLAUDE_BASH_TOOLS;
use crate::run::routes::ClaudeBoundRun;

mod apart_run;
mod channel;
pub(crate) use channel::{
    ClaudeCommandChannel, ClaudeCommandChannels, ClaudeCommandPrograms, ClaudeSessionChannel,
};

pub(crate) use self::apart_run::ClaudeApartCommand;

/// The `task_type` of a helper's task.
pub(crate) const CLAUDE_HELPER_TASK_TYPE: &str = "local_agent";

/// The `task_type` of a tool server's call Claude Code runs in the background.
pub(crate) const CLAUDE_TOOL_SERVER_TASK_TYPE: &str = "mcp_task";

/// The `task_type` of a workflow's task.
const CLAUDE_WORKFLOW_TASK_TYPE: &str = "local_workflow";

/// How many started calls' lines are kept for the task each starts; a call's task follows it at
/// once, so only the newest few are ever looked up.
const CLAUDE_COMMAND_CALLS_KEPT: usize = 64;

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
    #[serde(default, deserialize_with = "read_lenient")]
    run_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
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
        filter_non_empty(self.run_id.as_deref())
    }

    /// A listed helper and its optional run. A list by itself establishes no new helper.
    pub(crate) fn helper_run(&self) -> Option<(String, Option<String>)> {
        if self.task_type.as_deref() != Some(CLAUDE_HELPER_TASK_TYPE) {
            return None;
        }
        Some((
            filter_non_empty(self.task_id.clone())?,
            filter_non_empty(self.run_id.clone()),
        ))
    }

    // Whether the listed task is one of the session's running commands.
    fn is_command(&self) -> bool {
        is_command_task(filter_non_empty(self.task_type.as_deref()))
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
        start: RunningCommandStart,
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
    },
}

impl ClaudeCommandFact {
    /// Hands the fact to the session's running commands.
    pub(crate) fn publish(self, publisher: &dyn RunningCommandPublisher) {
        match self {
            Self::Started(start) => publisher.command_started(start),
            Self::MovedToBackground(start) => publisher.command_moved_to_background(start),
            Self::Ended { start, end } => publisher.command_ended(&start, end),
            Self::Listed {
                session_id,
                previous,
                listed,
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
}

impl ClaudeHeldCommand {
    fn new(start: CommandStart, owner: ClaudeTaskOwner) -> Self {
        Self {
            start,
            owner,
            identity: Arc::new(()),
        }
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

/// One session's command tasks: the lines of the Bash and Monitor calls its agents started, each
/// command task by its id while it runs, and the ids of the tasks running no command the latest
/// background set listed.
#[derive(Default)]
pub(crate) struct ClaudeCommandTasks {
    calls: VecDeque<(String, String)>,
    tasks: HashMap<String, ClaudeHeldCommand>,
    listed_other_task_ids: Vec<String>,
}

impl ClaudeCommandTasks {
    /// Keeps the line of each Bash or Monitor call `frame` starts, the lead's or a helper's.
    pub(crate) fn observe_calls(&mut self, frame: &ClaudeMessageFrame) {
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
                if self.calls.len() == CLAUDE_COMMAND_CALLS_KEPT {
                    self.calls.pop_front();
                }
                self.calls.push_back((call_id.to_owned(), command));
            }
        }
    }

    /// The running command `task_id`: its row's start, and the tool call that started it where
    /// Claude Code named it.
    pub(crate) fn held_command(&self, task_id: &str) -> Option<ClaudeHeldCommand> {
        self.tasks.get(task_id).cloned()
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
    /// workflow or a tool server, or one of no kind, is no command; a later start of a task the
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
        if let Some(task) = frame.task_id().and_then(|id| self.tasks.get(id))
            && let Some(expected) = &task.start.tool_call_id
            && frame
                .tool_use_id()
                .is_some_and(|id| id != expected.as_str())
        {
            return None;
        }
        match kind {
            ClaudeWireFrameKind::SystemTaskStarted => self
                .start(frame, session_id, owner(frame.parent_task_id.as_deref()))
                .map(ClaudeCommandFact::Started),
            ClaudeWireFrameKind::SystemTaskUpdated => {
                let patch = frame.patch.as_ref()?;
                if patch.is_backgrounded != Some(true) {
                    return None;
                }
                let task = self.tasks.get_mut(frame.task_id()?)?;
                task.start.is_backgrounded = true;
                task.start.can_move_to_background = false;
                Some(ClaudeCommandFact::MovedToBackground(task.start.clone()))
            }
            ClaudeWireFrameKind::SystemTaskNotification => {
                let task = self.tasks.remove(frame.task_id()?)?;
                // Claude Code stops a task itself at its time limit, at the agent's `TaskStop`
                // and when its process restarted; each ends the command failed, with the summary.
                let outcome = match frame.status() {
                    Some("completed") => Some(ProviderCommandOutcome::Finished),
                    Some("failed") => Some(ProviderCommandOutcome::Failed),
                    Some("stopped") => Some(ProviderCommandOutcome::Stopped),
                    _ => None,
                };
                Some(ClaudeCommandFact::Ended {
                    start: RunningCommandStart::from(&task.start),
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
            ClaudeWireFrameKind::SystemBackgroundTasksChanged => {
                frame.tasks.as_ref()?;
                let previous = self.starts();
                let listed = self.list(frame, session_id, owner);
                Some(ClaudeCommandFact::Listed {
                    session_id,
                    previous,
                    listed,
                })
            }
            _ => None,
        }
    }

    /// The ids of the tasks running no command, a helper's, a workflow's or a tool server's, the
    /// latest background set listed.
    pub(crate) fn listed_other_tasks(&self) -> impl Iterator<Item = &str> {
        self.listed_other_task_ids.iter().map(String::as_str)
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
        self.listed_other_task_ids.clear();
        starts
    }

    fn start(
        &mut self,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        origin: Option<(ClaudeBoundRun, ClaudeTaskOwner)>,
    ) -> Option<CommandStart> {
        let task_id = frame.task_id()?;
        if !is_command_task(frame.task_type()) {
            return None;
        }
        let command = frame.tool_use_id().and_then(|tool_use_id| {
            let index = self.calls.iter().position(|(id, _)| id == tool_use_id)?;
            self.calls.remove(index).map(|(_, command)| command)
        });
        let tool_call_id = tool_call_id_of(frame, session_id);
        // A listing or an incomplete start can precede the tool call id.
        if let Some(task) = self.tasks.get_mut(task_id) {
            if task.start.tool_call_id.is_some() {
                return None;
            }
            task.start.tool_call_id = Some(tool_call_id?);
            task.start.is_backgrounded |= frame.is_backgrounded == Some(true);
            task.start.can_move_to_background = !task.start.is_backgrounded;
            task.start.line = command.as_deref().map(bash_line_text);
            return Some(task.start.clone());
        }
        let (run, owner) = origin?;
        let is_backgrounded = frame.is_backgrounded == Some(true);
        let start = CommandStart {
            provider: crate::DESCRIPTOR.provider_id(),
            session_id,
            command_id: CommandId::new(task_id.to_owned())?,
            run_id: run.run_id,
            can_move_to_background: !is_backgrounded && tool_call_id.is_some(),
            tool_call_id,
            binding_id: run.binding_id,
            name: command_name(frame.description.as_deref(), command.as_deref(), task_id)?,
            started_at: WireInstant::now(),
            line: command.as_deref().map(bash_line_text),
            process_id: None,
            is_backgrounded,
            holds_output_while_waiting: true,
            accepts_input: false,
        };
        self.tasks.insert(
            task_id.to_owned(),
            ClaudeHeldCommand::new(start.clone(), owner),
        );
        Some(start)
    }

    // The command tasks of a whole background set: a task held keeps its start, and one first
    // seen here is added on its listed parent's run. A background task
    // held but no longer listed ends with the reseed.
    fn list(
        &mut self,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        resolve: impl Fn(Option<&str>) -> Option<(ClaudeBoundRun, ClaudeTaskOwner)>,
    ) -> Vec<CommandStart> {
        self.listed_other_task_ids = frame
            .listed_entries()
            .filter(|(_, entry)| !entry.is_command())
            .map(|(task_id, _)| task_id.to_owned())
            .collect();
        let listed_commands: Vec<(&str, &ClaudeListedTask)> = frame
            .listed_entries()
            .filter(|(_, entry)| entry.is_command())
            .collect();
        self.tasks.retain(|task_id, task| {
            !task.start.is_backgrounded
                || listed_commands
                    .iter()
                    .any(|(listed_id, _)| *listed_id == task_id.as_str())
        });
        let mut listed = Vec::new();
        for (task_id, entry) in listed_commands {
            if let Some(task) = self.tasks.get_mut(task_id) {
                task.start.is_backgrounded = true;
                task.start.can_move_to_background = false;
                listed.push(task.start.clone());
                continue;
            }
            let Some((run, owner)) = resolve(entry.parent_task_id.as_deref()) else {
                continue;
            };
            let Some((command_id, name)) = CommandId::new(task_id.to_owned()).zip(command_name(
                entry.description.as_deref(),
                None,
                task_id,
            )) else {
                continue;
            };
            let start = CommandStart {
                provider: crate::DESCRIPTOR.provider_id(),
                session_id,
                command_id,
                run_id: run.run_id,
                tool_call_id: None,
                binding_id: run.binding_id,
                name,
                started_at: WireInstant::now(),
                line: None,
                process_id: None,
                is_backgrounded: true,
                can_move_to_background: false,
                holds_output_while_waiting: true,
                accepts_input: false,
            };
            self.tasks.insert(
                task_id.to_owned(),
                ClaudeHeldCommand::new(start.clone(), owner),
            );
            listed.push(start);
        }
        listed
    }
}

/// Whether a task of `task_type` is a shell or Monitor command: any kind but a helper, a workflow
/// and a tool server's task. A task of no kind cannot be told from a helper, so it is none.
fn is_command_task(task_type: Option<&str>) -> bool {
    task_type.is_some_and(|task_type| {
        ![
            CLAUDE_HELPER_TASK_TYPE,
            CLAUDE_WORKFLOW_TASK_TYPE,
            CLAUDE_TOOL_SERVER_TASK_TYPE,
        ]
        .contains(&task_type)
    })
}

// The tool call a command task's `frame` names as its start, where it names one a row can carry;
// one it cannot carry is logged, as the row's ending then names no call.
fn tool_call_id_of(frame: &ClaudeTaskFrame, session_id: SessionId) -> Option<ToolCallId> {
    let tool_use_id = frame.tool_use_id()?;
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
