//! A turn's items: each tool call's start and end, a command's end even after its turn ended or
//! the session moved off its conversation, the reply, reasoning and plan streamed as pieces, the
//! safety hold a reply's first words end, a plan handed on whole, a command's row in the running
//! commands, the tool boundary each finished call of the session's own turn is, a steer's landing
//! at its echo, where it sits among the turn's items, each wait a conversation opens on its
//! helpers, and each file change's writes opened and settled on the chat versions' intake.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::CutGroupStart;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::run_control::RunToolBoundary;
use sidekicks_provider::driver::streamed_text::StreamedTextCompletion;
use sidekicks_provider::port::tool_traces::{is_recording_tool_traces, record_tool_traces};
use sidekicks_provider::record_readers::{read_count, read_non_empty_string};
use sidekicks_provider::run::delivery::{InboundDelivery, LateAppendableRow};
use sidekicks_provider::run::state_entry::StructuredRunOutput;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE,
    EXITED_REVIEW_MODE_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE, FUNCTION_CALL_OUTPUT_ITEM_TYPE,
    ITEM_AGENT_MESSAGE_DELTA_METHOD, ITEM_COMPLETED_METHOD, ITEM_PLAN_DELTA_METHOD,
    ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD, ITEM_STARTED_METHOD, PLAN_ITEM_TYPE,
    REASONING_ITEM_TYPE, SUB_AGENT_ACTIVITY_ITEM_TYPE, USER_MESSAGE_ITEM_TYPE,
    WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::children::ChildRunLookup;
use crate::delivery::children::background::is_codex_wait_call;
use crate::delivery::children::later_runs::HelperReceipt;
use crate::delivery::frames::{
    CodexFrameDelivery, CodexFrameDispatch, CodexItemRun, CodexTakenMessage,
};
use crate::delivery::memory::{CodexProseKey, CodexRunningCommand, CodexStreamedProse};
use crate::delivery::patches::CodexFileChange;
use crate::delivery::rows::{
    CODEX_SPAWN_AGENT_TOOL, CODEX_SPAWNED_ACTIVITY_KIND, CodexItemRow, CodexProseRowType, CodexRow,
    CodexRowRun, SUMMARY_SEPARATOR, compose_codex_prose_piece, is_codex_tool_item, item_key,
    item_type, read_codex_frame_item, read_codex_item_completed_row, read_codex_item_prose,
    read_codex_tool_start_row, read_codex_tool_trace, read_duration_ms, read_tool_failure_status,
};
use crate::run::helper_move::is_codex_helper_move_note;
use crate::run::steer::take_echoed_codex_steer;
use crate::session::state::{CodexSessionRecord, CodexSteerContent};
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

mod async_questions;

/// An item's end with what its row needs.
struct FinishedItem<'frame> {
    item: &'frame Map<String, Value>,
    item_id: &'frame str,
    thread_id: &'frame str,
    turn_id: Option<&'frame str>,
    duration_ms: Option<SafeInt<0>>,
}

