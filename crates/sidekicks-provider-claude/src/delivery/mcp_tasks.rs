//! A tool server's call Claude Code runs in the background: its result in the turn is a stand-in,
//! so the call stays open, on the run that started it, until the task's notification closes it
//! with Claude Code's summary and the files the call returned by reference. A call that ends
//! failed or stopped is kept settled until the process ends, so a later ending of its task still
//! closes it again. Such a task is no running command.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use lru::LruCache;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::lenient_json::{LenientElement, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::held_tool_calls::HeldToolCall;

use crate::delivery::commands::{CLAUDE_TOOL_SERVER_TASK_TYPE, ClaudeTaskFrame};
use crate::delivery::mcp_tasks::restored_calls::ClaudeRestoredCalls;
use crate::delivery::messages::{ClaudeOpenToolCall, ClaudeToolCallOutcome};
use crate::run::routes::ClaudeBoundRun;

pub(crate) mod restore;
pub(crate) mod restored_calls;

/// The most files a finished call names, as Claude Code caps them.
const CLAUDE_RESOURCE_LINKS_MAX: usize = 50;

/// The most bytes the files' lines take, as Claude Code caps the links' serialized size.
const CLAUDE_RESOURCE_LINKS_MAX_BYTES: usize = 64 * 1024;

/// The most settled calls a session keeps for a later ending; past it the oldest is forgotten.
const CLAUDE_SETTLED_CALLS_MAX: NonZeroUsize = NonZeroUsize::new(1024).expect("1024 is not zero");

// One file a finished call returned by reference.
#[derive(Deserialize)]
struct ClaudeResourceLink {
    #[serde(default, deserialize_with = "read_lenient")]
    uri: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
}

lenient_object!(ClaudeResourceLink);

/// The held calls a process's end takes, each by its task: those still running, and those whose
/// task ended while an undo's stop of it waited, with their own ending.
pub(crate) struct ClaudeTakenHeldCalls {
    /// The calls still running.
    pub(crate) running: Vec<(String, ClaudeHeldCall)>,
    /// The calls whose task ended while its stop waited.
    pub(crate) ended: Vec<ClaudeHeldCallEnd>,
}

/// How a held call closes: its opening, which names its run, how it ended, and its body.
pub(crate) struct ClaudeHeldCallEnd {
    /// The provider's task id, even when the notification omitted the call id.
    pub(crate) task_id: String,
    /// The call.
    pub(crate) tool_use_id: String,
    /// Its opening, on the run that started it.
    pub(crate) opened: ClaudeOpenToolCall,
    /// How it ended.
    pub(crate) outcome: ClaudeToolCallOutcome,
    /// Claude Code's summary, then a line per file the call returned; none for a stopped call,
    /// whose summary is only the task's name.
    pub(crate) text: Option<String>,
    /// A saved ending kept for tracing. Live notifications are traced on arrival, even
    /// when an undo has deferred the close.
    pub(crate) notification: Option<Box<RawValue>>,
}

/// One held or settled call, kept by its task, with the newest task run a frame of it named.
pub(crate) struct ClaudeHeldCall {
    /// The call.
    pub(crate) tool_use_id: String,
    /// Its opening, on the run that started it.
    pub(crate) opened: ClaudeOpenToolCall,
    owner: CallOwner,
    evidence: ClaudeCallEvidence,
    backgrounded: bool,
}

/// Evidence belongs to one task in one process. A later run can be a different
/// tool call, so even contradictory frames advance the high point.
#[derive(Default)]
pub(crate) struct ClaudeCallEvidence {
    latest: ClaudeTaskRun,
    identity: CallIdentity,
    // Only a native terminal notification closes this number. Inferred settlements can
    // still receive their first notification for the same run.
    notified: bool,
}

#[derive(Default, PartialEq, Eq)]
enum CallIdentity {
    #[default]
    Matched,
    AwaitingTool,
    Conflict,
}

impl ClaudeCallEvidence {
    /// Whether the original call still owns the task id.
    pub(crate) fn matches(&self) -> bool {
        self.identity == CallIdentity::Matched
    }

