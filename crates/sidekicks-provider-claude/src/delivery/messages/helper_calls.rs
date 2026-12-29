//! Keep each helper's tool openings separate, even when two helpers use the same call id.
//! A bound call joins the session's background task handling. A helper with no child run
//! can still supply a trace, but has no run to carry a transcript row.

use std::collections::{HashMap, HashSet};

use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::tool_call_arguments::{KeptToolCallArguments, ToolCallArgumentStore};

use super::{
    ClaudeKeptTrace, ClaudeMessageFrame, ClaudeOpenToolCall, call_origin, is_mcp_call,
    read_raw_value, take_raw_value,
};
use crate::delivery::commands::ClaudeTaskFrame;
use crate::delivery::mcp_tasks::{ClaudeCallEvidence, ClaudeHeldCalls, ClaudeToolServerTasks};

/// The raw trace of a helper call whose opening had no accepted child run.
pub(crate) struct ClaudeHelperToolCall {
    helper_id: String,
    call_id: String,
    tool_name: String,
    is_mcp: bool,
    arguments: KeptToolCallArguments,
    evidence: ClaudeCallEvidence,
}

impl ClaudeHelperToolCall {
    fn accepts(&mut self, frame: &ClaudeTaskFrame) -> bool {
        self.evidence.observe(
            frame.run_id(),
            frame.matches_mcp_call(&self.call_id)
                && frame.parent_task_id().is_none_or(|id| id == self.helper_id),
            frame.tool_use_id().is_some(),
        )
    }

    /// The provider's tool call id.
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

/// The open calls of each helper and the unbound traces its tasks still hold.
#[derive(Default)]
pub(crate) struct ClaudeHelperToolCalls {
    open: HashMap<String, HelperOpenings>,
    // Historical pairs can close a row but cannot compete for hooks, MCP tasks or traces.
    projected: HashMap<String, HashMap<String, ClaudeOpenToolCall>>,
    held: HashMap<String, ClaudeHelperToolCall>,
}

enum HelperOpenings {
    Bound(HashMap<String, ClaudeOpenToolCall>),
    Unbound(HashMap<String, ClaudeHelperToolCall>),
}

impl HelperOpenings {
    fn has_mcp_opening(&self, id: &str) -> bool {
        match self {
            Self::Bound(calls) => calls.get(id).is_some_and(ClaudeOpenToolCall::is_mcp),
            Self::Unbound(calls) => calls.get(id).is_some_and(|call| call.is_mcp),
        }
    }
}

impl ClaudeHelperToolCalls {
    /// Choose the map for this channel. If an opening appeared only on the other
    /// channel, a result can still reuse its heading. Live arguments never move
    /// to a historical entry. A native pair still owns its own trace.
    pub(crate) fn openings(
        &mut self,
        helper_id: &str,
        native: bool,
        message: &ClaudeMessageFrame,
        held: &ClaudeHeldCalls<'_>,
    ) -> Option<&mut HashMap<String, ClaudeOpenToolCall>> {
        let HelperOpenings::Bound(live) = self
            .open
            .entry(helper_id.to_owned())
            .or_insert_with(|| HelperOpenings::Bound(HashMap::new()))
        else {
            return None;
        };
        if native {
            if let Some(history) = self.projected.get_mut(helper_id) {
                for (id, _) in message.tool_results() {
                    if let Some(call) = history.remove(id)
                        && !held.holds_call(id)
                    {
                        live.entry(id.to_owned()).or_insert(call);
                    }
                }
            }
            return Some(live);
        }
        let history = self.projected.entry(helper_id.to_owned()).or_default();
        for (id, _) in message.tool_results() {
            if held.holds_call(id) {
                history.remove(id);
            } else if let Some(call) = live.get(id) {
                history
                    .entry(id.to_owned())
                    .or_insert_with(|| call.without_arguments());
            }
        }
        Some(history)
    }

    /// An existing opening for a hook or a daemon call to enrich.
    pub(crate) fn call_mut(
        &mut self,
        helper_id: &str,
        id: &str,
    ) -> Option<&mut ClaudeOpenToolCall> {
        match self.open.get_mut(helper_id)? {
            HelperOpenings::Bound(open) => open.get_mut(id),
            HelperOpenings::Unbound(_) => None,
        }
    }

    /// Only an eligible opening competes with the lead for a task with no parent.
    pub(crate) fn has_mcp_opening(&self, id: &str) -> bool {
        self.open.values().any(|calls| calls.has_mcp_opening(id))
    }

    /// An unbound task keeps its owner across retries even when a frame omits the parent.
    pub(crate) fn observe_task_run(&mut self, frame: &ClaudeTaskFrame) -> bool {
        let Some(call) = frame.task_id().and_then(|task| self.held.get_mut(task)) else {
            return false;
        };
        call.accepts(frame);
        true
    }