impl CodexFrameDelivery {
    pub(super) async fn deliver_item_started(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
        dispatch: &mut CodexFrameDispatch,
    ) {
        let Some((item, item_id, thread_id)) = read_item_frame(members) else {
            return;
        };
        if item_type(&item) == Some(COMMAND_EXECUTION_ITEM_TYPE)
            && record
                .delivery
                .running_command_by_item_id
                .contains_key(&item_id)
        {
            return;
        }
        let run = self.item_run(record, members, ITEM_STARTED_METHOD);
        if let Some(run) = &run
            && is_codex_tool_item(&item)
            && record.delivery.take_written_row(
                &item_key(run.row.run_id, &item_id, &item),
                SessionEventType::AgentToolCallInvoked,
            )
        {
            return;
        }
        if is_codex_wait_call(&item)
            && let Some(turn_id) = read_non_empty_string(members, "turnId")
        {
            self.open_helper_wait(record, &thread_id, &item_id, turn_id)
                .await;
        }
        // A change writes its files whether or not its run shows rows yet, a helper's included.
        if item_type(&item) == Some(FILE_CHANGE_ITEM_TYPE) {
            let turn_id = read_non_empty_string(members, "turnId");
            self.open_file_changes(
                record,
                &item,
                &item_id,
                turn_id,
                run.as_ref().map(|run| run.row.run_id),
            )
            .await;
        }
        let Some(run) = run else {
            return;
        };
        let started_at_ms = read_count(members, "startedAtMs").unwrap_or_else(now_ms);
        let memory = &mut record.delivery;
        memory
            .item_starts
            .entry((thread_id.clone(), run.turn_id.clone()))
            .or_default()
            .insert(item_key(run.row.run_id, &item_id, &item), started_at_ms);
        match item_type(&item) {
            Some(COMMAND_EXECUTION_ITEM_TYPE) => {
                let start = self.publish_command_started(
                    record,
                    &item,
                    &item_id,
                    &thread_id,
                    (&run.row, &run.turn_id),
                    started_at_ms,
                );
                record.delivery.running_command_by_item_id.insert(
                    item_id.clone(),
                    CodexRunningCommand {
                        thread_id: thread_id.clone(),
                        turn_id: run.turn_id.clone(),
                        start,
                        service: Arc::downgrade(&record.service),
                        row: run.row.clone(),
                        started_at_ms,
                        terminal_process_id: read_non_empty_string(&item, "processId")
                            .map(str::to_owned),
                    },
                );
            }
            Some(FILE_CHANGE_ITEM_TYPE) => {
                let change = CodexFileChange::read(run.row.run_id, &thread_id, &run.turn_id, &item);
                memory.changes_by_item_id.insert(item_id.clone(), change);
            }
            Some(AGENT_MESSAGE_ITEM_TYPE) => {
                if thread_id == record.thread_id {
                    memory.reply_started_turn_ids.insert(run.turn_id.clone());
                }
                // A reply's start can already carry its first words, which no delta repeats.
                if let Some(text) = read_non_empty_string(&item, "text") {
                    append_prose(
                        record,
                        CodexProseKey::new(&thread_id, &run.turn_id, run.row.run_id, &item_id),
                        &run.row,
                        CodexProseRowType::Message,
                        text,
                        ITEM_STARTED_METHOD,
                        None,
                    );
                    if thread_id == record.thread_id {
                        self.end_safety_hold(record, &run.turn_id).await;
                    }
                }
            }
            _ => {}
        }
        if is_codex_spawn_call(&item) {
            record.note_spawn_call(&thread_id, &item_id, &run.row);
        }
        // Codex emits the activity after sending. Its completion repeats it.
        if let Some(receipt) = HelperReceipt::interaction(&item, &item_id, &thread_id, &run.row) {
            dispatch.helper_receipt = self
                .note_helper_message(record, receipt, &run.turn_id)
                .await;
        }
        if let Some(row) = read_codex_tool_start_row(
            &item,
            &run.row,
            &self.dependencies.line_shells,
            ITEM_STARTED_METHOD,
        ) {
            record.delivery.open_tool(
                row.tool_call_id
                    .clone()
                    .expect("an invocation has an item id"),
                thread_id,
                run.turn_id,
                run.row,
                row.event.opening_action(),
                row.event.invocation(),
            );
            self.admit_row(record, Some(row)).await;
        }
    }