    /// Compare before applying identity evidence. Missing tool ids are normal on
    /// a list but cannot resolve a conflicting start, even on a newer run.
    pub(crate) fn observe(&mut self, run: Option<&str>, agrees: bool, names_call: bool) -> bool {
        if let Some(id) = run {
            match self.latest.observe(id) {
                Ordering::Less => return false,
                Ordering::Equal if self.notified && agrees => return false,
                Ordering::Equal => {}
                Ordering::Greater => {
                    self.notified = false;
                    if self.identity == CallIdentity::Conflict {
                        self.identity = CallIdentity::AwaitingTool;
                    }
                }
            }
        }
        if !agrees {
            self.identity = CallIdentity::Conflict;
        } else if names_call && self.identity == CallIdentity::AwaitingTool {
            self.identity = CallIdentity::Matched;
        }
        self.matches()
    }
}

impl ClaudeHeldCall {
    fn observe(&mut self, frame: &ClaudeTaskFrame) -> bool {
        self.evidence.observe(
            frame.run_id(),
            frame.matches_mcp_call(&self.tool_use_id)
                && self.owner.accepts_parent(frame.parent_task_id()),
            frame.tool_use_id().is_some(),
        )
    }
}

// Only live frames prove which thread spoke. A restored call is already backgrounded,
// with its task, call and run pinned by the stored row.
enum CallOwner {
    Lead,
    Helper(String),
    Restored,
}

impl CallOwner {
    fn is_caller(&self, helper_id: Option<&str>) -> bool {
        match self {
            Self::Lead => helper_id.is_none(),
            Self::Helper(id) => helper_id == Some(id.as_str()),
            Self::Restored => false,
        }
    }

    fn accepts_parent(&self, parent: Option<&str>) -> bool {
        parent.is_none() || matches!(self, Self::Restored) || self.is_caller(parent)
    }
}

// A call whose task an undo is stopping, until the stop answers: still running, from the held or
// the settled calls, or ended meanwhile as its task's notification ended it.
enum ClaudeStoppingCall {
    Running {
        call: ClaudeHeldCall,
        is_settled: bool,
    },
    Ended {
        end: ClaudeHeldCallEnd,
        is_settled: bool,
    },
}

/// What became of a call whose task an undo stopped, once the stop answered.
pub(crate) enum ClaudeStopOutcome {
    /// The call closes with this end: Claude Code took the stop, or the task ended meanwhile.
    Ended(ClaudeHeldCallEnd),
    /// The stop was not taken and the task still runs, so the call is held again for its ending.
    HeldAgain,
    /// The stream began no stop of the task: it neither held nor kept the call.
    NotBegun,
}

/// One session's tool-server calls running in the background, held open until their tasks end,
/// the calls settled failed or stopped, kept until the process ends, and the calls whose tasks an
/// undo is stopping.
pub(crate) struct ClaudeToolServerTasks {
    held: HashMap<String, ClaudeHeldCall>,
    settled: LruCache<String, ClaudeHeldCall>,
    stopping: HashMap<String, ClaudeStoppingCall>,
}

/// A message can repeat or answer only the openings held for its own thread.
pub(crate) struct ClaudeHeldCalls<'a> {
    held: &'a mut HashMap<String, ClaudeHeldCall>,
    pub(super) helper_id: Option<&'a str>,
}

impl ClaudeToolServerTasks {
    /// A non-MCP start can displace an existing MCP task before the next list.
    pub(super) fn check_stop_target(&mut self, frame: &ClaudeTaskFrame) {
        if frame
            .task_type()
            .is_some_and(|kind| kind != CLAUDE_TOOL_SERVER_TASK_TYPE)
            && let Some(call) = frame.task_id().and_then(|task| self.task_mut(task))
        {
            call.observe(frame);
        }
    }

    /// Restrict message and callback lookups to the lead or one named helper.
    pub(super) fn for_agent<'a>(&'a mut self, helper_id: Option<&'a str>) -> ClaudeHeldCalls<'a> {
        ClaudeHeldCalls {
            held: &mut self.held,
            helper_id,
        }
    }

    /// A task keeps its owner through settlement or a pending stop.
    pub(super) fn knows_task(&self, task_id: &str) -> bool {
        self.held.contains_key(task_id)
            || self.settled.contains(task_id)
            || self.stopping.contains_key(task_id)
    }

    /// A second live task with the same id in this run makes progress ambiguous.
    pub(super) fn holds_other_call(&self, run_id: RunId, id: &str, task_id: Option<&str>) -> bool {
        let same_key =
            |call: &ClaudeHeldCall| call.tool_use_id == id && call.opened.run().run_id == run_id;
        self.held.iter().any(|(task, call)| {
            Some(task.as_str()) != task_id && same_key(call)
        }) || self.stopping.values().any(|stopping| {
            matches!(stopping, ClaudeStoppingCall::Running { call, .. } if same_key(call))
        })
    }

