//! A typed skill can launch a foreground helper without a tool call. Claude mirrors its
//! messages live and replays them on stdout after announcing the helper's end. Only an
//! invocation linked to this input may keep a transcript route through that replay.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use uuid::Uuid;

use super::ClaudeConfirmedEnd;
use crate::event_normalizer::{ClaudeSubagentLifecycleSignal, ClaudeSubagentSignal};
use crate::session::frame_observation::ClaudeStreamFrameRead;
use crate::session::process::{CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeStreamFrame};
use crate::session::state::{
    ClaudeHelperLaunch, ClaudeHelperWait, ClaudeRegisteredHelper, ClaudeSessionRoutingBand,
};
use crate::session::transport::declarations::{
    ClaudeCommandState, ClaudeFrameSource, ClaudeHelperTaskRuns, ClaudeInboundFrameObservation,
};

/// At capacity keep existing UUIDs and leave all new rows to native stdout.
pub(super) const MAX_ROWS: usize = 16_384;
const MAX_HELPERS: usize = 128;

/// A command's replay and any later wake of its no-call root. Previously seen
/// UUIDs stay fenced until the next command, even when no helper is running.
#[derive(Default)]
pub(crate) struct ClaudeCommandFork {
    input: Option<Uuid>,
    root: Option<String>,
    pending: VecDeque<ClaudeStreamFrame>,
    parents: HashMap<String, (String, String)>,
    early: HashMap<String, Vec<String>>,
    early_bytes: usize,
    /// The exact native invocation for each task in this command.
    pub(super) helpers: HashMap<String, Arc<OnceLock<()>>>,
    rows: HashMap<Uuid, ForkRow>,
    reported_full: bool,
    notifications: Vec<ClaudeForkEnd>,
    held_bytes: usize,
}

/// Native confirmation remains authoritative while the mirror finishes a transcript.
pub(crate) enum ClaudeForkEnd {
    /// The original notification, delivered normally once the transcript drains.
    Notification(Box<ClaudeStreamFrame>),
    /// An independently confirmed background removal, if the notification never arrives.
    Removed(String, ClaudeConfirmedEnd),
}

impl ClaudeForkEnd {
    fn id(&self) -> Option<&str> {
        match self {
            Self::Notification(frame) => frame
                .observation
                .subagent_lifecycle
                .as_ref()
                .map(|signal| signal.subagent_id.as_str()),
            Self::Removed(id, _) => Some(id),
        }
    }
}

struct ForkRow {
    invocation: Arc<OnceLock<()>>,
    request: Option<blake3::Hash>,
    forwarded: bool,
}

#[derive(Deserialize)]
struct Start<'a> {
    session_id: &'a str,
    ambient: Option<bool>,
    skip_transcript: Option<bool>,
    spawn_depth: Option<u32>,
    parent_task_id: Option<&'a str>,
    tool_use_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct Notification<'a> {
    status: &'a str,
}

impl ClaudeCommandFork {
    pub(super) fn register(&mut self, id: &str, invocation: &Arc<OnceLock<()>>, root: bool) {
        if root {
            self.root = Some(id.to_owned());
        }
        self.helpers.insert(id.to_owned(), Arc::clone(invocation));
    }

    fn take_end(&mut self, id: Option<&str>) -> Option<ClaudeForkEnd> {
        let index = self
            .notifications
            .iter()
            .position(|end| id.is_none() || end.id() == id)?;
        let end = self.notifications.remove(index);
        if let ClaudeForkEnd::Notification(frame) = &end {
            self.held_bytes -= frame.text.len();
        }
        Some(end)
    }

    pub(super) fn defer_removal(&mut self, id: &str, end: ClaudeConfirmedEnd) {
        self.notifications
            .push(ClaudeForkEnd::Removed(id.to_owned(), end));
    }
}

impl ClaudeSessionRoutingBand {
    /// A synthetic replay parent has no real tool ID. Only the verified command's
    /// original foreground invocation can own it, never a later resume.
    pub(crate) fn fork_started_by(&self, call: &str) -> Option<&str> {
        let name = call.strip_prefix("forked-command-")?;
        let fork = self.command_fork.as_ref()?;
        let root = fork.root.as_deref()?;
        let start = self.helper_tasks.get(root)?.registered.as_ref()?;
        (!name.trim().is_empty()
            && fork.input.is_some()
            && !start.resumed
            && self.owns_fork_helper(root))
        .then_some(root)
    }

