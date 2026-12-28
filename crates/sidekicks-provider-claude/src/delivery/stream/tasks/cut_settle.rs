//! The open held calls of the turns an undo cuts, stopped on a live session's stream: each is set
//! apart while its task's stop waits, and closed stopped once Claude Code takes the stop, or held
//! again for its own ending when it does not.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_provider::port::held_tool_calls::HeldToolCall;

use super::rebuilt_opening;
use crate::delivery::mcp_tasks::restore::ClaudeKeptCall;
use crate::delivery::mcp_tasks::{ClaudeHeldCallEnd, ClaudeStopRefusal};
use crate::delivery::messages::ClaudeToolCallOutcome;
use crate::delivery::stream::{ClaudeDeliveryStream, ClaudeSessionStream};
use crate::session::transport::channel::ClaudeControlGuard;

/// The calls an undo's stops settled: the end of each to close, and the task of each whose stop
/// Claude Code did not take and that still runs.
pub(crate) struct ClaudeCutCallStops {
    /// The end of each call to close.
    pub(crate) ends: Vec<ClaudeHeldCallEnd>,
    /// The task of each call left open.
    pub(crate) not_stopped: Vec<String>,
}

impl ClaudeDeliveryStream {
    /// Separate the calls this process can still stop from unconfirmed or replaced
    /// tasks. A saved task id alone cannot select a task in a resumed process.
    pub(crate) fn begin_cut_held_call_stops(
        session: Option<&ClaudeSessionStream>,
        calls: Vec<HeldToolCall>,
    ) -> (Vec<HeldToolCall>, Vec<String>) {
        let mut readings = session.map(ClaudeSessionStream::lock);
        let mut selected = Vec::new();
        let mut refused = Vec::new();
        for call in calls {
            let task_id = call.task_id.as_str();
            if let Some(live) = readings.as_mut()
                && !live.restored_calls.is_awaiting(task_id)
                && !live.command_tasks.has_task(task_id)
                && live.tool_server_tasks.begin_stop(&call)
            {
                selected.push(call);
            } else {
                refused.push(task_id.to_owned());
            }
        }
        (selected, refused)
    }

    /// Settles each of `calls` by whether Claude Code took its task's stop, `stops` one per call:
    /// a call whose stop was taken ends stopped with no body, one whose task ended while its stop
    /// waited ends as that ending said, and any other is held on `session`'s stream again, so its
    /// own ending still closes it, its task named not stopped. If the process exited
    /// while a stop was in flight, its accepted stop still settles the saved call.
    pub(crate) fn finish_cut_held_call_stops(
        session: Option<&ClaudeSessionStream>,
        calls: Vec<HeldToolCall>,
        stops: &[bool],
    ) -> ClaudeCutCallStops {
        let mut readings = session.map(ClaudeSessionStream::lock);
        let mut settled = ClaudeCutCallStops {
            ends: Vec::new(),
            not_stopped: Vec::new(),
        };
        for (call, &is_stopped) in calls.into_iter().zip(stops) {
            let outcome = readings
                .as_mut()
                .map_or(Err(ClaudeStopRefusal::NotBegun), |readings| {
                    readings
                        .tool_server_tasks
                        .finish_stop(call.task_id.as_str(), is_stopped)
                });
            match outcome {
                Ok(end) => settled.ends.push(end),
                Err(ClaudeStopRefusal::NotBegun) if is_stopped => {
                    settled.ends.push(ClaudeHeldCallEnd {
                        opened: rebuilt_opening(&call),
                        task_id: call.task_id.into_string(),
                        tool_use_id: call.tool_call_id.into_string(),
                        outcome: ClaudeToolCallOutcome::Failed {
                            end_cause: Some(ToolCallEndCause::Stopped),
                        },
                        text: None,
                        notification: None,
                    });
                }
                Err(ClaudeStopRefusal::NotBegun | ClaudeStopRefusal::HeldAgain) => {
                    settled.not_stopped.push(call.task_id.as_str().to_owned());
                }
            }
        }
        settled
    }
}

impl ClaudeSessionStream {
    /// The tasks of the tool-server calls the session's process holds that Claude Code's record
    /// says still run, which outlive the process; none, with nothing read, when no call is held.
    /// Fails as the read of what Claude Code keeps fails.
    pub(crate) async fn surviving_held_tasks(
        self: &Arc<Self>,
    ) -> io::Result<Vec<(String, ClaudeControlGuard)>> {
        let held: HashMap<String, String> = self
            .lock()
            .tool_server_tasks
            .stop_targets()
            .map(|(task_id, call_id)| (task_id.to_owned(), call_id.to_owned()))
            .collect();
        if held.is_empty() {
            return Ok(Vec::new());
        }
        let kept = self.kept_calls().read().await?;
        // A restore, completion or replacement may have arrived during the read.
        let live = self.lock();
        Ok(live
            .tool_server_tasks
            .stop_targets()
            .filter(|&(task_id, call_id)| {
                held.get(task_id).is_some_and(|saved| saved == call_id)
                    && !live.restored_calls.is_awaiting(task_id)
                    && !live.command_tasks.has_task(task_id)
                    && kept.call(call_id, task_id) == ClaudeKeptCall::Recorded
            })
            .map(|(task_id, call_id)| {
                (task_id.to_owned(), self.stop_guard(task_id, call_id, false))
            })
            .collect())
    }

    /// The stream may have observed a replacement while the stop waited for the pipe.
    pub(crate) fn stop_guard(
        self: &Arc<Self>,
        task_id: &str,
        tool_id: &str,
        reserved: bool,
    ) -> ClaudeControlGuard {
        let stream = Arc::downgrade(self);
        let task = task_id.to_owned();
        let tool = tool_id.to_owned();
        Arc::new(move || {
            let Some(stream) = stream.upgrade() else {
                return false;
            };
            let live = stream.lock();
            !live.restored_calls.is_awaiting(&task)
                && !live.command_tasks.has_task(&task)
                && live.tool_server_tasks.owns_stop(&task, &tool, reserved)
        })
    }
}