    fn task_mut(&mut self, task_id: &str) -> Option<&mut ClaudeHeldCall> {
        if let Some(stopping) = self.stopping.get_mut(task_id) {
            return match stopping {
                ClaudeStoppingCall::Running { call, .. } => Some(call),
                ClaudeStoppingCall::Ended { .. } => None,
            };
        }
        self.held
            .get_mut(task_id)
            .or_else(|| self.settled.peek_mut(task_id))
    }

    fn observe_task_run(&mut self, frame: &ClaudeTaskFrame) -> bool {
        frame
            .task_id()
            .and_then(|task| self.task_mut(task))
            .is_some_and(|call| call.observe(frame))
    }

    /// Holds the call a tool server's task `frame` starts, moving its opening out of
    /// `open_tool_calls`; a call not open is not held. A task already held takes the frame's newer
    /// run, and a settled one is held again; a frame of an earlier task run, or of any other task,
    /// is left.
    pub(crate) fn observe_start(
        &mut self,
        frame: &ClaudeTaskFrame,
        open_tool_calls: &mut HashMap<String, ClaudeOpenToolCall>,
        helper_id: Option<&str>,
    ) -> bool {
        if frame
            .task_type()
            .is_some_and(|kind| kind != CLAUDE_TOOL_SERVER_TASK_TYPE)
        {
            return false;
        }
        let Some(task_id) = frame.task_id() else {
            return false;
        };
        let call = if self.knows_task(task_id) {
            if !self.observe_task_run(frame) {
                return false;
            }
            let Some(settled) = self.settled.pop(task_id) else {
                return true;
            };
            settled
        } else {
            let Some(tool_use_id) = frame.tool_use_id() else {
                return false;
            };
            if !open_tool_calls
                .get(tool_use_id)
                .is_some_and(ClaudeOpenToolCall::is_mcp)
            {
                return false;
            }
            let Some(opened) = open_tool_calls.remove(tool_use_id) else {
                return false;
            };
            ClaudeHeldCall {
                tool_use_id: tool_use_id.to_owned(),
                opened,
                owner: helper_id.map_or(CallOwner::Lead, |id| CallOwner::Helper(id.to_owned())),
                evidence: ClaudeCallEvidence {
                    latest: ClaudeTaskRun::new(frame.run_id()),
                    ..Default::default()
                },
                backgrounded: false,
            }
        };
        self.held.insert(task_id.to_owned(), call);
        true
    }

    /// How many calls are held open.
    pub(crate) fn held_count(&self) -> usize {
        self.held.len()
    }
}

impl<'a> ClaudeHeldCalls<'a> {
    /// A stand-in cannot close its background task.
    pub(super) fn holds_call(&self, tool_use_id: &str) -> bool {
        self.held
            .values()
            .any(|call| call.tool_use_id == tool_use_id && call.owner.is_caller(self.helper_id))
    }

    /// A stand-in can arrive on a later turn. Only a reused id needs a unique match
    /// on the opening run and binding.
    pub(crate) fn take_stand_in(
        self,
        tool_use_id: &str,
        run: &ClaudeBoundRun,
    ) -> Option<(&'a str, &'a mut ClaudeOpenToolCall)> {
        let mut candidates = self.held.iter_mut().filter(|(_, held)| {
            held.tool_use_id == tool_use_id && held.owner.is_caller(self.helper_id)
        });
        let first = candidates.next()?;
        let (task_id, held) = if let Some(second) = candidates.next() {
            let mut exact = [first, second]
                .into_iter()
                .chain(candidates)
                .filter(|(_, held)| held.opened.run() == run);
            let only = exact.next()?;
            if exact.next().is_some() {
                return None;
            }
            only
        } else {
            first
        };
        if held.backgrounded {
            return None;
        }
        held.backgrounded = true;
        Some((task_id.as_str(), &mut held.opened))
    }

    /// A replay of the original assistant message still belongs to its opening.
    /// Hook metadata has no such message and requires the exact run and binding.
    pub(super) fn held_call_mut(
        &mut self,
        tool_use_id: &str,
        run: &ClaudeBoundRun,
        message_id: Option<&str>,
    ) -> Option<&mut ClaudeOpenToolCall> {
        let mut calls = self.held.values_mut().filter(|held| {
            held.tool_use_id == tool_use_id
                && (held.owner.is_caller(self.helper_id)
                    || (matches!(held.owner, CallOwner::Restored) && held.opened.run() == run))
                && match (message_id, held.opened.message_id.as_ref()) {
                    (Some(id), Some(original)) => id == original.as_str(),
                    _ => held.opened.run() == run,
                }
        });
        let only = calls.next()?;
        calls.next().is_none().then_some(&mut only.opened)
    }
}

