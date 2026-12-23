//! Turns, their streamed errors, prompt hooks, holds and end reports. An oversized turn waits
//! for its conversation cut before the run receives its failure.

use serde_json::{Map, Value};
use sidekicks_contracts::event::usage::{ApiRetryErrorKind, UsageApiRequestRetriedPayload};
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::events::{CutGroupStart, TurnEndCause};
use sidekicks_contracts::session::controls::events::RunSafetyBufferingUpdatedPayload;
use sidekicks_contracts::turn::{ProviderTurnId, TurnTasksUpdate};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::run_control::SteerTurnEndedError;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DeliveryOperation, InboundDelivery, LateAppendableRow, RunMarker,
};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_provider::terminal_emission_gate::TerminalEmissionGate;
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    ERROR_METHOD, MODEL_SAFETY_BUFFERING_UPDATED_METHOD, TURN_COMPLETED_METHOD, TURN_STARTED_METHOD,
};
use crate::delivery::failure_cause::{
    CODEX_CONTEXT_WINDOW_EXCEEDED_ERROR, CODEX_RATE_LIMIT_EXCEEDED_ERROR,
    CODEX_USAGE_LIMIT_EXCEEDED_ERROR, CodexWindowCut, read_codex_turn_failure_cause,
};
use crate::delivery::frames::{
    CodexFrameDelivery, CodexFrameDispatch, CodexPromptHookRun, CodexRunMove, CodexTurnEnding,
    CodexTurnMove, CodexTurnRun, read_turn_ending, report_unattributed,
};
use crate::delivery::memory::{
    CodexTurnErrorReading, read_codex_error_kind, read_codex_error_message,
};
use crate::delivery::notices::release_reroute;
use crate::delivery::reviewer::end_codex_review_turn;
use crate::delivery::rows::{CodexRow, CodexRowDelivery, CodexRowRun};
use crate::run::routes::CodexRunBinding;
use crate::run::start::record::add_run_turn;
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};
use crate::turn_evidence::{
    CodexTurnStatus, CodexTurnTerminal, CodexTurnTerminalInput, compose_codex_turn_terminal,
};

/// The hook event whose blocked or stopped run keeps the person's prompt from its turn.
const CODEX_USER_PROMPT_SUBMIT_HOOK: &str = "userPromptSubmit";

/// A `turn/completed` frame: its JSON text, its members and the router's route for it.
pub(super) struct TurnCompletedFrame<'frame> {
    /// The params' JSON text.
    pub(super) params: &'frame str,
    /// The params' members.
    pub(super) members: &'frame Map<String, Value>,
    /// The router's decision for it.
    pub(super) route: ThreadFrameRoute,
}

impl CodexFrameDelivery {
    /// Ends the live safety hold Codex kept on each of the session's turns, which a process exit
    /// leaves with no release, so the run's stream stops showing it.
    pub(crate) async fn end_safety_holds(&self, record: &mut CodexSessionRecord) {
        let holds: Vec<(String, CodexRowRun)> =
            record.delivery.safety_hold_run_by_turn_id.drain().collect();
        for (turn_id, run) in holds {
            self.send_safety_hold(record, &run, &turn_id, false, None)
                .await;
        }
    }

    // A turn opens its execution on the run's binding; a turn whose `turn/start` answer has not
    // arrived yet belongs to the oldest run still starting, since Codex accepts turns in send
    // order.
    pub(super) async fn deliver_turn_started(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        let Some(turn_id) = read_completed_turn_id(members) else {
            return;
        };
        let Some(thread_id) = read_non_empty_string(members, "threadId") else {
            return;
        };
        if thread_id != record.thread_id {
            // A helper's conversation: a resting one opens its next own run, clearing a token-limit
            // stop first, and one still stopped alone runs no further turn.
            self.start_next_own_run(record, thread_id).await;
            self.dependencies
                .stopped_helpers
                .interrupt_started_turn(record, thread_id, &turn_id);
            return;
        }
        // A new turn ends the hold of the one before it.
        let ended_holds: Vec<String> = record
            .delivery
            .safety_hold_run_by_turn_id
            .keys()
            .filter(|held| **held != turn_id)
            .cloned()
            .collect();
        for held in ended_holds {
            self.end_safety_hold(record, &held).await;
        }
        if record.active_turn_run(&turn_id).is_none()
            && !record.is_turn_settled(&turn_id)
            && !record.delivery.is_turn_taken_by_no_run(&turn_id)
            && let Some(starting) = record.delivery.starting_turns.pop_front()
        {
            add_run_turn(
                &self.dependencies.run_routes,
                record,
                turn_id.clone(),
                starting.run_id,
                starting.opening,
            );
        }
        self.open_started_turn(record, &turn_id).await;
    }