    pub(super) async fn deliver_item_completed(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
        dispatch: &mut CodexFrameDispatch,
    ) {
        let Some((item, item_id, thread_id)) = read_item_frame(members) else {
            return;
        };
        let turn_id = read_non_empty_string(members, "turnId").map(str::to_owned);
        if is_codex_wait_call(&item) {
            record.delivery.helper_waits.end_wait(&thread_id, &item_id);
        }
        if item_type(&item) == Some(FILE_CHANGE_ITEM_TYPE) {
            self.settle_file_changes(record, &item, &item_id);
        }
        if thread_id == record.thread_id
            && item_type(&item) == Some(AGENT_MESSAGE_ITEM_TYPE)
            && read_non_empty_string(&item, "phase") != Some("commentary")
            && let Some(turn_id) = turn_id.as_deref()
            && let Some(run_id) = record.active_turn_run(turn_id)
        {
            let text = read_non_empty_string(&item, "text");
            if let Some(text) = text {
                self.dependencies
                    .peer_messages
                    .note_reply(record.session_id, run_id, text);
            }
            if let Some(opening) = record.delivery.turn_opening_by_turn_id.get_mut(turn_id)
                && opening.expects_structured_output
            {
                opening.structured_output = text.and_then(|text| {
                    StructuredRunOutput::try_from(text)
                        .inspect_err(|error| {
                            tracing::warn!(
                                %run_id,
                                line = error.line(),
                                column = error.column(),
                                "the requested Codex answer was not JSON"
                            );
                        })
                        .ok()
                });
            }
        }
        // A person's message echoes the id it was sent under as its `clientId`.
        if item_type(&item) == Some(USER_MESSAGE_ITEM_TYPE)
            && let Some((client_message_id, turn_id)) =
                read_non_empty_string(&item, "clientId").zip(turn_id.as_deref())
        {
            // The answers' steer reached its held continuation, whose end is now its run's own.
            if thread_id == record.thread_id
                && record
                    .answer_steer_by_turn_id
                    .get(turn_id)
                    .is_some_and(|answer| {
                        QueueItemId::new(client_message_id)
                            .is_ok_and(|echoed| echoed == answer.message_id)
                    })
            {
                record.answer_steer_by_turn_id.remove(turn_id);
                record.held_continuation_turn_ids.remove(turn_id);
            }
            // Only a registered steer answers, once; a start's own echo names its opening.
            let echoed = QueueItemId::new(client_message_id).ok();
            let steered = take_echoed_codex_steer(record, &thread_id, turn_id, client_message_id);
            match (echoed, steered) {
                // The app's note, told by its id even where a restart forgot its steer: it is no
                // message, so it lands nowhere and no queue hears of it, and Codex taking it
                // records the move it carries.
                (Some(note_id), _) if is_codex_helper_move_note(note_id) => {
                    self.record_helper_move(record, note_id).await;
                }
                (Some(id), _)
                    if thread_id == record.thread_id
                        && self
                            .dependencies
                            .peer_messages
                            .take_echo(record, turn_id, id) => {}
                (_, Some((message_id, CodexSteerContent::Helper(run)))) => {
                    dispatch.taken_messages.push(CodexTakenMessage {
                        helper: Some(run),
                        message_id,
                        turn_id: turn_id.to_owned(),
                    });
                }
                (_, Some((message_id, CodexSteerContent::Message | CodexSteerContent::Build))) => {
                    self.land_steer(record, turn_id, message_id).await;
                    dispatch.taken_messages.push(CodexTakenMessage {
                        helper: None,
                        message_id,
                        turn_id: turn_id.to_owned(),
                    });
                }
                (Some(message_id), None)
                    if thread_id == record.thread_id
                        && record
                            .delivery
                            .turn_opening_by_turn_id
                            .get(turn_id)
                            .is_some_and(|opening| opening.opening == Some(message_id)) =>
                {
                    dispatch.taken_messages.push(CodexTakenMessage {
                        helper: None,
                        message_id,
                        turn_id: turn_id.to_owned(),
                    });
                }
                // A decline's words land in their turn but are no message the queue holds.
                (
                    _,
                    Some((
                        message_id,
                        CodexSteerContent::DeclineFollowUp | CodexSteerContent::Correction,
                    )),
                ) => {
                    self.land_steer(record, turn_id, message_id).await;
                }
                (
                    _,
                    Some((
                        _,
                        CodexSteerContent::HeldAnswer
                        | CodexSteerContent::HelperMoveNote
                        | CodexSteerContent::DeliveryNote,
                    ))
                    | None,
                ) => {}
            }
        }
        let command = if item_type(&item) == Some(COMMAND_EXECUTION_ITEM_TYPE) {
            let commands = &mut record.delivery.running_command_by_item_id;
            if let Some(command) = commands.get(&item_id)
                && (command.thread_id != thread_id
                    || turn_id.as_ref() != Some(&command.turn_id)
                    || !command.matches_process(&item))
            {
                return;
            }
            commands.remove(&item_id)
        } else {
            None
        };
        let completed = match &command {
            Some(command) => Some((command.row.clone(), Some(command.started_at_ms))),
            None => self
                .item_run(record, members, ITEM_COMPLETED_METHOD)
                .map(|run| {
                    let started_at_ms = record
                        .delivery
                        .item_starts
                        .get_mut(&(thread_id.clone(), run.turn_id))
                        .and_then(|started| {
                            started.remove(&item_key(run.row.run_id, &item_id, &item))
                        });
                    (run.row, started_at_ms)
                }),
        };
        if let Some((row, started_at_ms)) = completed {
            if let Some(turn) = turn_id.as_deref()
                && let Some(receipt) = HelperReceipt::sent_input(&item, &item_id, &thread_id, &row)
            {
                dispatch.helper_receipt = self.note_helper_message(record, receipt, turn).await;
            }
            let completed_at_ms = read_count(members, "completedAtMs").unwrap_or_else(now_ms);
            let duration_ms = read_duration_ms(&item, started_at_ms, Some(completed_at_ms));
            if let Some(command) = command {
                self.publish_command_ended(&command, &item, &item_id, duration_ms);
            }
            let finished = FinishedItem {
                item: &item,
                item_id: &item_id,
                thread_id: &thread_id,
                turn_id: turn_id.as_deref(),
                duration_ms,
            };
            self.complete_item(record, finished, &row).await;
            if is_codex_tool_item(&item)
                && let Some(turn) = &turn_id
            {
                dispatch.tool_finished = Some((thread_id.clone(), turn.clone()));
            }
        }
        // A tool call of the session's own thread that ended inside its live turn is a step
        // boundary. A helper takes no direct input, a command ending after its turn has no turn to
        // join, and a turn awaiting its hold takes no automatic steers.
        let Some(turn_id) = turn_id else {
            return;
        };
        let Some(run_id) = record.active_turn_run(&turn_id) else {
            return;
        };
        if thread_id != record.thread_id || !is_codex_tool_item(&item) {
            return;
        }
        if !record.pause_run_id_by_turn_id.contains_key(&turn_id) {
            self.dependencies.effects.on_tool_boundary(RunToolBoundary {
                session_id: record.session_id,
                run_id,
            });
        }
        if let Err(error) = self.dependencies.engine.count_step(run_id).await {
            CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: Some(record.provider_account_id.clone()),
                port: CodexDeliveryPort::StepCount,
                session_id: Some(record.session_id),
                error,
            }
            .report();
        }
    }

    // A streamed piece of a reply, its reasoning or a plan, which goes out within the piece
    // interval; a reply's first words end its turn's safety hold, its reasoning's do not.
    pub(super) async fn deliver_prose_delta(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) {
        let (row_type, method) = match method {
            ITEM_AGENT_MESSAGE_DELTA_METHOD => {
                (CodexProseRowType::Message, ITEM_AGENT_MESSAGE_DELTA_METHOD)
            }
            ITEM_PLAN_DELTA_METHOD => (CodexProseRowType::Message, ITEM_PLAN_DELTA_METHOD),
            ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD => (
                CodexProseRowType::Thinking,
                ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD,
            ),
            _ => return,
        };
        let Some((item_id, delta)) =
            read_non_empty_string(members, "itemId").zip(read_non_empty_string(members, "delta"))
        else {
            return;
        };
        let Some(thread_id) = read_non_empty_string(members, "threadId") else {
            return;
        };
        let Some(run) = self.item_run(record, members, method) else {
            return;
        };
        let key = CodexProseKey::new(thread_id, &run.turn_id, run.row.run_id, item_id);
        let part = if row_type == CodexProseRowType::Thinking {
            read_count(members, "summaryIndex")
        } else {
            None
        };
        append_prose(record, key, &run.row, row_type, delta, method, part);
        if method == ITEM_AGENT_MESSAGE_DELTA_METHOD && thread_id == record.thread_id {
            self.end_safety_hold(record, &run.turn_id).await;
        }
    }

    /// Release even items whose last delta already went out on the timer.
    pub(in crate::delivery) async fn finish_prose_turn(
        &self,
        record: &mut CodexSessionRecord,
        thread_id: &str,
        turn_id: &str,
    ) {
        let pieces = record
            .delivery
            .streamed_text
            .end_turn(turn_id, |key| key.thread == thread_id);
        for piece in pieces {
            self.admit_prose_piece(record, &piece.key, piece.text).await;
        }
        record
            .delivery
            .streamed_prose
            .retain(|key, _| key.thread != thread_id || key.turn != turn_id);
    }

    /// Admits one streamed piece on its originating run.
    pub(in crate::delivery) async fn admit_prose_piece(
        &self,
        record: &mut CodexSessionRecord,
        key: &CodexProseKey,
        piece: String,
    ) {
        let Some(prose) = record.delivery.streamed_prose.get(key) else {
            return;
        };
        let row = compose_codex_prose_piece(
            &prose.run,
            &key.item.provider_id,
            prose.row_type,
            piece,
            prose.method,
        );
        self.admit_row(record, row).await;
    }

    // A finished item: its prose's last piece and, for a plan, the plan itself; a tool call's
    // result or failure; a review's end.
    async fn complete_item(
        &self,
        record: &mut CodexSessionRecord,
        finished: FinishedItem<'_>,
        run: &CodexRowRun,
    ) {
        let FinishedItem {
            item,
            item_id,
            thread_id,
            turn_id,
            duration_ms,
        } = finished;
        let prose = read_codex_item_prose(item);
        if let Some((prose, turn)) = prose.as_ref().zip(turn_id) {
            let key = CodexProseKey::new(thread_id, turn, run.run_id, item_id);
            record.delivery.streamed_prose.remove(&key);
            if record
                .delivery
                .take_written_row(&key.item, prose.row_type.event_type())
            {
                record.delivery.streamed_text.discard(&key);
            } else {
                let completion = record.delivery.streamed_text.complete(&key, &prose.text);
                let (last_piece, is_whole) = match completion {
                    StreamedTextCompletion::Completed { last_piece } => (last_piece, true),
                    StreamedTextCompletion::Diverged { last_piece } => (last_piece, false),
                };
                if let Some(piece) = last_piece {
                    let row = compose_codex_prose_piece(
                        run,
                        item_id,
                        prose.row_type,
                        piece,
                        ITEM_COMPLETED_METHOD,
                    );
                    self.admit_row(record, row).await;
                }
                if !is_whole {
                    CodexTransportDiagnostic::StreamedTextDiverged {
                        provider_account_id: Some(record.provider_account_id.clone()),
                        thread_id: thread_id.to_owned(),
                        item_id: item_id.to_owned(),
                    }
                    .report();
                }
            }
        }
        // A finished reply is answer text, which ends its turn's safety hold.
        if item_type(item) == Some(AGENT_MESSAGE_ITEM_TYPE)
            && let Some(turn_id) = turn_id
        {
            if thread_id == record.thread_id {
                self.end_safety_hold(record, turn_id).await;
            }
            self.hand_async_questions(record, item, item_id, run);
        }
        if item_type(item) == Some(PLAN_ITEM_TYPE)
            && let Some((prose, turn_id)) = prose.as_ref().zip(turn_id)
            && !prose.text.trim().is_empty()
        {
            self.dependencies
                .effects
                .plan_proposed(run, &prose.text, turn_id, item_id);
        }
        if read_tool_failure_status(item).is_some() {
            self.dependencies
                .run_routes
                .release_helper_call(run.run_id, item_id);
            if is_codex_spawn_call(item) {
                record.settle_spawn_call(thread_id, item_id);
            }
        }
        if item_type(item) == Some(FILE_CHANGE_ITEM_TYPE) {
            record.delivery.changes_by_item_id.remove(item_id);
        }
        let key = item_key(run.run_id, item_id, item);
        let server = key.server.as_deref();
        let opening = record
            .delivery
            .tool_opening(item_id, run.run_id, &run.binding_id, server)
            .and_then(|call| call.action);
        if item_type(item) == Some(FUNCTION_CALL_OUTPUT_ITEM_TYPE) {
            report_tool_output_echo(record, item);
        }
        let row = read_codex_item_completed_row(
            item,
            run,
            ITEM_COMPLETED_METHOD,
            duration_ms,
            opening,
            &self.dependencies.line_shells,
        )
        .filter(|row| {
            // A command can outlive its turn. Its publisher and original owner have already been
            // handled above, independently of whether this transcript row was imported.
            let kind = match &row.event.row {
                CodexRow::Late(LateAppendableRow::AgentToolCallCompleted(_)) => {
                    SessionEventType::AgentToolCallCompleted
                }
                CodexRow::Late(LateAppendableRow::AgentToolCallFailed(_)) => {
                    SessionEventType::AgentToolCallFailed
                }
                CodexRow::Late(_) | CodexRow::Thinking(_) => return true,
            };
            !record.delivery.take_written_row(&key, kind)
        });
        if row.is_none() && is_codex_tool_item(item) {
            record
                .delivery
                .take_tool_opening(item_id, run.run_id, &run.binding_id, server);
        }
        self.admit_row(record, row).await;
        let tool_traces = &self.dependencies.tool_traces;
        if is_recording_tool_traces(tool_traces) {
            record_tool_traces(tool_traces, read_codex_tool_trace(item, run.session_id)).await;
        }
        if item_type(item) == Some(EXITED_REVIEW_MODE_ITEM_TYPE) {
            let notice = InboundDelivery::SessionNotice {
                session_id: record.session_id,
                notice: SessionNoticePostedPayload::Notice(SessionNotice::ReviewFinished {
                    session_id: record.session_id,
                }),
            };
            self.send(record, notice, ITEM_COMPLETED_METHOD).await;
        }
    }

    // Lands a steer Codex echoed on its turn's run, under the number the run engine gave the turn,
    // before the frames after the echo; a turn whose run ended before it opened has no number and
    // lands nothing.
    async fn land_steer(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
        message_id: QueueItemId,
    ) {
        let Some(turn_run) = self.turn_run_for(record, turn_id) else {
            return;
        };
        let Some(started) = record.delivery.started_turn_by_turn_id.get(turn_id) else {
            return;
        };
        // `thread/revert` cuts before a whole turn and nowhere inside one.
        let steered = InboundDelivery::TurnSteered {
            binding_id: turn_run.binding.binding_id.clone(),
            turn_number: started.turn_number,
            message_id,
            cut_group_start: Some(CutGroupStart::TurnOpening),
        };
        self.send(record, steered, ITEM_COMPLETED_METHOD).await;
    }

    async fn admit_row(&self, record: &mut CodexSessionRecord, row: Option<CodexItemRow>) {
        let Some(row) = row else {
            return;
        };
        let released = record
            .delivery
            .reorder_buffer
            .admit(row, tokio::time::Instant::now());
        self.send_rows(record, released).await;
    }

    // The run an item frame's rows go on: a helper's child run once it started, else the run of
    // the session's own turn.
    fn item_run(
        &self,
        record: &CodexSessionRecord,
        members: &Map<String, Value>,
        method: &str,
    ) -> Option<CodexItemRun> {
        let thread_id = read_non_empty_string(members, "threadId");
        if let Some((thread_id, turn_id)) = thread_id.zip(read_non_empty_string(members, "turnId"))
            && thread_id != record.thread_id
        {
            match record.child_run_on(thread_id) {
                ChildRunLookup::Bound { run, .. } => {
                    let kind = read_codex_frame_item(members).and_then(item_type);
                    let needs_owner = matches!(
                        kind,
                        Some(
                            COMMAND_EXECUTION_ITEM_TYPE
                                | WEB_SEARCH_ITEM_TYPE
                                | AGENT_MESSAGE_ITEM_TYPE
                                | PLAN_ITEM_TYPE
                                | EXITED_REVIEW_MODE_ITEM_TYPE
                                | REASONING_ITEM_TYPE
                        )
                    ) || matches!(
                        method,
                        ITEM_AGENT_MESSAGE_DELTA_METHOD
                            | ITEM_PLAN_DELTA_METHOD
                            | ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD
                    ) || (method == ITEM_STARTED_METHOD
                        && kind == Some(FILE_CHANGE_ITEM_TYPE));
                    if needs_owner
                        && record
                            .delivery
                            .child_run_by_thread_id
                            .get(thread_id)
                            .and_then(|child| child.hook_turn_id.as_deref())
                            .is_some_and(|turn| turn != turn_id)
                    {
                        return None;
                    }
                    return Some(CodexItemRun {
                        turn_id: turn_id.to_owned(),
                        row: run,
                    });
                }
                ChildRunLookup::Unstarted => return None,
                ChildRunLookup::NotAHelper => {}
            }
        }
        self.row_run_for(record, members, method)
    }
}