impl ClaudeToolServerTasks {
    /// Takes every held call out, each by its task, as the process ends with them still running,
    /// with each call an undo's stop of its task left open: first those that still run, then those
    /// whose task ended while the stop waited, with their own ending; the settled calls are left.
    pub(crate) fn take_held(&mut self) -> ClaudeTakenHeldCalls {
        let mut running: Vec<(String, ClaudeHeldCall)> = self.held.drain().collect();
        let mut ended = Vec::new();
        for (task_id, stopping) in self.stopping.drain() {
            match stopping {
                ClaudeStoppingCall::Running {
                    call,
                    is_settled: false,
                } => running.push((task_id, call)),
                ClaudeStoppingCall::Ended {
                    end,
                    is_settled: false,
                } => ended.push(end),
                // A settled call's close is already in the log.
                ClaudeStoppingCall::Running {
                    is_settled: true, ..
                }
                | ClaudeStoppingCall::Ended {
                    is_settled: true, ..
                } => {}
            }
        }
        ClaudeTakenHeldCalls { running, ended }
    }

    /// Reserve only the saved call on its original run. Keep a task ending that
    /// arrives while an undo waits for this stop's answer.
    pub(crate) fn begin_stop(&mut self, saved: &HeldToolCall) -> bool {
        let task_id = saved.task_id.as_str();
        let Some(current) = self
            .held
            .get(task_id)
            .or_else(|| self.settled.peek(task_id))
        else {
            return false;
        };
        if current.tool_use_id != saved.tool_call_id.as_str()
            || current.opened.run().run_id != saved.run_id
            || !current.evidence.matches()
            || self.stopping.contains_key(task_id)
        {
            return false;
        }
        let (call, is_settled) = match self.held.remove(task_id) {
            Some(call) => (call, false),
            None => match self.settled.pop(task_id) {
                Some(call) => (call, true),
                None => return false,
            },
        };
        self.stopping.insert(
            task_id.to_owned(),
            ClaudeStoppingCall::Running { call, is_settled },
        );
        true
    }

    /// Ends the stop of task `task_id` that `begin_stop` began, `is_stopped` saying whether Claude
    /// Code took it: the call ends stopped with no body when it did, as its task's ending ended it
    /// when that came first, and is held or kept settled again otherwise, so a later ending of its
    /// task still closes it.
    pub(crate) fn finish_stop(&mut self, task_id: &str, is_stopped: bool) -> ClaudeStopOutcome {
        match self.stopping.remove(task_id) {
            None => ClaudeStopOutcome::NotBegun,
            Some(ClaudeStoppingCall::Ended { end, .. }) => ClaudeStopOutcome::Ended(end),
            Some(ClaudeStoppingCall::Running { call, .. }) if is_stopped => {
                ClaudeStopOutcome::Ended(ClaudeHeldCallEnd {
                    task_id: task_id.to_owned(),
                    tool_use_id: call.tool_use_id,
                    opened: call.opened,
                    outcome: ClaudeToolCallOutcome::Failed {
                        end_cause: Some(ToolCallEndCause::Stopped),
                    },
                    text: None,
                    notification: None,
                })
            }
            Some(ClaudeStoppingCall::Running { call, is_settled }) => {
                if is_settled {
                    self.settled.push(task_id.to_owned(), call);
                } else {
                    self.held.insert(task_id.to_owned(), call);
                }
                ClaudeStopOutcome::HeldAgain
            }
        }
    }

    /// Recheck a live close or a reserved undo at the first byte of its stop.
    pub(crate) fn owns_stop(&self, task: &str, tool: &str, reserved: bool) -> bool {
        let held = if reserved {
            match self.stopping.get(task) {
                Some(ClaudeStoppingCall::Running { call, .. }) => Some(call),
                _ => None,
            }
        } else {
            self.held.get(task)
        };
        held.is_some_and(|call| call.tool_use_id == tool && call.evidence.matches())
    }

    /// Each held call whose task id still selects the original call.
    pub(crate) fn stop_targets(&self) -> impl Iterator<Item = (&str, &str)> {
        self.held
            .iter()
            .filter(|(_, held)| held.evidence.matches())
            .map(|(task_id, held)| (task_id.as_str(), held.tool_use_id.as_str()))
    }