    /// Keep the arguments of an unbound helper's calls for tracing.
    pub(crate) fn observe_unbound_calls(
        &mut self,
        frame: &mut ClaudeMessageFrame,
        arguments: &ToolCallArgumentStore,
        helper_id: &str,
    ) {
        for block in frame.blocks_mut() {
            let Some(origin) = call_origin(block) else {
                continue;
            };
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
            let HelperOpenings::Unbound(calls) = self
                .open
                .entry(helper_id.to_owned())
                .or_insert_with(|| HelperOpenings::Unbound(HashMap::new()))
            else {
                return;
            };
            let is_mcp = is_mcp_call(origin, tool_name);
            calls
                .entry(call_id.clone())
                .and_modify(|call| call.is_mcp &= is_mcp && call.tool_name == *tool_name)
                .or_insert_with(|| ClaudeHelperToolCall {
                    helper_id: helper_id.to_owned(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    is_mcp,
                    evidence: ClaudeCallEvidence::default(),
                    arguments: arguments.keep(take_raw_value(&mut block.input)),
                });
        }
    }

    /// Trace answered calls on a helper without a bound run. A held call's stand-in
    /// leaves its task alone.
    pub(crate) fn unbound_traces(
        &mut self,
        frame: &ClaudeMessageFrame,
        helper_id: &str,
        session_id: SessionId,
        is_tracing: bool,
    ) -> Vec<ClaudeKeptTrace> {
        let mut traces = Vec::new();
        let Some(HelperOpenings::Unbound(calls)) = self.open.get_mut(helper_id) else {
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

    /// Hold an MCP opening by task. A missing parent requires a unique helper opening.
    pub(crate) fn observe_start(
        &mut self,
        frame: &ClaudeTaskFrame,
        held: &mut ClaudeToolServerTasks,
    ) {
        let (Some(task_id), Some(tool_use_id)) = (frame.task_id(), frame.tool_use_id()) else {
            return;
        };
        let mut owners = self.open.iter_mut().filter(|(id, calls)| {
            frame
                .parent_task_id()
                .is_none_or(|parent| id.as_str() == parent)
                && calls.has_mcp_opening(tool_use_id)
        });
        let Some((helper, calls)) = owners.next() else {
            return;
        };
        if owners.next().is_some() {
            return;
        }
        match calls {
            HelperOpenings::Bound(open) => {
                held.observe_start(frame, open, Some(helper));
            }
            HelperOpenings::Unbound(open) => {
                if let Some(mut call) = open.remove(tool_use_id) {
                    call.accepts(frame);
                    self.held.insert(task_id.to_owned(), call);
                }
            }
        }
    }

    /// Take the trace of the unbound helper call whose task ended.
    pub(crate) fn release(&mut self, frame: &ClaudeTaskFrame) -> Option<ClaudeHelperToolCall> {
        let task_id = frame.task_id()?;
        if !self.held.get_mut(task_id)?.accepts(frame) {
            return None;
        }
        self.held.remove(task_id)
    }

    /// Keep unbound traces until their task ends or the next full list omits them.
    pub(crate) fn drop_unlisted(&mut self, frame: &ClaudeTaskFrame) {
        let Some(listed) = frame.listed_task_ids() else {
            return;
        };
        for (id, entry) in frame.listed_entries() {
            if let Some(call) = self.held.get_mut(id) {
                call.evidence.observe(
                    entry.run_id(),
                    entry.matches_mcp_call(&call.call_id)
                        && entry
                            .parent_task_id()
                            .is_none_or(|parent| parent == call.helper_id),
                    entry.names_call(),
                );
            }
        }
        let listed: HashSet<&str> = listed.collect();
        self.held
            .retain(|task_id, _| listed.contains(task_id.as_str()));
    }

    /// The helpers with a call open whose tool's name starts `tool_prefix`.
    pub(crate) fn helpers_calling<'a>(
        &'a self,
        tool_prefix: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.open.iter().filter_map(move |(helper, open)| {
            let found = match open {
                HelperOpenings::Bound(calls) => calls
                    .values()
                    .any(|call| call.tool_name().as_str().starts_with(tool_prefix)),
                HelperOpenings::Unbound(calls) => calls
                    .values()
                    .any(|call| call.tool_name.starts_with(tool_prefix)),
            };
            found.then_some(helper.as_str())
        })
    }

    /// Drop a helper's open calls when it ends. Background calls follow their tasks.
    pub(crate) fn end_helper(&mut self, helper_id: &str) {
        self.open.remove(helper_id);
        self.projected.remove(helper_id);
    }

    /// The session's process is gone. Take out its unbound traces and drop its openings.
    pub(crate) fn take_held(&mut self) -> Vec<(String, ClaudeHelperToolCall)> {
        self.open.clear();
        self.projected.clear();
        self.held.drain().collect()
    }
}
