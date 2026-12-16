//! The shell and Monitor tasks Claude Code reports, as rows of the session's running commands: a
//! task's start, its move to the background, its end and the whole set of background tasks it
//! re-sends. A helper's, a workflow's and a tool server's task are no command. Each command's
//! line is read off the Bash or Monitor call that started it, which pairs its row with the wrapper
//! that runs it, and the commands' channel opens before each process starts so the wrapper reaches
//! the daemon. A process apart from the session's own, such as a staged review's, has a channel of
//! its own whose commands are rows under that process's one run.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::command::CommandId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_platforms::{FolderArrivalWatch, PinnedProcess, RUNS_COMMAND_WRAPPER};
use sidekicks_provider::command::askpass::command_prompt_environment;
use sidekicks_provider::command::channel::follower::CommandChannelFollower;
use sidekicks_provider::command::channel::records::{LineCapture, follow_channel_records};
use sidekicks_provider::command::channel::{CommandChannel, command_channel_root};
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::command::waiting_checks::InputWaitReader;
use sidekicks_provider::command::wrapper::COMMAND_PROVIDER_VARIABLE;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::running_command_publisher::{
    CommandStart, ProviderCommandEnd, ReseedScope, RunningCommandPublisher,
};
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use self::apart_run::ClaudeApartRunCommands;
use crate::DESCRIPTOR;
use crate::command_shape::{CLAUDE_SHELL_PREFIX_COMMAND, bash_line_text};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::hooks::command_capture::CLAUDE_MONITOR_TOOL_NAME;
use crate::run::routes::ClaudeBoundRun;
use crate::spawn::settings::CLAUDE_SHELL_TOOL_NAME;

mod apart_run;

pub(crate) use self::apart_run::ClaudeApartCommand;

/// The `task_type` of a helper's task.
pub(crate) const CLAUDE_HELPER_TASK_TYPE: &str = "local_agent";

/// The `task_type` of a tool server's call Claude Code runs in the background.
pub(crate) const CLAUDE_TOOL_SERVER_TASK_TYPE: &str = "mcp_task";

/// The `task_type` of a workflow's task.
const CLAUDE_WORKFLOW_TASK_TYPE: &str = "local_workflow";

/// The tools whose calls start a shell or Monitor task, each naming its line in `command`.
const CLAUDE_COMMAND_TOOLS: [&str; 2] = [CLAUDE_SHELL_TOOL_NAME, CLAUDE_MONITOR_TOOL_NAME];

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

#[derive(Deserialize)]
struct ClaudeListedTask {
    #[serde(default, deserialize_with = "read_lenient")]
    task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    task_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
}

impl ClaudeListedTask {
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

    // Each task a background list names by a non-empty id, with its entry.
    fn listed_entries(&self) -> impl Iterator<Item = (&str, &ClaudeListedTask)> {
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
        /// The session.
        session_id: SessionId,
        /// The command.
        command_id: CommandId,
        /// How Claude Code reported it ended.
        end: ProviderCommandEnd,
    },
    /// Every command running in the background now.
    Listed {
        /// The session.
        session_id: SessionId,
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
            Self::Ended {
                session_id,
                command_id,
                end,
            } => publisher.command_ended(session_id, command_id, end),
            Self::Listed { session_id, listed } => {
                publisher.commands_listed(session_id, ReseedScope::BackgroundCommands, listed);
            }
        }
    }
}

/// A running command a process's tasks hold: its row's start, and the tool call that started it
/// where Claude Code named it.
#[derive(Clone)]
pub(crate) struct ClaudeHeldCommand {
    /// The tool call that started it.
    pub(crate) tool_use_id: Option<String>,
    /// Its row's start.
    pub(crate) start: CommandStart,
}

// A command task the session's running commands hold, with the call that started it.
struct ClaudeCommandTask {
    tool_use_id: Option<String>,
    start: CommandStart,
}

/// One session's command tasks: the lines of the Bash and Monitor calls its agents started, each
/// command task by its id while it runs, and the ids of the tasks running no command the latest
/// background set listed.
#[derive(Default)]
pub(crate) struct ClaudeCommandTasks {
    calls: VecDeque<(String, String)>,
    tasks: HashMap<String, ClaudeCommandTask>,
    listed_other_task_ids: Vec<String>,
}