/// Whether an item is the call that starts a helper: v1's `spawnAgent` tool call, or v2's
/// `subAgentActivity` of kind `started`, whose `id` is its spawn call's.
pub(crate) fn is_codex_spawn_call(item: &Map<String, Value>) -> bool {
    match item_type(item) {
        Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE) => {
            item.get("tool").and_then(Value::as_str) == Some(CODEX_SPAWN_AGENT_TOOL)
        }
        // v2's helper tools put this item on the parent's turn at each step of a helper's life.
        Some(SUB_AGENT_ACTIVITY_ITEM_TYPE) => {
            item.get("kind").and_then(Value::as_str) == Some(CODEX_SPAWNED_ACTIVITY_KIND)
        }
        Some(_) | None => false,
    }
}

// The item an item frame carries, its id and its thread.
fn read_item_frame(members: &Map<String, Value>) -> Option<(Map<String, Value>, String, String)> {
    let item = read_codex_frame_item(members)?;
    let item_id = read_non_empty_string(item, "id")?.to_owned();
    let thread_id = read_non_empty_string(members, "threadId")?.to_owned();
    Some((item.clone(), item_id, thread_id))
}

// The echo of a tool output a client started a turn with, which the daemon never sends.
fn report_tool_output_echo(record: &CodexSessionRecord, item: &Map<String, Value>) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(record.provider_account_id.clone()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(ITEM_COMPLETED_METHOD.to_owned()),
        disposition_reason: "the echo of a tool output a client started a turn with, which the \
                             daemon never sends; it draws no row"
            .to_owned(),
        details: Map::from_iter([
            (
                "sessionId".to_owned(),
                Value::from(record.session_id.to_string()),
            ),
            (
                "tool".to_owned(),
                read_non_empty_string(item, "name").map_or(Value::Null, Value::from),
            ),
        ]),
    });
}