    /// Whether the call the tool server's task `task_id` runs is held open.
    pub(crate) fn holds_task(&self, task_id: &str) -> bool {
        self.held.contains_key(task_id)
    }

    /// The end of the held or settled call whose task the notification `frame` ends: `completed`
    /// with the summary and the files, `stopped` failed with no body, and any other status
    /// failed with the summary and the files. A completed call is released; a failed or stopped
    /// one is settled. `None` for a frame of an earlier task run, or of any other task, and for a
    /// call whose task an undo is stopping. The latter keeps the end for the stop's answer,
    /// but the original notification can take the trace immediately in either case.
    pub(crate) fn release(
        &mut self,
        frame: &ClaudeTaskFrame,
        on_notification: impl FnOnce(&mut ClaudeHeldCall),
    ) -> Option<ClaudeHeldCallEnd> {
        if !self.observe_task_run(frame) {
            return None;
        }
        let task_id = frame.task_id()?;
        let (mut call, pending_stop) = match self.stopping.remove(task_id) {
            Some(ClaudeStoppingCall::Running { call, is_settled }) => (call, Some(is_settled)),
            None => (
                self.held
                    .remove(task_id)
                    .or_else(|| self.settled.pop(task_id))?,
                None,
            ),
            Some(ended @ ClaudeStoppingCall::Ended { .. }) => {
                self.stopping.insert(task_id.to_owned(), ended);
                return None;
            }
        };
        on_notification(&mut call);
        let (outcome, text) = read_end_outcome(frame);
        if pending_stop.is_none() && outcome != ClaudeToolCallOutcome::Completed {
            if frame.run_id().is_some() && matches!(frame.status(), Some("failed" | "stopped")) {
                call.evidence.notified = true;
            }
            return Some(self.settle(task_id.to_owned(), call, outcome, text));
        }
        let end = ClaudeHeldCallEnd {
            task_id: task_id.to_owned(),
            tool_use_id: call.tool_use_id,
            opened: call.opened,
            outcome,
            text,
            notification: None,
        };
        if let Some(is_settled) = pending_stop {
            self.stopping.insert(
                task_id.to_owned(),
                ClaudeStoppingCall::Ended { end, is_settled },
            );
            return None;
        }
        Some(end)
    }

    /// A full list proves which restored calls are live. Missing calls on the first list
    /// ended with the old process. Later omissions settle as stopped.
    pub(crate) fn settle_unlisted(
        &mut self,
        frame: &ClaudeTaskFrame,
        restored: &mut ClaudeRestoredCalls,
    ) -> Vec<ClaudeHeldCallEnd> {
        let Some(listed) = frame.listed_task_ids() else {
            return Vec::new();
        };
        let listed: HashSet<&str> = listed.collect();
        let unrestored = restored.take_unlisted(&listed);
        let mut ends = self.end_unrestored(unrestored.iter().map(String::as_str));
        for (task_id, entry) in frame.listed_entries() {
            let Some(call) = self.task_mut(task_id) else {
                continue;
            };
            call.evidence.observe(
                entry.run_id(),
                entry.matches_mcp_call(&call.tool_use_id)
                    && call.owner.accepts_parent(entry.parent_task_id()),
                entry.names_call(),
            );
        }
        for task_id in &listed {
            if self
                .held
                .get(*task_id)
                .is_some_and(|call| call.evidence.matches())
            {
                restored.confirm(task_id);
            }
        }
        let unlisted: Vec<String> = self
            .held
            .keys()
            .filter(|task_id| {
                !listed.contains(task_id.as_str()) && !restored.is_awaiting(task_id.as_str())
            })
            .cloned()
            .collect();
        ends.extend(unlisted.into_iter().filter_map(|task_id| {
            let call = self.held.remove(&task_id)?;
            let outcome = ClaudeToolCallOutcome::Failed {
                end_cause: Some(ToolCallEndCause::Stopped),
            };
            Some(self.settle(task_id, call, outcome, None))
        }));
        ends
    }

    /// Matching activity confirms a restored task even before its start or first summary.
    pub(super) fn observe_update(
        &mut self,
        frame: &ClaudeTaskFrame,
        restored: &mut ClaudeRestoredCalls,
    ) -> Option<(RunId, String, String)> {
        if !self.observe_task_run(frame) {
            return None;
        }
        let task_id = frame.task_id()?;
        let held = self.held.get(task_id)?;
        restored.confirm(task_id);
        let summary = frame.summary()?;
        let run_id = held.opened.run().run_id;
        if self.holds_other_call(run_id, &held.tool_use_id, Some(task_id)) {
            return None;
        }
        Some((run_id, held.tool_use_id.clone(), summary.to_owned()))
    }

