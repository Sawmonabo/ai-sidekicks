//! The tool calls a session's helpers start, which carry no row of the session's: each call's
//! tool name and arguments kept until its result, for its trace. A tool server's call Claude Code
//! runs in the background is held by its task until the task's notification, so its stand-in
//! result closes nothing. A helper's calls still awaiting a result are dropped when it ends, and a
//! held call when Claude Code's list of background tasks leaves its task out.

use std::collections::{HashMap, HashSet};

use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::tool_call_arguments::{KeptToolCallArguments, ToolCallArgumentStore};

use super::{ClaudeKeptTrace, ClaudeMessageFrame, call_origin, read_raw_value, take_raw_value};
use crate::delivery::commands::{CLAUDE_TOOL_SERVER_TASK_TYPE, ClaudeTaskFrame};
use crate::delivery::mcp_tasks::ClaudeTaskRun;

/// One call a helper started: the helper, the call, its tool's name and its arguments as Claude
/// Code sent them.
pub(crate) struct ClaudeHelperToolCall {
    helper_id: String,
    call_id: String,
    tool_name: String,
    arguments: KeptToolCallArguments,
    task_run: ClaudeTaskRun,
}

impl ClaudeHelperToolCall {
    fn accepts(&mut self, frame: &ClaudeTaskFrame) -> bool {
        frame.parent_task_id().is_none_or(|id| id == self.helper_id)
            && frame.tool_use_id().is_none_or(|id| id == self.call_id)
            && self.task_run.accept(frame.run_id())
    }

    /// The call's `tool_use_id`.
    pub(crate) fn call_id(&self) -> &str {
        &self.call_id
    }

    /// The call's trace on `session_id`, with `result` as its result body.
    pub(crate) fn into_trace(
        self,
        session_id: SessionId,
        result: Box<RawValue>,
    ) -> ClaudeKeptTrace {
        ClaudeKeptTrace {
            session_id,
            call_id: self.call_id,
            tool_name: self.tool_name,
            arguments: self.arguments,
            result,
        }
    }
}

/// The tool calls the session's helpers started and have not answered, by `tool_use_id`, and the
/// tool servers' background calls they hold, by task id.
#[derive(Default)]
pub(crate) struct ClaudeHelperToolCalls {
    open: HashMap<String, HashMap<String, ClaudeHelperToolCall>>,
    held: HashMap<String, ClaudeHelperToolCall>,
}

