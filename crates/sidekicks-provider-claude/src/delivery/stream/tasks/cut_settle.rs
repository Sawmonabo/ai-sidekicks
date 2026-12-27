//! The open held calls of the turns an undo cuts, stopped on a live session's stream: each is set
//! apart while its task's stop waits, and closed stopped once Claude Code takes the stop, or held
//! again for its own ending when it does not.

use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_provider::port::held_tool_calls::HeldToolCall;

use super::rebuilt_opening;
use crate::delivery::mcp_tasks::{ClaudeHeldCallEnd, ClaudeStopOutcome};
use crate::delivery::messages::ClaudeToolCallOutcome;
use crate::delivery::stream::{ClaudeDeliveryStream, ClaudeSessionStream};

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
                && live.command_tasks.held_command(task_id).is_none()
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
                .map_or(ClaudeStopOutcome::NotBegun, |readings| {
                    readings
                        .tool_server_tasks
                        .finish_stop(call.task_id.as_str(), is_stopped)
                });
            match outcome {
                ClaudeStopOutcome::Ended(end) => settled.ends.push(end),
                ClaudeStopOutcome::NotBegun if is_stopped => settled.ends.push(ClaudeHeldCallEnd {
                    opened: rebuilt_opening(&call),
                    task_id: call.task_id.into_string(),
                    tool_use_id: call.tool_call_id.into_string(),
                    outcome: ClaudeToolCallOutcome::Failed {
                        end_cause: Some(ToolCallEndCause::Stopped),
                    },
                    text: None,
                    notification: None,
                }),
                ClaudeStopOutcome::NotBegun | ClaudeStopOutcome::HeldAgain => {
                    settled.not_stopped.push(call.task_id.as_str().to_owned());
                }
            }
        }
        settled
    }
}