    /// Opens the started turn `turn_id` on the run that holds it: its run epoch given, then its
    /// execution and its numbered turn opened, once. A turn no run holds is reported unattributed.
    pub(crate) async fn open_started_turn(&self, record: &mut CodexSessionRecord, turn_id: &str) {
        let Some(turn_run) = self.turn_run_for(record, turn_id) else {
            report_unattributed(record, TURN_STARTED_METHOD, Some(turn_id));
            return;
        };
        record
            .delivery
            .assign_turn_epoch(turn_id, || self.mint_turn_epoch());
        self.open_turn(record, turn_id, &turn_run).await;
    }

    // The turn's end: rows still held for their start go out, a switch still waiting for its
    // sentence goes without one, the reviewer's warning on a turn it stopped is flagged, and a
    // live turn's run ends through the terminal gate, as does a pause's turn that failed by itself.
    // A held continuation's end is written as the daemon's, its run left live. An interrupted
    // turn's end is written by the run engine, a paused one's by run control, and a retried one's
    // run goes on in the turn the retry sends. The person's compaction's proven turn ends the
    // compaction.
    pub(super) async fn deliver_turn_completed(
        &self,
        record: &mut CodexSessionRecord,
        gate: &mut TerminalEmissionGate,
        frame: TurnCompletedFrame<'_>,
        dispatch: &mut CodexFrameDispatch,
    ) {
        let members = frame.members;
        let Some(thread_id) = read_non_empty_string(members, "threadId").map(str::to_owned) else {
            return;
        };
        let Some(turn_id) = read_completed_turn_id(members) else {
            return;
        };
        // A change its turn's end cut off, an interrupt's among them and a helper's, gets no item
        // end.
        self.settle_open_file_changes_unread(record, Some(&turn_id));
        // A command the turn started that still runs, a helper's included, no longer holds it.
        self.move_unchecked_commands_to_background(
            record,
            Some((thread_id.as_str(), turn_id.as_str())),
        );
        if thread_id != record.thread_id {
            return;
        }
        self.withdraw_ended_turn_asks(record, &thread_id, &turn_id);
        let pieces = record.delivery.streamed_text.end_turn(&turn_id);
        for piece in pieces {
            self.admit_prose_piece(record, &piece.key, piece.text).await;
        }
        let held = record
            .delivery
            .reorder_buffer
            .flush_all(tokio::time::Instant::now());
        self.send_rows(record, held).await;
        if let Some(reroute) = release_reroute(&mut record.delivery, &thread_id) {
            self.send_row(record, reroute).await;
        }
        record.delivery.spawn_calls_by_thread_id.remove(&thread_id);
        let status = read_turn_status(members).and_then(CodexTurnStatus::read);
        let turn_run = self
            .turn_run_for(record, &turn_id)
            .map(|turn_run| CodexTurnRun {
                ending: read_turn_ending(record, &turn_id, turn_run.ending, status),
                ..turn_run
            });
        // A live turn ending interrupted is one Codex itself stopped, since a turn the daemon
        // interrupted reads interrupted or paused.
        let is_stopped_by_codex = status == Some(CodexTurnStatus::Interrupted);
        let stopped_run = turn_run
            .as_ref()
            .filter(|turn_run| turn_run.ending == CodexTurnEnding::Live && is_stopped_by_codex)
            .map(CodexTurnRun::row_run);
        let about_event_id = record
            .delivery
            .started_turn_by_turn_id
            .get(&turn_id)
            .map(|started| started.event_id.clone());
        let flag = end_codex_review_turn(
            &mut record.delivery,
            &thread_id,
            about_event_id,
            Some(&turn_id),
            stopped_run,
        );
        if let Some(flag) = flag {
            self.send_review_flag(record, flag).await;
        }
        let held_tasks = record.delivery.turn_readings.end_turn(&turn_id);
        // An interrupted turn's list goes; it returns with the next turn's own.
        if status == Some(CodexTurnStatus::Interrupted)
            && held_tasks
            && let Some(turn_run) = &turn_run
            && let Ok(provider_turn_id) = ProviderTurnId::new(turn_id.clone())
        {
            dispatch.turn_tasks.push(TurnTasksUpdate {
                run_id: turn_run.run_id,
                turn_id: provider_turn_id,
                tasks: Vec::new(),
            });
        }
        match turn_run {
            None => {
                // The compaction's proven turn is held by no run; its words are read before the
                // turn's memory is forgotten below.
                if !self.end_compaction_turn(record, &turn_id, members) {
                    report_unattributed(record, TURN_COMPLETED_METHOD, Some(&turn_id));
                }
            }
            Some(turn_run) => {
                let answer_steer = record.answer_steer_by_turn_id.remove(&turn_id);
                let is_answer_steer_unechoed = answer_steer.is_some_and(|message_id| {
                    record
                        .unechoed_steers_by_turn_id
                        .get(&turn_id)
                        .is_some_and(|unechoed| unechoed.holds(message_id))
                });
                if turn_run.ending == CodexTurnEnding::Live
                    && !is_answer_steer_unechoed
                    && record.held_continuation_turn_ids.remove(&turn_id)
                {
                    // Ended before the answers' steer was sent: they go in a turn of their own.
                    if answer_steer.is_some() {
                        record.answer_turn_owed_run_ids.insert(turn_run.run_id);
                    }
                    self.end_held_continuation(record, &turn_id, &turn_run)
                        .await;
                } else if turn_run.ending == CodexTurnEnding::Live {
                    // Codex was handed the answers' steer and ended the turn without taking it.
                    if is_answer_steer_unechoed {
                        record.held_continuation_turn_ids.remove(&turn_id);
                        dispatch.continues_given_back.push(turn_run.run_id);
                    }
                    self.deliver_terminal(record, gate, &frame, &turn_id, &turn_run, dispatch)
                        .await;
                } else if turn_run.ending == CodexTurnEnding::Interrupted {
                    self.dependencies
                        .peer_messages
                        .interrupt(record.session_id, turn_run.run_id);
                    self.dependencies.run_routes.forget_run(turn_run.run_id);
                }
                // Read before the turn's memory is forgotten below.
                let turn_end = read_turn_end(record, &turn_id, status, turn_run.ending);
                // A pause's turn that failed by itself leaves nothing to pause; a continue that
                // waited on the pause is refused, so its resume leaves the messages waiting.
                if turn_run.ending == CodexTurnEnding::Live
                    && let Some(run_id) =
                        record.paused_run_id_by_interrupted_turn_id.remove(&turn_id)
                    && let Some(waiting) = record.continues_awaiting_pause.remove(&run_id)
                {
                    let _unheard = waiting
                        .started
                        .send(Err(SteerTurnEndedError { run_id }.into()));
                }
                if turn_run.ending == CodexTurnEnding::Paused {
                    self.dependencies.effects.on_turn_paused(record.session_id);
                }
                dispatch.turns_ended.push(CodexTurnMove {
                    turn_id: turn_id.clone(),
                    run_id: turn_run.run_id,
                    ending: turn_run.ending,
                    turn_end,
                });
            }
        }
        self.end_safety_hold(record, &turn_id).await;
        record.delivery.spent_safety_hold_turn_ids.remove(&turn_id);
        record.delivery.forget_turn(&turn_id);
        record.turn_input_by_turn_id.remove(&turn_id);
    }