impl ClaudeCommandTasks {
    /// Keeps the line of each Bash or Monitor call `frame` starts, the lead's or a helper's.
    pub(crate) fn observe_calls(&mut self, frame: &ClaudeMessageFrame) {
        for (call_id, tool_name, input) in frame.tool_uses() {
            if !CLAUDE_COMMAND_TOOLS.contains(&tool_name) {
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
        let task = self.tasks.get(task_id)?;
        Some(ClaudeHeldCommand {
            tool_use_id: task.tool_use_id.clone(),
            start: task.start.clone(),
        })
    }

    /// The ids of the running command tasks that belong to `run_id`.
    pub(crate) fn command_ids_of_run(&self, run_id: RunId) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|(_, task)| task.start.run_id == run_id)
            .map(|(task_id, _)| task_id.clone())
            .collect()
    }

    /// What `frame`, of `kind`, changes in `session_id`'s running commands; `run` is the run a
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
        run: Option<&ClaudeBoundRun>,
    ) -> Option<ClaudeCommandFact> {
        match kind {
            ClaudeWireFrameKind::SystemTaskStarted => self
                .start(frame, session_id, run)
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
                let is_stopped_by_provider = frame.status() == Some("stopped");
                Some(ClaudeCommandFact::Ended {
                    session_id,
                    command_id: task.start.command_id,
                    end: ProviderCommandEnd {
                        exit_code: None,
                        is_stopped_by_provider,
                        summary: frame
                            .summary()
                            .filter(|_| is_stopped_by_provider)
                            .map(str::to_owned),
                    },
                })
            }
            ClaudeWireFrameKind::SystemBackgroundTasksChanged => {
                let listed = self.list(frame, session_id, run);
                Some(ClaudeCommandFact::Listed { session_id, listed })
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

    /// Forgets every command task: the session's process is gone, and its commands with it.
    pub(crate) fn forget(&mut self) {
        self.calls.clear();
        self.tasks.clear();
        self.listed_other_task_ids.clear();
    }

    fn start(
        &mut self,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        run: Option<&ClaudeBoundRun>,
    ) -> Option<CommandStart> {
        let task_id = frame.task_id()?;
        if !is_command_task(frame.task_type()) {
            return None;
        }
        let command = frame.tool_use_id().and_then(|tool_use_id| {
            let index = self.calls.iter().position(|(id, _)| id == tool_use_id)?;
            self.calls.remove(index).map(|(_, command)| command)
        });
        // A task the background set listed first learns its call here.
        if let Some(task) = self.tasks.get_mut(task_id) {
            if task.tool_use_id.is_some() {
                return None;
            }
            task.tool_use_id = Some(frame.tool_use_id()?.to_owned());
            task.start.tool_call_id = tool_call_id_of(frame, session_id);
            task.start.line = command.as_deref().map(bash_line_text);
            return Some(task.start.clone());
        }
        let is_backgrounded = frame.is_backgrounded == Some(true);
        let start = CommandStart {
            session_id,
            command_id: CommandId::new(task_id.to_owned())?,
            run_id: run?.run_id,
            tool_call_id: tool_call_id_of(frame, session_id),
            binding_id: run?.binding_id.clone(),
            name: command_name(frame.description.as_deref(), command.as_deref(), task_id)?,
            started_at: WireInstant::now(),
            line: command.as_deref().map(bash_line_text),
            process_id: None,
            is_backgrounded,
            can_move_to_background: !is_backgrounded,
            accepts_input: false,
        };
        self.tasks.insert(
            task_id.to_owned(),
            ClaudeCommandTask {
                tool_use_id: frame.tool_use_id().map(str::to_owned),
                start: start.clone(),
            },
        );
        Some(start)
    }

    // The command tasks of a whole background set: a task held keeps its start, and one first
    // seen here, which Claude Code lists before its start, is added on `run`. A background task
    // held but no longer listed ends with the reseed.
    fn list(
        &mut self,
        frame: &ClaudeTaskFrame,
        session_id: SessionId,
        run: Option<&ClaudeBoundRun>,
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
            let Some(start) = run.and_then(|run| {
                Some(CommandStart {
                    session_id,
                    command_id: CommandId::new(task_id.to_owned())?,
                    run_id: run.run_id,
                    tool_call_id: None,
                    binding_id: run.binding_id.clone(),
                    name: command_name(entry.description.as_deref(), None, task_id)?,
                    started_at: WireInstant::now(),
                    line: None,
                    process_id: None,
                    is_backgrounded: true,
                    can_move_to_background: false,
                    accepts_input: false,
                })
            }) else {
                continue;
            };
            self.tasks.insert(
                task_id.to_owned(),
                ClaudeCommandTask {
                    tool_use_id: None,
                    start: start.clone(),
                },
            );
            listed.push(start);
        }
        listed
    }
}

