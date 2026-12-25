//! The commands of a session's process apart from its own, such as a staged review's, as rows of
//! the session's running commands under that process's one run. Its frames are read as the
//! session's own are, but a whole background list and the process's end touch only its own rows,
//! since the session's own process keeps its rows in the same set.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::port::running_command_publisher::{
    ProviderCommandEnd, ProviderCommandOutcome, RunningCommandPublisher,
};
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeCommandFact, ClaudeCommandTasks, ClaudeHeldCommand, ClaudeTaskFrame};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::channel::ClaudeProcessChannel;

/// How a command of the process ends when its task leaves the background list or outlives the
/// process: stopped by Claude Code, as a task of a process that ended is.
const STOPPED_BY_PROVIDER: ProviderCommandEnd = ProviderCommandEnd {
    exit_code: None,
    outcome: Some(ProviderCommandOutcome::Stopped),
    duration_ms: None,
    summary: None,
};

/// A running command of a process apart from the session's own, with that process, which its
/// stop and its move to the background go to.
pub(crate) struct ClaudeApartCommand {
    /// The process running it.
    pub(crate) process: Arc<dyn ClaudeProcessChannel>,
    /// The command.
    pub(crate) command: ClaudeHeldCommand,
}

/// One apart process's command tasks, each a row under `run` in its session's running commands
/// whose ending is appended on the run's binding, and the process once it is up.
pub(crate) struct ClaudeApartRunCommands {
    session_id: SessionId,
    run: ClaudeBoundRun,
    sets: Arc<RunningCommandSets>,
    /// The calls the wrapper can pair with on this channel alone.
    pub(crate) windows: Arc<ClaudeCommandWindows>,
    tasks: Mutex<ClaudeCommandTasks>,
    process: Mutex<Option<Arc<dyn ClaudeProcessChannel>>>,
}

impl ClaudeApartRunCommands {
    /// The commands of a process of `session_id` that runs only `run`, reported to `sets`, which
    /// leave them alone at the session's own process's whole list and end.
    pub(super) fn new(
        session_id: SessionId,
        run: ClaudeBoundRun,
        sets: Arc<RunningCommandSets>,
        windows: Arc<ClaudeCommandWindows>,
    ) -> Self {
        sets.apart_run_started(session_id, run.run_id);
        Self {
            session_id,
            run,
            sets,
            windows,
            tasks: Mutex::default(),
            process: Mutex::new(None),
        }
    }

    /// The one run the process runs.
    pub(super) fn run_id(&self) -> RunId {
        self.run.run_id
    }

    /// The process is up: its commands' stops and moves go to it until it ends.
    pub(crate) fn serve(&self, process: Arc<dyn ClaudeProcessChannel>) {
        *lock(&self.process) = Some(process);
    }

    /// The running command `task_id` with the process running it; `None` for a command the
    /// process does not run, or before it is up.
    pub(super) fn held_command(&self, task_id: &str) -> Option<ClaudeApartCommand> {
        let command = lock(&self.tasks).held_command(task_id)?;
        let process = lock(&self.process).clone()?;
        Some(ClaudeApartCommand { process, command })
    }

    /// Reads one frame of `frame_kind` the process wrote, its lead's or a helper's: a Bash or
    /// Monitor call's line, and a task's start, move to the background or end.
    pub(crate) fn read_frame(&self, frame_kind: &str, text: &str) {
        let Some(kind) = ClaudeWireFrameKind::read(frame_kind) else {
            return;
        };
        let mut tasks = lock(&self.tasks);
        if kind == ClaudeWireFrameKind::Assistant {
            if let Ok(message) = serde_json::from_str::<ClaudeMessageFrame>(text) {
                tasks.observe_calls(&message);
            }
            return;
        }
        if kind == ClaudeWireFrameKind::User {
            if let Ok(message) = serde_json::from_str::<ClaudeMessageFrame>(text) {
                for (id, is_error) in message.tool_results() {
                    if let Some(closing) =
                        self.windows.take_tool_result(self.session_id, id, is_error)
                    {
                        self.windows.close(closing);
                    }
                }
            }
            return;
        }
        if kind == ClaudeWireFrameKind::SystemPermissionDenied {
            if let Some(id) = ClaudeTaskFrame::read(text).and_then(|frame| frame.tool_use_id)
                && let Some(closing) = self.windows.take_unrun(self.session_id, &id)
            {
                self.windows.close(closing);
            }
            return;
        }
        if !kind.is_task() {
            return;
        }
        let Some(frame) = ClaudeTaskFrame::read(text) else {
            return;
        };
        if kind == ClaudeWireFrameKind::SystemTaskNotification
            && let Some(id) = frame.tool_use_id()
            && let Some(closing) = self.windows.take_task_end(self.session_id, id)
        {
            self.windows.close(closing);
        }
        let held_in_background: Vec<_> = tasks
            .tasks
            .iter()
            .filter(|(_, task)| task.start.is_backgrounded)
            .map(|(task_id, task)| (task_id.clone(), task.start.command_id.clone()))
            .collect();
        match tasks.read_frame(&kind, &frame, self.session_id, Some(&self.run)) {
            // The set's own reseed would end the session process's background rows too, so the
            // list's changes are told row by row.
            Some(ClaudeCommandFact::Listed { listed, .. }) => {
                for (task_id, command_id) in held_in_background {
                    if !tasks.tasks.contains_key(&task_id) {
                        self.sets
                            .command_ended(self.session_id, command_id, STOPPED_BY_PROVIDER);
                    }
                }
                for start in listed {
                    self.sets.command_moved_to_background(start);
                }
            }
            Some(fact) => fact.publish(&*self.sets),
            None => {}
        }
    }

    /// Ends every row still open, once the process ended and its tasks with it.
    pub(crate) fn end(&self) {
        lock(&self.process).take();
        let tasks = std::mem::take(&mut *lock(&self.tasks));
        for task in tasks.tasks.into_values() {
            self.sets
                .command_ended(self.session_id, task.start.command_id, STOPPED_BY_PROVIDER);
        }
        self.sets.apart_run_ended(self.session_id, self.run.run_id);
    }
}