impl ClaudeHelperToolCalls {
    /// A task start without a parent cannot claim a call also open or held by a helper.
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.open.values().any(|calls| calls.contains_key(id)) || self.holds(id)
    }

    /// A stand-in result can close the live opening while the helper's task still holds it.
    pub(crate) fn holds(&self, id: &str) -> bool {
        self.held.values().any(|call| call.call_id == id)
    }

    /// A helper's task keeps its owner across retries even when a later frame omits the parent.
    pub(crate) fn observe_task_run(&mut self, frame: &ClaudeTaskFrame) -> bool {
        let Some(call) = frame.task_id().and_then(|task| self.held.get_mut(task)) else {
            return false;
        };
        call.accepts(frame);
        true
    }

    /// Keeps each call the helper `helper_id`'s `assistant` frame starts, its arguments moved off
    /// the frame into `arguments`.
    pub(crate) fn observe_calls(
        &mut self,
        frame: &mut ClaudeMessageFrame,
        arguments: &ToolCallArgumentStore,
        helper_id: &str,
    ) {
        for block in frame.blocks_mut() {
            if call_origin(block).is_none() {
                continue;
            }
            let (Some(call_id), Some(tool_name)) = (
                block.id.as_ref().filter(|id| !id.is_empty()),
                block.name.as_ref(),
            ) else {
                continue;
            };
            if self
                .held
                .values()
                .any(|call| call.helper_id == helper_id && call.call_id == *call_id)
            {
                continue;
            }
            let calls = self.open.entry(helper_id.to_owned()).or_default();
            calls
                .entry(call_id.clone())
                .or_insert_with(|| ClaudeHelperToolCall {
                    helper_id: helper_id.to_owned(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    task_run: ClaudeTaskRun::default(),
                    arguments: arguments.keep(take_raw_value(&mut block.input)),
                });
        }
    }

    /// Closes each open call a helper's `user` frame answers, tracing it on `session_id` with the
    /// result's content as Claude Code sent it while `is_tracing`. A held call's stand-in result
    /// closes nothing.
    pub(crate) fn read_traces(
        &mut self,
        frame: &ClaudeMessageFrame,
        helper_id: &str,
        session_id: SessionId,
        is_tracing: bool,
    ) -> Vec<ClaudeKeptTrace> {
        let mut traces = Vec::new();
        let Some(calls) = self.open.get_mut(helper_id) else {
            return traces;
        };
        for block in frame.blocks() {
            if block.block_type.as_deref() != Some("tool_result") {
                continue;
            }
            let Some(call) = block
                .tool_use_id
                .as_ref()
                .and_then(|call_id| calls.remove(call_id))
            else {
                continue;
            };
            if is_tracing {
                traces.push(call.into_trace(session_id, read_raw_value(block.content.as_deref())));
            }
        }
        traces
    }

    /// Holds the open call a tool server's task `frame` starts, by its task, until the task's
    /// notification; a frame of any other task, or naming no open call, is left.
    pub(crate) fn observe_start(&mut self, frame: &ClaudeTaskFrame) {
        if frame.task_type() != Some(CLAUDE_TOOL_SERVER_TASK_TYPE) {
            return;
        }
        let (Some(task_id), Some(tool_use_id)) = (frame.task_id(), frame.tool_use_id()) else {
            return;
        };
        // Some task starts omit the parent. Only a unique helper opening can own one.
        let mut owners = self
            .open
            .iter_mut()
            .filter(|(id, calls)| {
                frame
                    .parent_task_id()
                    .is_none_or(|parent| id.as_str() == parent)
                    && calls.contains_key(tool_use_id)
            })
            .map(|(_, calls)| calls);
        if let Some(calls) = owners.next()
            && owners.next().is_none()
            && calls
                .get(tool_use_id)
                .is_some_and(|call| call.tool_name.starts_with(TOOL_SERVER_TOOL_PREFIX))
            && let Some(mut call) = calls.remove(tool_use_id)
        {
            call.task_run.accept(frame.run_id());
            self.held.insert(task_id.to_owned(), call);
        }
    }

    /// Takes out the held call whose task the notification `frame` ends; `None` for a task no
    /// helper call is held by.
    pub(crate) fn release(&mut self, frame: &ClaudeTaskFrame) -> Option<ClaudeHelperToolCall> {
        let task_id = frame.task_id()?;
        if !self.held.get_mut(task_id)?.accepts(frame) {
            return None;
        }
        self.held.remove(task_id)
    }

    /// Drops each held call whose task the background list `frame` leaves out: Claude Code sends a
    /// task's notification before the list that drops it, so none of those comes; a frame that
    /// carries no list drops nothing.
    pub(crate) fn drop_unlisted(&mut self, frame: &ClaudeTaskFrame) {
        let Some(listed) = frame.listed_task_ids() else {
            return;
        };
        let listed: HashSet<&str> = listed.collect();
        self.held
            .retain(|task_id, _| listed.contains(task_id.as_str()));
    }

    /// The helpers with a call open whose tool's name starts `tool_prefix`, one entry per call.
    pub(crate) fn helpers_calling<'a>(
        &'a self,
        tool_prefix: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.open
            .values()
            .flat_map(HashMap::values)
            .filter(move |call| call.tool_name.starts_with(tool_prefix))
            .map(|call| call.helper_id.as_str())
    }

    /// Drops each open call of the helper `helper_id`, which ended, so none outlives it; its
    /// background calls stay held until their tasks end.
    pub(crate) fn end_helper(&mut self, helper_id: &str) {
        self.open.remove(helper_id);
    }

    /// Takes out every held call, each by its task, and drops the open ones: the session's process
    /// is gone.
    pub(crate) fn take_held(&mut self) -> Vec<(String, ClaudeHelperToolCall)> {
        self.open.clear();
        self.held.drain().collect()
    }
}