    /// Forgets every held, settled and stopping call: the session's process is gone.
    pub(crate) fn forget(&mut self) {
        self.held.clear();
        self.settled.clear();
        self.stopping.clear();
    }

    // Keeps `call` settled under its task, the oldest settled call forgotten past the cap, and
    // answers its end, which takes the call's arguments, so a later ending traces it no more.
    fn settle(
        &mut self,
        task_id: String,
        call: ClaudeHeldCall,
        outcome: ClaudeToolCallOutcome,
        text: Option<String>,
    ) -> ClaudeHeldCallEnd {
        let settled = ClaudeHeldCall {
            tool_use_id: call.tool_use_id.clone(),
            opened: call.opened.without_arguments(),
            owner: call.owner,
            evidence: call.evidence,
            backgrounded: call.backgrounded,
        };
        self.settled.push(task_id.clone(), settled);
        ClaudeHeldCallEnd {
            task_id,
            tool_use_id: call.tool_use_id,
            opened: call.opened,
            outcome,
            text,
            notification: None,
        }
    }
}

/// The newest numbered run of one native task. Only runs of the same task are ordered.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ClaudeTaskRun(Option<String>);

impl ClaudeTaskRun {
    /// The run reported on the task's first observed start, if numbered.
    pub(crate) fn new(run_id: Option<&str>) -> Self {
        Self(run_id.map(str::to_owned))
    }

    /// Whether any frame for this run carried its id.
    pub(crate) fn is_numbered(&self) -> bool {
        self.0.is_some()
    }

    /// Whether this is the precise numbered invocation an event identifies.
    pub(crate) fn matches(&self, run_id: &str) -> bool {
        self.0.as_deref() == Some(run_id)
    }

    /// Order one numbered report against the previous high point, if any, and keep the newest.
    pub(crate) fn observe(&mut self, run_id: &str) -> Ordering {
        let order = self
            .0
            .as_deref()
            .map_or(Ordering::Greater, |previous| run_id.cmp(previous));
        if order.is_gt() {
            self.0 = Some(run_id.to_owned());
        }
        order
    }
}

impl Default for ClaudeToolServerTasks {
    fn default() -> Self {
        Self {
            held: HashMap::new(),
            settled: LruCache::new(CLAUDE_SETTLED_CALLS_MAX),
            stopping: HashMap::new(),
        }
    }
}

// How the notification `frame` ends its task's call, and the call's body: `completed` with the
// summary and the files, `stopped` failed with no body, any other status failed with the summary
// and the files.
fn read_end_outcome(frame: &ClaudeTaskFrame) -> (ClaudeToolCallOutcome, Option<String>) {
    match frame.status() {
        Some("completed") => (ClaudeToolCallOutcome::Completed, Some(end_text(frame))),
        Some("stopped") => (
            ClaudeToolCallOutcome::Failed {
                end_cause: Some(ToolCallEndCause::Stopped),
            },
            None,
        ),
        Some(_) | None => (
            ClaudeToolCallOutcome::Failed { end_cause: None },
            Some(end_text(frame)),
        ),
    }
}

// A finished task's body: Claude Code's summary, then a line per file the call returned.
fn end_text(frame: &ClaudeTaskFrame) -> String {
    let mut text = frame.summary().unwrap_or_default().to_owned();
    for line in resource_link_lines(frame.resource_links()) {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

// A line per file a finished call returned, within Claude Code's caps on their count and size.
fn resource_link_lines(links: Option<&RawValue>) -> Vec<String> {
    let Some(links) = links else {
        return Vec::new();
    };
    let Ok(links) = serde_json::from_str::<Vec<LenientElement<ClaudeResourceLink>>>(links.get())
    else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut bytes = 0;
    for link in links
        .into_iter()
        .filter_map(|link| link.0)
        .take(CLAUDE_RESOURCE_LINKS_MAX)
    {
        let Some(uri) = link.uri.filter(|uri| !uri.is_empty()) else {
            continue;
        };
        let line = match link.name.filter(|name| !name.is_empty()) {
            Some(name) => format!("- {name}: {uri}"),
            None => format!("- {uri}"),
        };
        bytes += line.len();
        if bytes > CLAUDE_RESOURCE_LINKS_MAX_BYTES {
            break;
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests;