    /// Ends a held helper's turn, the `turn/completed` whose params are `turn_params` on its
    /// conversation
    /// `helper_thread_id`, as a held continuation ends: the daemon's end written on the helper's
    /// child run, which stays live and waiting, and its binding and route gone. Answers `false`,
    /// ending nothing, for a turn not marked held or a helper with no bound child run.
    pub(crate) async fn end_held_helper_turn(
        &self,
        record: &mut CodexSessionRecord,
        helper_thread_id: &str,
        turn_params: &Map<String, Value>,
    ) -> bool {
        let Some(turn_id) = read_completed_turn_id(turn_params) else {
            return false;
        };
        let Some(child) = record.delivery.child_run_by_thread_id.get(helper_thread_id) else {
            return false;
        };
        let Some(bound) = &child.bound else {
            return false;
        };
        if !record.held_continuation_turn_ids.remove(&turn_id) {
            return false;
        }
        let turn_run = CodexTurnRun {
            run_id: bound.child_run_id,
            binding: CodexRunBinding {
                session_id: record.session_id,
                binding_id: child.binding_id.clone(),
                agent_id: child.agent_id,
                // The turn opens only to be ended, so it takes no step a bound would count.
                step_bound: None,
            },
            ending: CodexTurnEnding::Live,
        };
        self.end_held_continuation(record, &turn_id, &turn_run)
            .await;
        record.delivery.forget_helper_run_marks(helper_thread_id);
        record
            .delivery
            .child_run_by_thread_id
            .remove(helper_thread_id);
        self.dependencies
            .run_routes
            .retire_helper_run(turn_run.run_id);
        self.settle_open_file_changes_unread(record, Some(&turn_id));
        record.delivery.forget_turn(&turn_id);
        true
    }