/// The command wrapper's and the command askpass's links, absolute, which every session process's
/// commands run under.
#[derive(Clone)]
pub(crate) struct ClaudeCommandPrograms {
    /// The command wrapper's link, Claude Code's shell prefix.
    pub(crate) wrapper_program: PathBuf,
    /// The command askpass's link, which a command's git and ssh ask through.
    pub(crate) askpass_program: PathBuf,
}

/// Every session's command channel, one per session from its first spawn to its close: where
/// each opens, the programs its commands run under, how a party's place under the provider's
/// process is read, how a command's wait for input is read, the running commands each channel's
/// records reach and how each line's command is paired and captured.
pub(crate) struct ClaudeCommandChannels {
    root: PathBuf,
    programs: ClaudeCommandPrograms,
    caller_processes: Arc<dyn CallerProcessReader>,
    input_waits: Arc<dyn InputWaitReader>,
    /// The running commands every channel's records reach, which find a command's wrapper.
    pub(crate) command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
    line_capture: LineCapture,
    sessions: Mutex<HashMap<SessionId, Arc<ClaudeCommandChannel>>>,
    // Each session's channels apart from its own, while their callers hold them.
    apart: Mutex<HashMap<SessionId, Vec<Weak<ClaudeCommandChannel>>>>,
}

/// A session's command channel as a spawn takes it: the one the session already holds, which a
/// restarted process follows, or one opened for this spawn, which a failed spawn closes.
pub(crate) enum ClaudeSessionChannel {
    /// The session's channel from an earlier spawn.
    Held(Arc<ClaudeCommandChannel>),
    /// A channel opened for this spawn.
    Opened(Arc<ClaudeCommandChannel>),
}

impl ClaudeSessionChannel {
    /// The channel.
    pub(crate) fn channel(&self) -> &Arc<ClaudeCommandChannel> {
        match self {
            Self::Held(channel) | Self::Opened(channel) => channel,
        }
    }
}

impl ClaudeCommandChannels {
    /// Separate watches for an agent whose process and commands can outlive the lead's.
    pub(crate) fn for_agent(&self, line_capture: LineCapture) -> Self {
        Self {
            root: self.root.clone(),
            programs: self.programs.clone(),
            caller_processes: Arc::clone(&self.caller_processes),
            input_waits: Arc::clone(&self.input_waits),
            command_output: Arc::clone(&self.command_output),
            line_capture,
            sessions: Mutex::default(),
            apart: Mutex::default(),
        }
    }

    /// The channels of a daemon whose data folder is `data_folder`, its commands run under
    /// `programs`.
    pub(crate) fn new(
        data_folder: &Path,
        programs: ClaudeCommandPrograms,
        caller_processes: Arc<dyn CallerProcessReader>,
        input_waits: Arc<dyn InputWaitReader>,
        command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
        line_capture: LineCapture,
    ) -> Self {
        Self {
            root: command_channel_root(data_folder),
            programs,
            caller_processes,
            input_waits,
            command_output,
            line_capture,
            sessions: Mutex::default(),
            apart: Mutex::default(),
        }
    }

    /// The channel of the session `session_id`'s processes: the one it holds, else one opened now,
    /// its watch made before the first process starts; `None` where the system runs no command
    /// wrapper, and while the running commands are not registered, since no record could reach a
    /// row. Fails with the system's error when the folder cannot be made or watched, or a path is
    /// no text a process environment can carry.
    pub(crate) async fn open(
        &self,
        session_id: SessionId,
    ) -> io::Result<Option<ClaudeSessionChannel>> {
        if let Some(channel) = lock(&self.sessions).get(&session_id) {
            return Ok(Some(ClaudeSessionChannel::Held(Arc::clone(channel))));
        }
        let Some(opened) = self.open_channel(session_id, None).await? else {
            return Ok(None);
        };
        lock(&self.sessions).insert(session_id, Arc::clone(&opened));
        Ok(Some(ClaudeSessionChannel::Opened(opened)))
    }

