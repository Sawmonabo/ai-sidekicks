//! A helper's messages, tool calls and answers belong on its child run.

use jiff::Timestamp;
use sidekicks_provider::port::file_tool_write::settle_queue::open_file_tool_writes;
use sidekicks_provider::port::tool_traces::is_recording_tool_traces;

use super::{ClaudeDeliveryStream, ClaudeSessionStream};
use crate::delivery::messages::{
    ClaudeMessageFrame, read_claude_assistant_rows, read_claude_user_rows, record_claude_traces,
};
use crate::delivery::run_readings::ClaudeRowDelivery;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::goals::endings::GoalEndingInput;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::declarations::ClaudeInboundFrameObservation;

impl ClaudeDeliveryStream {
    /// Read the helper's original frame with the tool identities observed on it.
    pub(super) async fn take_helper_message(
        &self,
        session: &ClaudeSessionStream,
        helper_id: &str,
        kind: &ClaudeWireFrameKind,
        observation: &ClaudeInboundFrameObservation,
        mut message: ClaudeMessageFrame,
    ) {
        let frame_kind = observation.frame_kind.as_str();
        let child = session.bound_helper(helper_id);
        let run = child.as_ref().map(|(run_id, route)| ClaudeBoundRun {
            run_id: *run_id,
            binding_id: route.binding_id.clone(),
        });
        let run_id = run.as_ref().map(|run| run.run_id);
        let native = observation.source.is_native();
        let now = Timestamp::now();
        let mut rows = Vec::new();
        let mut stand_ins = Vec::new();
        if *kind == ClaudeWireFrameKind::Assistant {
            if observation.source.has_content()
                && let (Some(run), Some((_, route))) = (&run, child)
            {
                self.bind_request(session, run, Some(&route), observation)
                    .await;
                if let Some(cap) = route.turn_cap
                    && let Some(message_id) = message.provider_message_id()
                {
                    self.dependencies
                        .engine
                        .count_agent_round(run.run_id, cap, Some(message_id));
                }
            }
            // The first native copy owns command and file receipts, even when the
            // transcript arrived before it. A mirror can never open a pending write.
            if native {
                let writes =
                    session
                        .file_tool_writes
                        .open_calls(&message, session.session_id, run_id);
                if let Some(id) = run_id {
                    session.lock().command_tasks.observe_calls(&message, id);
                }
                open_file_tool_writes(&self.dependencies.file_tool_writes, writes).await;
            }

            {
                let mut guard = session.lock();
                let readings = &mut *guard;
                let calls = &mut readings.helper_tool_calls;
                let held = readings.tool_server_tasks.for_agent(Some(helper_id));
                if let Some(run) = &run
                    && let Some(open) = calls.openings(helper_id, native, &message, &held)
                {
                    rows = read_claude_assistant_rows(
                        &mut message,
                        session.session_id,
                        run,
                        open,
                        native.then_some((&session.tool_call_arguments, held)),
                        &observation.mcp_tool_calls,
                        Some(now),
                    );
                    if observation.source.has_content() {
                        rows = readings
                            .streamed_blocks
                            .finish_helper(run.run_id, &message, rows);
                    }
                } else if native {
                    calls.observe_unbound_calls(
                        &mut message,
                        &session.tool_call_arguments,
                        helper_id,
                    );
                }
            }
            if native {
                session.tool_call_arguments.spill_past_bounds().await;
            }
            if native && let Some(text) = message.text() {
                self.classify_goal(session, GoalEndingInput::HelperText(text), frame_kind)
                    .await;
            }
        } else if *kind == ClaudeWireFrameKind::User {
            let is_tracing = native && is_recording_tool_traces(&self.dependencies.tool_traces);
            let traces = {
                let mut guard = session.lock();
                let readings = &mut *guard;
                let calls = &mut readings.helper_tool_calls;
                let held = readings.tool_server_tasks.for_agent(Some(helper_id));
                if let Some(run_id) = run_id
                    && let Some(open) = calls.openings(helper_id, native, &message, &held)
                {
                    let reading = read_claude_user_rows(
                        &message,
                        session.session_id,
                        open,
                        native.then_some((&held, &session.file_tool_writes, run_id)),
                        Some(now),
                        is_tracing,
                    );
                    rows = reading.rows;
                    stand_ins = reading.held_stand_ins;
                    reading.traces
                } else if native {
                    session
                        .file_tool_writes
                        .settle_results(&message, session.session_id, run_id);
                    calls.unbound_traces(&message, helper_id, session.session_id, is_tracing)
                } else {
                    Vec::new()
                }
            };
            record_claude_traces(&self.dependencies.tool_traces, traces).await;
        }
        if let Some(run) = run {
            if observation.source.has_content() {
                let rows = rows
                    .into_iter()
                    .map(|row| ClaudeRowDelivery::of_message(&run.binding_id, row, None))
                    .collect();
                self.admit_rows(session, rows, frame_kind).await;
            }
            self.send_backgrounded(session, &run, Some(helper_id), stand_ins)
                .await;
        }
    }
}