    // Codex's safety hold on the session's current live turn, shown once and only until the turn's
    // answer starts: Codex flags it again while the answer streams and never lifts it itself, so
    // the hold ends here, on its answer, its end, the next turn's start or a lifting flag.
    pub(super) async fn deliver_safety_buffering(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        let Some(run) = self.row_run_for(record, members, MODEL_SAFETY_BUFFERING_UPDATED_METHOD)
        else {
            return;
        };
        if members.get("showBufferingUi").and_then(Value::as_bool) != Some(true) {
            self.end_safety_hold(record, &run.turn_id).await;
            return;
        }
        let is_live = self
            .turn_run_for(record, &run.turn_id)
            .is_some_and(|turn_run| turn_run.ending == CodexTurnEnding::Live);
        let is_current = record
            .active_turns
            .last()
            .is_some_and(|(current, _run_id)| *current == run.turn_id);
        let delivery = &record.delivery;
        if !is_live
            || !is_current
            || delivery
                .safety_hold_run_by_turn_id
                .contains_key(&run.turn_id)
            || delivery.spent_safety_hold_turn_ids.contains(&run.turn_id)
        {
            return;
        }
        record
            .delivery
            .safety_hold_run_by_turn_id
            .insert(run.turn_id.clone(), run.row.clone());
        let faster_model = read_non_empty_string(members, "fasterModel");
        self.send_safety_hold(record, &run.row, &run.turn_id, true, faster_model)
            .await;
    }

    /// Ends the turn `turn_id`'s safety hold, lifting it on the run's stream where one shows; a
    /// live turn of the session's own shows none again.
    pub(in crate::delivery) async fn end_safety_hold(
        &self,
        record: &mut CodexSessionRecord,
        turn_id: &str,
    ) {
        // Only a live turn is remembered, since only its end forgets it; a turn already
        // remembered takes no new copy of its id.
        if record.active_turn_run(turn_id).is_some()
            && !record.delivery.spent_safety_hold_turn_ids.contains(turn_id)
        {
            record
                .delivery
                .spent_safety_hold_turn_ids
                .insert(turn_id.to_owned());
        }
        if let Some(run) = record.delivery.safety_hold_run_by_turn_id.remove(turn_id) {
            self.send_safety_hold(record, &run, turn_id, false, None)
                .await;
        }
    }