    /// A matching task can launch this skill or descend from one of its helpers.
    pub(super) fn is_fork_start(
        &self,
        start: &ClaudeSubagentLifecycleSignal,
        text: &str,
        session: &str,
        registered: Option<&ClaudeRegisteredHelper>,
    ) -> bool {
        if !start.is_declared_helper
            || self.command_fork.as_ref().is_some_and(|fork| {
                fork.helpers.len() >= MAX_HELPERS && !fork.helpers.contains_key(&start.subagent_id)
            })
        {
            return false;
        }
        let Ok(task) = serde_json::from_str::<Start>(text) else {
            return false;
        };
        if task.session_id != session {
            return false;
        }
        if let Some(prior) = registered {
            // Only a typed root lacks a forwarding call on resumption. Other
            // helpers keep their first Agent call even under a new sender.
            return matches!(prior.launch, ClaudeHelperLaunch::Command)
                && start.parent_tool_use_id.is_some();
        }
        if let Some(parent) = &start.parent_task_id {
            return self.can_launch_in_fork(parent);
        }
        // An alias can differ from both the typed name and the forwarded parent marker.
        self.command_fork
            .as_ref()
            .is_some_and(|fork| fork.input.is_some() && fork.root.is_none())
            && task.parent_task_id.is_none()
            && start.is_backgrounded == Some(false)
            && task.tool_use_id.is_none()
            && start
                .task
                .as_ref()
                .is_some_and(|name| name.as_str().starts_with('/'))
            && task.ambient == Some(true)
            && task.skip_transcript == Some(true)
            && task.spawn_depth == Some(1)
    }

    /// A resumed helper can start again in this command. Retire its prior invocation
    /// with its own outcome before the replacement takes its route.
    pub(crate) fn take_replaced_end(
        &mut self,
        observation: &ClaudeInboundFrameObservation,
    ) -> Option<ClaudeForkEnd> {
        let fork = self.command_fork.as_mut()?;
        let ClaudeHelperTaskRuns::Event {
            task_id,
            run_id,
            call_id,
            ..
        } = observation.helper_task_runs.as_ref()?
        else {
            return None;
        };
        let task = self.helper_tasks.get(task_id)?;
        let start = task.registered.as_ref()?;
        let replaces = match run_id {
            Some(run) => {
                start.run.compare_report(run).is_gt() && !task.latest.compare_report(run).is_lt()
            }
            None => {
                matches!(start.launch, ClaudeHelperLaunch::Command)
                    && !task.latest.is_numbered()
                    && call_id != &start.current_call
                    && call_id
                        .as_ref()
                        .is_some_and(|call| self.message_call_ids.contains(call))
            }
        };
        if start.wait != ClaudeHelperWait::Replay || !replaces {
            return None;
        }
        fork.take_end(Some(task_id))
    }