// Now, in Unix milliseconds, for an item frame that names no time.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

// Insert a boundary only on the first nonempty text of a new part. Empty summary entries
// and repeated part notifications contribute no text to the completed item either.
fn append_prose(
    record: &mut CodexSessionRecord,
    key: CodexProseKey,
    run: &CodexRowRun,
    row_type: CodexProseRowType,
    delta: &str,
    method: &'static str,
    summary_index: Option<u64>,
) {
    let memory = &mut record.delivery;
    // History already wrote the text. Keep the live reply and plan effects, and consume
    // the replay marker only when the item's final text arrives.
    if memory.has_written_row(&key.item, row_type.event_type()) {
        return;
    }
    let now = tokio::time::Instant::now();
    let prose = memory.streamed_prose.get_mut(&key);
    let opening = prose.is_none();
    if let Some(prose) = prose
        && let Some(index) = summary_index
        && let Some(previous) = prose.summary_index.replace(index)
        && previous != index
    {
        let _deadline = memory
            .streamed_text
            .append(&key, &key.turn, SUMMARY_SEPARATOR, now);
    }
    let _deadline = memory.streamed_text.append(&key, &key.turn, delta, now);
    if opening {
        memory.streamed_prose.insert(
            key,
            CodexStreamedProse {
                run: run.clone(),
                row_type,
                method,
                summary_index,
            },
        );
    }
}