    /// A turn that ended answers no ask it held: their cards are withdrawn, its corrections
    /// dropped.
    pub(in crate::delivery) fn withdraw_ended_turn_asks(
        &self,
        record: &CodexSessionRecord,
        thread_id: &str,
        turn_id: &str,
    ) {
        // With no connection the asks it held were already let go of and withdrawn.
        if let Ok(connection) = record.service.connection() {
            for forgotten in connection.forget_held_requests_of_turn(thread_id, turn_id) {
                self.dependencies.effects.withdraw_ask(
                    record.session_id,
                    &record.provider_account_id,
                    &forgotten.request_id,
                    forgotten.ask_kind,
                );
            }
        }
        self.dependencies
            .effects
            .forget_turn_asks(record.session_id, turn_id);
    }

    // Codex resolved an ask. One still held, which Codex settled itself (such as at a turn's
    // interrupt), is let go of with no answer sent and its card withdrawn. One the daemon answered
    // is let go of by its answer's guard once the answer is sent, normally before this
    // notification arrives, so nothing changes for it here.
    pub(super) fn forget_resolved_request(
        &self,
        record: &CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        let Some(request_id) = members.get("requestId") else {
            return;
        };
        let request_id = match request_id {
            Value::String(request_id) => request_id.clone(),
            Value::Number(request_id) => request_id.to_string(),
            Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => return,
        };
        let ask_kind = record
            .service
            .connection()
            .ok()
            .and_then(|connection| connection.forget_held_request(&request_id));
        if let Some(ask_kind) = ask_kind {
            self.dependencies.effects.withdraw_ask(
                record.session_id,
                &record.provider_account_id,
                &request_id,
                ask_kind,
            );
        }
    }

    /// An `error` frame: one Codex retries files the retried request's row on the turn's run; one
    /// it will not retry is kept as the turn's final error.
    pub(super) async fn deliver_turn_error(
        &self,
        record: &mut CodexSessionRecord,
        members: &Map<String, Value>,
    ) {
        if !note_turn_error(record, members) {
            return;
        }
        let Some(run) = self.row_run_for(record, members, ERROR_METHOD) else {
            return;
        };
        self.send_row(record, codex_request_retry(members, &run.row))
            .await;
    }