    /// Only a matching session and physical input can identify this command.
    pub(crate) fn read_command_start<'a>(
        frame: &'a ClaudeStreamFrame,
        session: &str,
    ) -> Option<(&'a str, Uuid)> {
        let command = frame.observation.command.as_ref()?;
        if command.state != ClaudeCommandState::Started
            || frame.observation.provider_session_id.as_deref() != Some(session)
        {
            return None;
        }
        Some((
            &command.command_uuid,
            Uuid::parse_str(&command.command_uuid).ok()?,
        ))
    }

    /// Finish a prior replay before the lead's result, another typed command or process exit.
    pub(crate) fn advance_command(
        &mut self,
        next: Option<&ClaudeStreamFrame>,
        input: Option<Uuid>,
    ) -> Vec<ClaudeForkEnd> {
        if let Some(frame) = next
            && input.is_none()
        {
            let Some(current) = self.command_fork.as_ref().and_then(|fork| fork.input) else {
                return Vec::new();
            };
            if frame.observation.result_input_uuid != Some(current)
                && !frame.observation.command.as_ref().is_some_and(|command| {
                    command.state != ClaudeCommandState::Started
                        && Uuid::parse_str(&command.command_uuid).ok() == Some(current)
                })
            {
                return Vec::new();
            }
        }
        if next.is_none() {
            return self
                .command_fork
                .take()
                .map_or_else(Vec::new, |fork| fork.notifications);
        }
        let fork = self
            .command_fork
            .get_or_insert_with(ClaudeCommandFork::default);
        fork.input = input;
        fork.root = None;
        debug_assert!(fork.pending.is_empty());
        fork.parents.clear();
        fork.early.clear();
        fork.early_bytes = 0;
        fork.held_bytes = 0;
        if input.is_some() {
            fork.helpers.retain(|id, invocation| {
                self.router.child_attribution_for(id).is_some()
                    && self
                        .helper_tasks
                        .get(id)
                        .and_then(|task| task.registered.as_ref())
                        .is_some_and(|start| {
                            start.wait != ClaudeHelperWait::Replay
                                && Arc::ptr_eq(invocation, &start.backgrounded)
                        })
            });
            if fork.helpers.is_empty() {
                fork.rows.clear();
            }
        }
        std::mem::take(&mut fork.notifications)
    }

    /// Exclude another invocation that has taken this helper ID.
    pub(crate) fn owns_fork_helper(&self, id: &str) -> bool {
        let Some(invocation) = self
            .command_fork
            .as_ref()
            .and_then(|fork| fork.helpers.get(id))
        else {
            return false;
        };
        self.router.child_attribution_for(id).is_some()
            && self
                .helper_tasks
                .get(id)
                .and_then(|task| task.registered.as_ref())
                .is_some_and(|start| Arc::ptr_eq(invocation, &start.backgrounded))
    }

    /// A route retained for final transcript rows can no longer launch helpers.
    pub(crate) fn can_launch_in_fork(&self, id: &str) -> bool {
        self.owns_fork_helper(id) && self.active_helper(id).is_some()
    }

    /// Metadata can precede the native start. It may fill in an absent parent only
    /// for a matching launch call by a live member of this command.
    pub(crate) fn note_fork_parent(
        &mut self,
        id: &str,
        parent: &str,
        call: &str,
    ) -> Option<ClaudeStreamFrame> {
        if !self.can_launch_in_fork(parent)
            || self
                .helper_tasks
                .get(id)
                .is_some_and(|task| task.registered.is_some())
            || id.len() > 256
            || call.is_empty()
            || call.len() > 512
            || parent.len() > 256
        {
            return None;
        }
        let fork = self.command_fork.as_mut()?;
        if let Some(index) = fork.pending.iter().position(|frame| {
            frame
                .observation
                .subagent_lifecycle
                .as_ref()
                .is_some_and(|start| {
                    start.subagent_id == id && start.parent_tool_use_id.as_deref() == Some(call)
                })
        }) {
            let mut frame = fork.pending.remove(index)?;
            fork.held_bytes -= frame.text.len();
            frame
                .observation
                .subagent_lifecycle
                .as_mut()?
                .parent_task_id = Some(parent.to_owned());
            return Some(frame);
        }
        if fork.parents.len() < MAX_HELPERS {
            fork.parents
                .entry(id.to_owned())
                .or_insert_with(|| (parent.to_owned(), call.to_owned()));
        }
        None
    }

    /// Buffer only checked conversation entries during a command. The evidence
    /// cannot create a helper. Registration decides whether to consume it.
    pub(crate) fn hold_fork_entry(
        &mut self,
        id: &str,
        text: &str,
        link: Option<(Uuid, Uuid, &str)>,
    ) {
        let Some(fork) = self.command_fork.as_mut() else {
            return;
        };
        if fork.input.is_none()
            || fork.helpers.contains_key(id)
            || id.len() > 256
            || self
                .helper_tasks
                .get(id)
                .is_some_and(|task| task.registered.is_some())
        {
            return;
        }
        // A pending compaction needs only attachment ancestry. Never retain the payload.
        let attachment;
        let text = if let Some((uuid, parent, session)) = link {
            if !fork.early.contains_key(id) {
                return;
            }
            attachment = serde_json::json!({
                "type":"attachment","uuid":uuid,"parentUuid":parent,"agentId":id,"sessionId":session
            })
            .to_string();
            &attachment
        } else {
            text
        };
        if fork.early_bytes + text.len() <= 4 * 1024 * 1024
            && (fork.early.len() < 16 || fork.early.contains_key(id))
        {
            let entries = fork.early.entry(id.to_owned()).or_default();
            if entries.len() < 128 {
                entries.push(text.to_owned());
                fork.early_bytes += text.len();
                return;
            }
        }
        if !fork.reported_full {
            tracing::warn!("pending transcript limit reached, some early activity may be missing");
            fork.reported_full = true;
        }
    }

    /// Preserve the order between the two queues when an early tool result
    /// already has a mirrored opening, or a native opening a mirrored result.
    pub(super) fn earlier_mirrors(&self, id: &str) -> usize {
        self.command_fork
            .as_ref()
            .and_then(|fork| fork.early.get(id))
            .map_or(0, Vec::len)
    }

    /// Give a new, verified helper its early rows once. A replay or a resumed
    /// helper cannot inherit an earlier invocation's unassigned entries.
    pub(crate) fn take_fork_entries(&mut self, id: &str) -> Vec<String> {
        let Some(fork) = self.command_fork.as_mut() else {
            return Vec::new();
        };
        let Some(rows) = fork.early.remove(id) else {
            return Vec::new();
        };
        fork.early_bytes -= rows.iter().map(String::len).sum::<usize>();
        if self.owns_fork_helper(id) {
            rows
        } else {
            Vec::new()
        }
    }

    /// Drain outstanding starts before a dependent frame or control request.
    pub(crate) fn take_fork_start(&mut self) -> Option<ClaudeStreamFrame> {
        let fork = self.command_fork.as_mut()?;
        let frame = fork.pending.pop_front()?;
        fork.held_bytes -= frame.text.len();
        Some(frame)
    }

    /// A wake outside the command has no matching command result. Its final
    /// transcript batch can still follow the native notification.
    pub(crate) fn take_woken_end(&mut self, id: Option<&str>) -> Option<ClaudeForkEnd> {
        let fork = self.command_fork.as_mut()?;
        if fork.input.is_none() {
            fork.take_end(id)
        } else {
            None
        }
    }

    /// Match interleaved launches by the native task and call identities. A
    /// deferred notification revokes controls before the final transcript rows.
    pub(crate) fn defer_fork_frame(
        &mut self,
        mut frame: ClaudeStreamFrame,
        session: &str,
    ) -> Option<ClaudeStreamFrame> {
        if let Some(start) = &mut frame.observation.subagent_lifecycle
            && start.signal == ClaudeSubagentSignal::SubagentStart
            && let Some((parent, call)) = self
                .command_fork
                .as_mut()
                .and_then(|fork| fork.parents.remove(&start.subagent_id))
            && start.parent_task_id.is_none()
            && start.parent_tool_use_id.as_ref() == Some(&call)
            && self.can_launch_in_fork(&parent)
        {
            start.parent_task_id = Some(parent);
        }
        let observation = &frame.observation;
        if let Some(signal) = &observation.subagent_lifecycle
            && signal.signal == ClaudeSubagentSignal::SubagentStart
            && signal.is_declared_helper
            && signal.parent_task_id.is_none()
            && signal.parent_tool_use_id.is_some()
            && observation.subagent_id.is_none()
            && matches!(
                observation.helper_task_runs,
                Some(ClaudeHelperTaskRuns::Event { run_id: None, .. })
            )
            && self
                .helper_tasks
                .get(&signal.subagent_id)
                .is_none_or(|task| task.registered.is_none())
            && self.command_fork.as_ref().is_some_and(|fork| {
                fork.helpers.len() < MAX_HELPERS
                    && fork.helpers.keys().any(|id| self.can_launch_in_fork(id))
            })
            && serde_json::from_str::<Start>(&frame.text)
                .is_ok_and(|task| task.session_id == session && task.parent_task_id.is_none())
            && let Some(fork) = &mut self.command_fork
            && fork.pending.len() < MAX_HELPERS
            && fork.held_bytes + frame.text.len() <= CLAUDE_OUTPUT_LINE_MAX_BYTES
        {
            fork.held_bytes += frame.text.len();
            fork.pending.push_back(frame);
            return None;
        }
        if let Some(signal) = &observation.subagent_lifecycle
            && signal.signal == ClaudeSubagentSignal::SubagentStop
            && let Some(ClaudeHelperTaskRuns::Event {
                task_id,
                run_id,
                call_id,
                ..
            }) = &observation.helper_task_runs
            && self.owns_fork_helper(task_id)
            && let Some(task) = self.helper_tasks.get_mut(task_id)
            && let Some(start) = &mut task.registered
            && start.matches_event(run_id.as_deref(), call_id.as_deref())
            && start.run == task.latest
            && let Some(fork) = &mut self.command_fork
        {
            if start.wait == ClaudeHelperWait::Replay {
                // Prefer the richer notification to an inferred removal. A duplicate
                // notification cannot replace an already accepted terminal outcome.
                if !fork
                    .notifications
                    .iter()
                    .any(|end| matches!(end, ClaudeForkEnd::Removed(id, _) if id==task_id))
                {
                    return None;
                }
                fork.take_end(Some(task_id));
            }
            if fork.input.is_none()
                && (start.final_text
                    || !serde_json::from_str::<Notification>(&frame.text)
                        .is_ok_and(|notice| notice.status == "completed"))
            {
                return Some(frame);
            }
            if fork.held_bytes + frame.text.len() <= CLAUDE_OUTPUT_LINE_MAX_BYTES {
                start.wait = ClaudeHelperWait::Replay;
                fork.held_bytes += frame.text.len();
                fork.notifications
                    .push(ClaudeForkEnd::Notification(Box::new(frame)));
                return None;
            }
        }
        Some(frame)
    }

    /// A mirror supplies historical message data only, never callback or control authority.
    pub(crate) fn read_mirror_frame(
        id: &str,
        text: &str,
        parsed: ClaudeStreamFrameRead,
    ) -> Option<ClaudeStreamFrame> {
        let mut observation = parsed.into_observation();
        if !matches!(observation.frame_kind.as_str(), "assistant" | "user")
            || observation.subagent_id.is_some()
            || (observation.frame_kind == "assistant" && observation.request_id.is_none())
        {
            return None;
        }
        observation.subagent_id = Some(id.to_owned());
        let mut frame = ClaudeStreamFrame {
            text: text.to_owned(),
            observation,
            callback: None,
        };
        frame.restrict_to_history(ClaudeFrameSource::Mirror);
        Some(frame)
    }

    /// UUID identifies content, response ID identifies accounting, and the first
    /// forwarded copy owns the live tool observations regardless of arrival order.
    pub(crate) fn accepts_fork_row(
        &mut self,
        session: &str,
        frame: &mut ClaudeStreamFrame,
    ) -> bool {
        let observation = &mut frame.observation;
        let native = observation.source.is_native();
        if !matches!(observation.frame_kind.as_str(), "assistant" | "user")
            || self.command_fork.is_none()
        {
            return native;
        }
        if observation.unresolved_parent
            && let Some(call) = observation.subagent_id.as_deref()
            && let Some(agent) = self
                .helper_started_by(call)
                .or_else(|| self.fork_started_by(call))
        {
            observation.subagent_id = Some(agent.to_owned());
            observation.unresolved_parent = false;
        }
        let Some(id) = &observation.subagent_id else {
            return native;
        };
        if observation.unresolved_parent
            || !self
                .command_fork
                .as_ref()
                .is_some_and(|fork| fork.helpers.contains_key(id))
        {
            return native;
        }
        if native && observation.provider_session_id.as_deref() != Some(session) {
            return false;
        }
        let Some(uuid) = observation.uuid else {
            return native;
        };
        let owns = self.owns_fork_helper(id);
        let Some(fork) = &mut self.command_fork else {
            return false;
        };
        if !owns {
            return native && !fork.rows.contains_key(&uuid);
        }
        let Some(invocation) = fork.helpers.get(id) else {
            return false;
        };
        let request = observation.request_id;
        let Some(original) = fork.rows.get_mut(&uuid) else {
            if fork.rows.len() >= MAX_ROWS {
                if !fork.reported_full {
                    fork.reported_full = true;
                    tracing::warn!(
                        "transcript replay index full, additional activity requires native forwarding"
                    );
                }
                return native;
            }
            fork.rows.insert(
                uuid,
                ForkRow {
                    invocation: Arc::clone(invocation),
                    request,
                    forwarded: native,
                },
            );
            return true;
        };
        if !Arc::ptr_eq(&original.invocation, invocation) || original.request != request {
            return false;
        }
        if native && !original.forwarded {
            original.forwarded = true;
            observation.source = ClaudeFrameSource::NativeReplay;
            return true;
        }
        if native && observation.message_usage.is_none() {
            return false;
        }
        frame.restrict_to_history(ClaudeFrameSource::UsageOnly);
        true
    }
}

impl ClaudeStreamFrame {
    fn restrict_to_history(&mut self, source: ClaudeFrameSource) {
        let observation = &mut self.observation;
        observation.source = source;
        observation.message_call_ids.clear();
        observation.answered_call_ids.clear();
        observation.completed_helper_id = None;
        observation.helper_counts = None;
        self.callback = None;
    }
}