    /// A channel of its own for one process of the session `session_id` apart from its own that
    /// runs only `run`, such as a staged review's, whose commands are rows under that run, ending
    /// on its binding; the caller closes it once that process ended. `None` and failures as
    /// [`Self::open`] answers them.
    pub(crate) async fn open_apart(
        &self,
        session_id: SessionId,
        run: ClaudeBoundRun,
    ) -> io::Result<Option<Arc<ClaudeCommandChannel>>> {
        let opened = self.open_channel(session_id, Some(run)).await?;
        if let Some(opened) = &opened {
            let mut apart = lock(&self.apart);
            let channels = apart.entry(session_id).or_default();
            channels.retain(|channel| channel.strong_count() > 0);
            channels.push(Arc::downgrade(opened));
        }
        Ok(opened)
    }

    /// The running command `task_id` of a process of `session_id` apart from its own, with the
    /// process it runs in; `None` where no such process runs it.
    pub(crate) fn apart_command(
        &self,
        session_id: SessionId,
        task_id: &str,
    ) -> Option<ClaudeApartCommand> {
        let channels: Vec<_> = lock(&self.apart)
            .get(&session_id)?
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        channels
            .iter()
            .filter_map(|channel| channel.apart_run.as_ref())
            .find_map(|apart_run| apart_run.held_command(task_id))
    }