    // Opens the turn's execution and its numbered turn on the run, once, with the message that
    // opened it where a `turn/start` carried one; the start's later messages, which Codex took as
    // the turn started and never echoes, land right after it in send order.
    async fn open_turn(
        &self,
        record: &mut CodexSessionRecord,
        turn_id: &str,
        turn_run: &CodexTurnRun,
    ) {
        if record
            .delivery
            .started_turn_by_turn_id
            .contains_key(turn_id)
        {
            return;
        }
        let boundary = InboundDelivery::TurnBoundary {
            binding_id: turn_run.binding.binding_id.clone(),
        };
        self.send(record, boundary, TURN_STARTED_METHOD).await;
        let opening = record
            .delivery
            .turn_opening_by_turn_id
            .get(turn_id)
            .cloned();
        match self
            .dependencies
            .engine
            .start_turn(
                turn_run.run_id,
                ProviderTurnId::new(turn_id.to_owned()).ok(),
                turn_run.binding.step_bound,
                opening.as_ref().and_then(|opening| opening.opening),
            )
            .await
        {
            Ok(Some(started)) => {
                let turn_number = started.turn_number;
                record
                    .delivery
                    .started_turn_by_turn_id
                    .insert(turn_id.to_owned(), started);
                for message_id in opening.map_or_default(|opening| opening.later) {
                    // `thread/revert` cuts before a whole turn and nowhere inside one.
                    let steered = InboundDelivery::TurnSteered {
                        binding_id: turn_run.binding.binding_id.clone(),
                        turn_number,
                        message_id,
                        cut_group_start: Some(CutGroupStart::TurnOpening),
                    };
                    self.send(record, steered, TURN_STARTED_METHOD).await;
                }
            }
            // The run ended before its turn opened, so the turn has no run to number it.
            Ok(None) => report_unattributed(record, TURN_STARTED_METHOD, Some(turn_id)),
            Err(error) => CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: Some(record.provider_account_id.clone()),
                port: CodexDeliveryPort::TurnStart,
                session_id: Some(record.session_id),
                error,
            }
            .report(),
        }
    }

    // Ends the held continuation `turn_id` as the daemon's restart cut it, the end the cut turns
    // before it got, never as Codex's, which would end its run while the person's answer is owed;
    // the run's deliveries' binding goes, as an interrupted turn's does. A failed write is logged.
    async fn end_held_continuation(
        &self,
        record: &mut CodexSessionRecord,
        turn_id: &str,
        turn_run: &CodexTurnRun,
    ) {
        self.open_turn(record, turn_id, turn_run).await;
        let turn_number = record
            .delivery
            .started_turn_by_turn_id
            .get(turn_id)
            .map(|started| started.turn_number);
        if let Some(turn_number) = turn_number {
            let ended = self
                .dependencies
                .engine
                .record_daemon_turn_end(
                    turn_run.run_id,
                    turn_number,
                    TurnOutcome::Interrupted(Some(TurnEndCause::DaemonRestart)),
                )
                .await;
            if let Err(error) = ended {
                tracing::warn!(
                    session_id = %record.session_id,
                    run_id = %turn_run.run_id,
                    error = &*error as &(dyn std::error::Error + 'static),
                    "a held codex continuation's end could not be written"
                );
            }
        }
        self.dependencies.run_routes.forget_run(turn_run.run_id);
    }

    async fn deliver_terminal(
        &self,
        record: &mut CodexSessionRecord,
        gate: &mut TerminalEmissionGate,
        frame: &TurnCompletedFrame<'_>,
        turn_id: &str,
        turn_run: &CodexTurnRun,
        dispatch: &mut CodexFrameDispatch,
    ) {
        self.open_turn(record, turn_id, turn_run).await;
        let Some(turn_number) = record
            .delivery
            .started_turn_by_turn_id
            .get(turn_id)
            .map(|started| started.turn_number)
        else {
            return;
        };
        let turn_error = frame
            .members
            .get("turn")
            .and_then(|turn| read_codex_error_kind(turn.get("error")));
        let final_error = record.delivery.final_error_by_turn_id.get(turn_id).cloned();
        let error_kind = turn_error.or_else(|| {
            final_error
                .as_ref()
                .and_then(|error| error.error_kind.clone())
        });
        let is_too_long = error_kind.as_deref() == Some(CODEX_CONTEXT_WINDOW_EXCEEDED_ERROR);
        let failure_cause = if is_too_long {
            None
        } else {
            read_codex_turn_failure_cause(
                record,
                turn_id,
                error_kind.as_deref(),
                &self.dependencies.provider_accounts,
            )
            .await
        };
        let input = CodexTurnTerminalInput {
            params: frame.params,
            structured_output: record.delivery.take_structured_output(turn_id),
            run_id: turn_run.run_id,
            turn_epoch: record
                .delivery
                .assign_turn_epoch(turn_id, || self.mint_turn_epoch()),
            turn_number,
            route: frame.route.clone(),
            failure_cause,
            fallback_detail: final_error.and_then(|error| read_provider_words(&error.message)),
        };
        let Some(terminal) = compose_codex_turn_terminal(input, gate, &mut self.lock_diagnostics())
        else {
            return;
        };
        // A turn too long for the model's window is cut out of the conversation before its
        // failure is sent, and the failure says whether the cut landed. The refusal is written
        // first, so a run that ends any other way, a restart's settle among them, still has the
        // turn cut and handed back.
        if is_too_long && matches!(&terminal.change.entry, RunStateEntry::Failed { .. }) {
            let refusal = InboundDelivery::RunMarker {
                binding: DeliveryBinding {
                    binding_id: turn_run.binding.binding_id.clone(),
                    operation: None,
                },
                marker: RunMarker::ContextWindowExceeded {
                    run_id: turn_run.run_id,
                    cut_target_id: FreeFormText::new(turn_id.to_owned()).ok(),
                },
            };
            self.send(record, refusal, TURN_COMPLETED_METHOD).await;
            dispatch.window_cut = Some(Box::new(CodexWindowCut {
                thread_id: record.thread_id.clone(),
                turn_id: turn_id.to_owned(),
                binding_id: turn_run.binding.binding_id.clone(),
                opening: record
                    .delivery
                    .turn_opening_by_turn_id
                    .get(turn_id)
                    .and_then(|turn| turn.opening),
                terminal,
            }));
            return;
        }
        self.send_terminal(
            record,
            turn_id,
            turn_run.binding.binding_id.clone(),
            terminal,
            dispatch,
        )
        .await;
    }

    /// Sends a run's end once the conversation has settled, then retires its route.
    pub(crate) async fn send_terminal(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
        binding_id: RuntimeBindingId,
        terminal: CodexTurnTerminal,
        dispatch: &mut CodexFrameDispatch,
    ) {
        self.dependencies
            .peer_messages
            .end_turn(record.session_id, &terminal.change);
        let run_id = terminal.change.run_id;
        let to = terminal.change.entry.state();
        let lifecycle = InboundDelivery::RunLifecycle {
            binding: DeliveryBinding {
                binding_id,
                operation: Some(DeliveryOperation {
                    correlation_key: turn_id,
                    is_opening: false,
                }),
            },
            change: terminal.change,
            turn_end: Some(terminal.turn_end),
            is_daemon_interrupt_end: false,
        };
        self.send(record, lifecycle, TURN_COMPLETED_METHOD).await;
        dispatch.run_moves.push(CodexRunMove { run_id, to });
        self.dependencies.run_routes.forget_run(run_id);
    }

    async fn send_safety_hold(
        &self,
        record: &CodexSessionRecord,
        run: &CodexRowRun,
        turn_id: &str,
        is_active: bool,
        faster_model: Option<&str>,
    ) {
        let Ok(turn_id) = ProviderTurnId::new(turn_id.to_owned()) else {
            return;
        };
        let state = RunSafetyBufferingUpdatedPayload {
            session_id: run.session_id,
            run_id: run.run_id,
            turn_id,
            active: is_active,
            faster_model: faster_model.and_then(|model| {
                FreeFormText::<PROVIDER_WIRE_TOKEN_MAX_LEN>::new(model.to_owned()).ok()
            }),
        };
        let delivery = InboundDelivery::LiveRunState {
            binding: DeliveryBinding {
                binding_id: run.binding_id.clone(),
                operation: None,
            },
            state,
        };
        self.send(record, delivery, MODEL_SAFETY_BUFFERING_UPDATED_METHOD)
            .await;
    }
}

/// The compaction-wait key: session and thread together, since a fork or superseding resume moves
/// the thread and a session-only key would settle on the replacement's compaction item.
/// NUL-joined, since every bounded string on this leg refuses NUL.
pub(crate) fn codex_compaction_wait_key(record: &CodexSessionRecord, thread_id: &str) -> String {
    format!("{}\u{0}{thread_id}", record.session_id)
}

/// A `hook/completed` of a `userPromptSubmit` hook handler, of any status, with a blocking or
/// stopping handler's words; a frame with no `run.id` is dropped.
pub(super) fn read_prompt_hook_run(
    members: &Map<String, Value>,
    dispatch: &mut CodexFrameDispatch,
) {
    let Some(run) = members.get("run").and_then(Value::as_object) else {
        return;
    };
    if run.get("eventName").and_then(Value::as_str) != Some(CODEX_USER_PROMPT_SUBMIT_HOOK) {
        return;
    }
    let Some(run_id) = read_non_empty_string(run, "id") else {
        return;
    };
    let status = run.get("status").and_then(Value::as_str);
    dispatch.prompt_hook_runs.push(CodexPromptHookRun {
        turn_id: read_non_empty_string(members, "turnId").map(str::to_owned),
        run_id: run_id.to_owned(),
        is_blocked: status == Some("blocked"),
        is_stopped: status == Some("stopped"),
        words: read_hook_stop_words(run).unwrap_or_default(),
    });
}

/// The words of a hook run, a `hook/completed`'s `run`, that blocked or stopped what it ran on:
/// its entries' text, else its status message, possibly none; `None` for any other status.
pub(crate) fn read_hook_stop_words(run: &Map<String, Value>) -> Option<Vec<String>> {
    let status = run.get("status").and_then(Value::as_str);
    if status != Some("blocked") && status != Some("stopped") {
        return None;
    }
    let mut words: Vec<String> = run
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    if words.is_empty()
        && let Some(message) = read_non_empty_string(run, "statusMessage")
    {
        words.push(message.to_owned());
    }
    Some(words)
}