    // A channel for a process of `session_id`, reading its task frames onto `apart_run` where it
    // runs only that run.
    async fn open_channel(
        &self,
        session_id: SessionId,
        apart_run: Option<ClaudeBoundRun>,
    ) -> io::Result<Option<Arc<ClaudeCommandChannel>>> {
        if !RUNS_COMMAND_WRAPPER {
            return Ok(None);
        }
        let Some(sets) = self.command_output.port().cloned() else {
            return Ok(None);
        };
        let folder = self
            .root
            .join(session_id.to_string())
            .join(mint_uuid_v7().to_string());
        let caller_processes = Arc::clone(&self.caller_processes);
        let wrapper = self.programs.wrapper_program.clone();
        let askpass = self.programs.askpass_program.clone();
        // The open makes its folders, a blocking call.
        let channel = Arc::new(
            tokio::task::spawn_blocking(move || {
                CommandChannel::open(folder, caller_processes, &wrapper, &askpass)
            })
            .await
            .map_err(io::Error::other)??,
        );
        match self
            .follow_ready(session_id, apart_run, &channel, sets)
            .await
        {
            Ok(opened) => Ok(Some(opened)),
            // A channel that cannot be followed takes its folder with it.
            Err(error) => {
                if let Err(close_error) = channel.close().await {
                    tracing::warn!(
                        %session_id,
                        error = &close_error as &(dyn std::error::Error + 'static),
                        "a command channel that could not be readied left its folder behind"
                    );
                }
                Err(error)
            }
        }
    }

    // The opened `channel` readied for its process: its environment and its watch.
    async fn follow_ready(
        &self,
        session_id: SessionId,
        apart_run: Option<ClaudeBoundRun>,
        channel: &Arc<CommandChannel>,
        sets: Arc<RunningCommandSets>,
    ) -> io::Result<Arc<ClaudeCommandChannel>> {
        let mut environment = channel
            .environment()
            .into_iter()
            .map(|(name, value)| Ok((name, environment_text(value)?)))
            .collect::<io::Result<Vec<_>>>()?;
        environment.extend([
            (
                CLAUDE_SHELL_PREFIX_COMMAND.variable,
                environment_text(self.programs.wrapper_program.clone().into_os_string())?,
            ),
            (COMMAND_PROVIDER_VARIABLE, DESCRIPTOR.id.to_owned()),
        ]);
        environment.extend(command_prompt_environment(&self.programs.askpass_program));
        let watch = channel.watch().await?;
        Ok(Arc::new(ClaudeCommandChannel {
            session_id,
            channel: Arc::clone(channel),
            environment,
            apart_run: apart_run
                .map(|run| ClaudeApartRunCommands::new(session_id, run, Arc::clone(&sets))),
            sets,
            input_waits: Arc::clone(&self.input_waits),
            line_capture: self.line_capture.clone(),
            watch: Mutex::new(Some(watch)),
            follower: OnceLock::new(),
        }))
    }

    /// Closes the session `session_id`'s channel, once the session ended or its first spawn
    /// failed; nothing for a session that holds none. Fails with the system's error when the
    /// channel's folder cannot be removed.
    pub(crate) async fn close(&self, session_id: SessionId) -> io::Result<()> {
        lock(&self.apart).remove(&session_id);
        let channel = lock(&self.sessions).remove(&session_id);
        match channel {
            Some(channel) => channel.close().await,
            None => Ok(()),
        }
    }
}

/// One session process's command channel, open before the process starts and followed once it
/// runs.
pub(crate) struct ClaudeCommandChannel {
    session_id: SessionId,
    channel: Arc<CommandChannel>,
    environment: Vec<(&'static str, String)>,
    apart_run: Option<ClaudeApartRunCommands>,
    sets: Arc<RunningCommandSets>,
    input_waits: Arc<dyn InputWaitReader>,
    line_capture: LineCapture,
    watch: Mutex<Option<FolderArrivalWatch>>,
    follower: OnceLock<CommandChannelFollower>,
}

impl ClaudeCommandChannel {
    /// The variables the process's commands carry so they run under the wrapper, which reaches
    /// the channel, and their git and ssh ask through the askpass; the process's settings document
    /// sets them.
    pub(crate) fn environment(&self) -> &[(&'static str, String)] {
        &self.environment
    }

    /// The task frames' reading of a process apart from the session's own, whose commands are rows
    /// under its one run; `None` for the session's own channel, whose stream reads them.
    pub(crate) fn apart_run(&self) -> Option<&ClaudeApartRunCommands> {
        self.apart_run.as_ref()
    }

    /// The provider's process the channel is bound to; `None` before the first follow.
    #[cfg(test)]
    pub(crate) fn bound_process_id(&self) -> Option<u32> {
        self.channel.bound_process_id()
    }

    /// The channel's folder, which the process's sandbox lets its commands write.
    pub(crate) fn folder(&self) -> &Path {
        self.channel.folder()
    }

    /// The folder of the daemon's requests to its parties, which the sandbox keeps read-only.
    pub(crate) fn requests_folder(&self) -> PathBuf {
        self.channel.requests_folder()
    }

    /// Binds the channel to the pinned provider process and follows its records into
    /// the session's running commands; a later call, for a restarted process, only binds it.
    pub(crate) fn follow(&self, process: PinnedProcess) {
        self.channel.bind(process);
        let mut ready_watch = lock(&self.watch);
        let Some(watch) = ready_watch.take() else {
            return;
        };
        let session_id = self.session_id;
        let followed = follow_channel_records(
            session_id,
            self.apart_run().map(ClaudeApartRunCommands::run_id),
            Arc::clone(&self.channel),
            watch,
            Arc::clone(&self.sets),
            Arc::clone(&self.input_waits),
            self.line_capture.clone(),
        );
        self.follower.get_or_init(|| {
            let task = tokio::spawn(async move {
                // The watch failing ends the following; the commands' rows keep what the provider
                // reports, without their output, input waits or prompts.
                if let Err(error) = followed.await {
                    tracing::error!(
                        %session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "a Claude Code process's command channel stopped being followed"
                    );
                }
            });
            CommandChannelFollower::new(Arc::clone(&self.channel), Some(task))
        });
        drop(ready_watch);
    }

    /// Stops following and removes the channel, once every process it served ended; a restarted
    /// process of the session follows the same channel instead. Fails with the system's error
    /// when the folder cannot be removed.
    pub(crate) async fn close(&self) -> io::Result<()> {
        drop(lock(&self.watch).take());
        self.follower
            .get_or_init(|| CommandChannelFollower::new(Arc::clone(&self.channel), None))
            .close_channel()
            .await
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

// `value` as the text a process environment carries.
fn environment_text(value: OsString) -> io::Result<String> {
    value.into_string().map_err(|value| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the path {} is no text", value.to_string_lossy()),
        )
    })
}

#[cfg(test)]
mod tests;