// An error Codex retries marks the turn retried; one it will not retry is the turn's final error,
// its message kept with any credential it quotes masked. Answers whether Codex retries the request.
fn note_turn_error(record: &mut CodexSessionRecord, members: &Map<String, Value>) -> bool {
    let Some(turn_id) = read_non_empty_string(members, "turnId") else {
        return false;
    };
    let error = members.get("error");
    if members.get("willRetry").and_then(Value::as_bool) == Some(true) {
        record.delivery.retried_turn_ids.insert(turn_id.to_owned());
        return true;
    }
    let message = read_codex_error_message(error).unwrap_or_default();
    record.delivery.final_error_by_turn_id.insert(
        turn_id.to_owned(),
        CodexTurnErrorReading {
            message: scrub_credentials(message),
            error_kind: read_codex_error_kind(error),
        },
    );
    false
}

// The `usage.apiRequest.retried` row of an error Codex retries, on the turn's run, its kind read
// from Codex's error arm.
fn codex_request_retry(members: &Map<String, Value>, run: &CodexRowRun) -> CodexRowDelivery {
    let error_kind = match read_codex_error_kind(members.get("error")).as_deref() {
        Some("unauthorized") => ApiRetryErrorKind::AuthenticationFailed,
        Some(CODEX_RATE_LIMIT_EXCEEDED_ERROR | CODEX_USAGE_LIMIT_EXCEEDED_ERROR) => {
            ApiRetryErrorKind::RateLimit
        }
        Some("serverOverloaded") => ApiRetryErrorKind::Overloaded,
        Some("internalServerError") => ApiRetryErrorKind::ServerError,
        Some("badRequest") => ApiRetryErrorKind::InvalidRequest,
        Some(_) | None => ApiRetryErrorKind::Unknown,
    };
    CodexRowDelivery {
        binding_id: run.binding_id.clone(),
        operation: None,
        row: CodexRow::Late(LateAppendableRow::UsageApiRequestRetried(
            UsageApiRequestRetriedPayload {
                session_id: run.session_id,
                run_id: Some(run.run_id),
                provider: DESCRIPTOR.provider_id(),
                error_kind,
                retry_delay_ms: None,
                attempt: None,
                source_epoch: None,
                source_position: None,
            },
        )),
        body: None,
        method: ERROR_METHOD,
    }
}

/// The `turn.id` a turn frame names.
fn read_completed_turn_id(members: &Map<String, Value>) -> Option<String> {
    members
        .get("turn")
        .and_then(Value::as_object)
        .and_then(|turn| read_non_empty_string(turn, "id"))
        .map(str::to_owned)
}

/// The `turn.status` a turn frame names.
fn read_turn_status(members: &Map<String, Value>) -> Option<&str> {
    members.get("turn")?.get("status")?.as_str()
}

// The end a turn that moves no run reported, numbered as its start was; `None` for a turn never
// numbered or a status that ends nothing.
fn read_turn_end(
    record: &CodexSessionRecord,
    turn_id: &str,
    status: Option<CodexTurnStatus>,
    ending: CodexTurnEnding,
) -> Option<ProviderTurnEnd> {
    let cause = match ending {
        CodexTurnEnding::Live => return None,
        CodexTurnEnding::Paused => Some(TurnEndCause::Pause),
        CodexTurnEnding::Retried => Some(TurnEndCause::ModelRetry),
        CodexTurnEnding::Interrupted => None,
    };
    let turn_number = record
        .delivery
        .started_turn_by_turn_id
        .get(turn_id)?
        .turn_number;
    let outcome = match status? {
        CodexTurnStatus::Completed => TurnOutcome::Completed,
        CodexTurnStatus::Interrupted => TurnOutcome::Interrupted(cause),
        CodexTurnStatus::Failed => TurnOutcome::Failed(None),
        CodexTurnStatus::InProgress => return None,
    };
    Some(ProviderTurnEnd {
        turn_number,
        outcome,
    })
}

#[cfg(test)]
mod tests;
