//! A turn's opening and its end on the session's task. The first frame of a run's turn opens and
//! numbers it, and the messages of its run taken while no turn of it was open land right after, its
//! opening aside; the turn-ending lead `result` composes its end, passes the session's terminal
//! gate once per turn, and is delivered, held while the daemon's own end of the run is not certain,
//! carried while a steer of the run waits for the turn Claude Code starts with it, kept for the cut
//! of a turn too long for the window, which has it delivered once answered, or written as a turn
//! end alone where it moves no run. An end the run engine could not take is followed by a failed
//! end, so no run is left open.

use std::collections::HashSet;

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::events::CutGroupStart;
use sidekicks_contracts::run::failure_cause::{TooLongTurnCutFailure, TooLongTurnCutFailureCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::port::usage_sink::QuotaReport;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, RunMarker};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_provider::terminal_emission_gate::{TerminalEmissionDecision, TerminalRunFrame};
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use super::taken_messages::batch_landings;
use super::{
    ClaudeDeliveryStream, ClaudeSessionStream, bound, is_too_long_for_window, report_engine_failure,
};
use crate::DESCRIPTOR;
use crate::delivery::run_readings::{
    ClaudeEndedAs, ClaudeOpenTurn, ClaudeTooLongRun, ClaudeTurnEndDelivery,
};
use crate::delivery::turn_end::{
    ClaudeTurnEndMarks, compose_claude_turn_end, notification_run, too_long_cut_failure,
};
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::hooks::peer_send::ClaudeTurnSenders;
use crate::rate_limit_windows::{
    ClaudeRequestAllowance, blocks_automatic_recap, read_claude_quota_windows,
};
use crate::run::routes::{ClaudeBoundRun, ClaudeTurnOpener};

impl ClaudeDeliveryStream {
    // The first frame of a run's turn opens it: an interrupt still held answered as taken, the
    // continued run's report, the boundary, then the turn numbered under the uuid of the user
    // message that opened it, the readings of the turn before emptied. The run's other messages
    // taken before it opened rode that command with it, so the turn opens at the first of them all
    // in send order and the others land after its start naming that first one; an opening the
    // daemon made, a review's, stays the turn's opening and the person's messages land after it
    // naming it. A turn Claude Code started itself with the messages it kept opens at none of
    // them, and they land after its start as one batch. Every other run's are dropped. The run's
    // messages written before the turn opened and not yet reported taken are awaited as members
    // of the same command, which land when reported naming where its group begins.
    pub(super) async fn open_turn(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        is_model_frame: bool,
    ) {
        let routes = &self.dependencies.routes;
        {
            let readings = session.lock();
            // A helper's lifecycle and the session's status can arrive between agent turns.
            // Only model work or its result opens another turn while we hold the last answer.
            if readings
                .turn
                .as_ref()
                .is_some_and(|turn| turn.run_id == lead.run_id)
                || (session.is_independent_agent
                    && !is_model_frame
                    && readings.carried_ends.contains_key(&lead.run_id))
            {
                return;
            }
        }
        let (opening_uuid, opening, is_daemons_opening, awaited_members) = {
            let mut prompts = session.lock_prompts();
            let (opening_uuid, opening) = match prompts.take_turn_opening(session.session_id) {
                Some((uuid, item)) => (Some(uuid), item),
                None => (None, None),
            };
            let is_daemons_opening = opening_uuid
                .as_deref()
                .is_some_and(|uuid| prompts.take_daemon_opening(session.session_id, uuid));
            let awaited_members: Vec<QueueItemId> = prompts
                .untaken_for(session.session_id, lead.run_id)
                .filter(|uuid| Some(*uuid) != opening_uuid.as_deref())
                .filter_map(|uuid| prompts.item_id(session.session_id, uuid))
                .collect();
            (opening_uuid, opening, is_daemons_opening, awaited_members)
        };
        let turn_id = opening_uuid
            .clone()
            .and_then(|uuid| ProviderTurnId::new(uuid).ok());
        let has_opening = opening_uuid.is_some();
        let (interrupted, continues, taken, arrivals, peers_only) = {
            let mut readings = session.lock();
            if !session.is_independent_agent {
                readings.carried_ends.remove(&lead.run_id);
            }
            // Claude Code started its next turn with the steers it kept, so the interrupt took; a
            // turn too long for the window held for it waits for the interrupt's answer, which
            // has it cut.
            let is_held_for_interrupt =
                readings
                    .daemon_ended
                    .get(&lead.run_id)
                    .is_some_and(|marked| {
                        marked.is_for_interrupt
                            && marked
                                .held
                                .as_ref()
                                .is_some_and(|held| held.end.too_long_message().is_none())
                    });
            let interrupted = is_held_for_interrupt
                .then(|| readings.settle_interrupted_daemon_end(routes, lead.run_id))
                .flatten();
            let continues = readings.take_continuable_run(routes, lead.run_id);
            let taken: Vec<QueueItemId> = std::mem::take(&mut readings.taken_without_turn)
                .into_iter()
                .filter(|taken| taken.run_id == lead.run_id && Some(taken.message_id) != opening)
                .map(|taken| taken.message_id)
                .collect();
            let arrivals = readings.peer_turn.open(lead.run_id);
            readings.has_turn_message = has_opening || !taken.is_empty() || !arrivals.is_empty();
            readings.turn = Some(ClaudeOpenTurn {
                run_id: lead.run_id,
                binding_id: lead.binding_id.clone(),
                turn_number: None,
                opening: opening_uuid,
                has_input: continues || readings.has_turn_message,
                awaited_members,
                group_start: None,
            });
            readings.failed_call_words.clear();
            readings.helper_resumes.clear_message_calls();
            readings.event_ids_by_message_key.clear();
            readings.counted_step_messages.clear();
            readings.streamed_blocks.open_turn();
            readings.refusal = None;
            readings.is_goal_check_capped = false;
            readings.turn_readings.open(lead.run_id, turn_id.clone());
            (
                interrupted,
                continues,
                taken,
                arrivals,
                readings.peer_turn.peers_only(),
            )
        };
        if let Some(interrupted) = interrupted {
            self.deliver_turn_end(session, lead.run_id, interrupted)
                .await;
        }
        if continues {
            let delivery = InboundDelivery::RunContinued {
                binding: bound(lead),
                run_id: lead.run_id,
            };
            self.send(session, delivery, None).await;
        }
        let boundary = InboundDelivery::TurnBoundary {
            binding_id: lead.binding_id.clone(),
        };
        self.send(session, boundary, None).await;
        // A queue item's id is minted as the person sends it, so the ids sort in send order.
        let mut members = taken;
        if !is_daemons_opening {
            members.extend(opening);
        }
        members.sort_unstable();
        // A turn the daemon made keeps its opening; one Claude Code started itself with the
        // messages it kept has none.
        let opened_at = if is_daemons_opening || opening.is_none() {
            opening
        } else {
            members.first().copied()
        };
        // Where the command's group begins, which its members reported after the start name too:
        // a turn the daemon made at its opening, any other at the first of its members.
        let group_start = if is_daemons_opening {
            Some(CutGroupStart::TurnOpening)
        } else {
            members
                .first()
                .map(|first| CutGroupStart::Message { message_id: *first })
        };
        let started = match self
            .dependencies
            .engine
            .start_turn(lead.run_id, turn_id, session.step_bound, opened_at)
            .await
        {
            Ok(started) => started,
            Err(error) => {
                report_engine_failure(session, "a turn's start", &*error);
                None
            }
        };
        if let Some(turn) = session.lock().turn.as_mut()
            && turn.run_id == lead.run_id
        {
            turn.turn_number = started.as_ref().map(|started| started.turn_number);
            turn.group_start.clone_from(&group_start);
        }
        let peer_turn_number = started
            .as_ref()
            .filter(|_| peers_only && !has_opening && members.is_empty())
            .map(|started| started.turn_number);
        crate::delivery::peer_arrival::publish_peer_arrivals(
            &self.dependencies.session_message_readings,
            arrivals,
            peer_turn_number,
        );
        // A turn its run ended as it opened has no number to land them in.
        let Some(started) = started else {
            return;
        };
        // Claude Code merged them into one command, which its cut finds only whole.
        let landings: Vec<InboundDelivery> = if is_daemons_opening {
            members
                .into_iter()
                .map(|message_id| InboundDelivery::TurnSteered {
                    binding_id: lead.binding_id.clone(),
                    turn_number: started.turn_number,
                    message_id,
                    cut_group_start: group_start.clone(),
                })
                .collect()
        } else {
            // The first lands nothing where the turn opened at it.
            batch_landings(&lead.binding_id, started.turn_number, members)
                .into_iter()
                .skip(usize::from(opened_at.is_some()))
                .collect()
        };
        for steered in landings {
            self.send(session, steered, None).await;
        }
    }

    // A frame belongs only to the sign-in the process opened.
    pub(super) async fn record_quota_windows(
        &self,
        session: &ClaudeSessionStream,
        lead: Option<&ClaudeBoundRun>,
        members: &Map<String, Value>,
    ) {
        let account = session.provider_account_id();
        let Some(generation) = session.permission_mode().launch_generation(&account) else {
            return;
        };
        let model = self
            .dependencies
            .usage_probe_models
            .model_of(&account, generation);
        {
            let mut readings = session.lock();
            if let Some(lead) = lead
                && readings.turn.as_ref().is_some_and(|turn| {
                    turn.run_id == lead.run_id && turn.binding_id == lead.binding_id
                })
            {
                readings.turn_readings.allowance.observe(
                    members,
                    &account,
                    generation,
                    model.as_deref(),
                );
                if blocks_automatic_recap(members) {
                    session.account().block_recap(&account, lead.run_id);
                }
            }
        }
        let Some(sink) = self.dependencies.usage.port() else {
            return;
        };
        let windows = read_claude_quota_windows(members, model.as_deref());
        if let Err(error) = sink
            .record_quota_windows(
                DESCRIPTOR.provider_id(),
                account,
                QuotaReport::push(generation, windows),
            )
            .await
        {
            report_engine_failure(session, "the quota windows", &*error);
        }
    }

    // The turn's end, through the gate once per turn: the calls a resume rebuilt that no list has
    // left out and the process has not restored end with the process first, every file-tool call
    // still open settles unread, what streamed and what the buffer holds go out next, the
    // reviewer's blocks are captured at Reviewed, and the composed end is delivered, held, carried,
    // kept for the cut of a turn too long for the window, or written alone. Answers the run whose
    // turn did not fit even after compaction, whose failure waits for that cut.
    pub(super) async fn end_turn(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        frame: &Value,
        kind: &ClaudeWireFrameKind,
        route: ThreadFrameRoute,
        is_reviewed: bool,
    ) -> Option<RunId> {
        let unrestored = {
            let mut readings = session.lock();
            let restored = readings.restored_calls.take_all();
            readings
                .tool_server_tasks
                .end_unrestored(restored.iter().map(String::as_str))
        };
        self.close_held_calls(session, unrestored, "result").await;
        session
            .file_tool_writes
            .settle_all_unread(session.session_id);
        // Read to the file's end first, so an outcome written just before the `result` counts.
        let has_goal_record = self.read_goal_records(session).await;
        let (open_turn, run_version, pieces, released, failed_call_words) = {
            let mut readings = session.lock();
            let open_turn = readings
                .turn
                .take()
                .filter(|turn| turn.run_id == lead.run_id);
            let turn_number = open_turn.as_ref().and_then(|turn| turn.turn_number);
            // A turn the engine numbered settles under its number, and one it could not number
            // under a version of its own past every number, so a run's later turn is never taken
            // for one already settled; an end with no turn open settles under 0.
            let run_version = match (&open_turn, turn_number) {
                (_, Some(turn_number)) => turn_number.get(),
                (Some(_), None) => session.unnumbered_turn_version(),
                (None, None) => 0,
            };
            // A block the turn left unfinished keeps what streamed of it.
            let pieces = readings.streamed_blocks.end_turn(lead.run_id);
            // A message replayed before the next turn's start belongs to that turn.
            readings.turn_senders = ClaudeTurnSenders::default();
            readings.has_turn_message = false;
            let released = readings.buffer.flush_all(Instant::now());
            (
                open_turn,
                run_version,
                pieces,
                released,
                readings.failed_call_words.clone(),
            )
        };
        let turn_number = open_turn.as_ref().and_then(|turn| turn.turn_number);
        self.send_pieces(session, &lead.binding_id, pieces).await;
        self.send_rows(session, released, Some("result")).await;
        if is_reviewed {
            self.dependencies.reviewer.capture_result_denials(
                session.session_id,
                lead.run_id,
                frame,
                &failed_call_words,
            );
        }
        // Taken whatever the gate decides, so a pause never outlives the turn it was asked in.
        let (pause_effect, reported_pause) = {
            let mut pauses = lock(&self.dependencies.pauses);
            let effect = pauses.take_lead_pause_effect(&session.session_id);
            (
                effect,
                pauses.reported_lead_pause(&session.session_id).copied(),
            )
        };
        let mut allowance = open_turn
            .as_ref()
            .filter(|turn| turn.binding_id == lead.binding_id)
            .map_or_default(|_| std::mem::take(&mut session.lock().turn_readings.allowance));
        if let Some(account) = allowance.rejected_account()
            && !session.permission_mode().current_login(account).await
        {
            allowance = ClaudeRequestAllowance::default();
        }
        let has_untaken_message = session.lock_prompts().has_untaken_message(lead.run_id);
        let notification = notification_run(frame).filter(|_| {
            failed_call_words.is_empty()
                && !self
                    .dependencies
                    .reviewer
                    .has_denial(session.session_id, lead.run_id)
        });
        let (mut end, reader_carried, marked, holds_too_long_end, intended_close) = {
            let mut readings = session.lock();
            let reader_carried = readings.reader_carried_run.take() == Some(lead.run_id);
            // A run whose turn did not fit the window ends once, as the cut of that turn has its
            // failure delivered, so any other end of it is dropped; while the failure waits, its
            // turn stays open and it keeps the session's turn, so a steer Claude Code starts its
            // own turn with lands in this one.
            let held_for_cut = readings
                .too_long_run
                .as_ref()
                .filter(|too_long| too_long.run_id == lead.run_id)
                .map(|too_long| too_long.failure.is_some());
            // So does a run whose too-long end an unanswered interrupt holds: the `result` of the
            // steer that rode its turn is not the run's end, and the turn stays the session's.
            let is_held_under_interrupt =
                readings
                    .daemon_ended
                    .get(&lead.run_id)
                    .is_some_and(|marked| {
                        marked.is_for_interrupt
                            && !marked.is_confirmed
                            && marked
                                .held
                                .as_ref()
                                .is_some_and(|held| held.end.too_long_message().is_some())
                    });
            if let Some(is_held) = held_for_cut.or(is_held_under_interrupt.then_some(true)) {
                if is_held && readings.turn.is_none() {
                    readings.turn = open_turn;
                }
                drop(readings);
                self.release_reader_carry(lead.run_id, reader_carried, is_held);
                return None;
            }
            let decision = readings.gate.admit_terminal_frame(&TerminalRunFrame {
                run_id: lead.run_id,
                run_version,
                route,
            });
            let TerminalEmissionDecision::Emit { intended_close } = decision else {
                drop(readings);
                // An end the gate drops still ends the turn, so a hold of a turn Claude Code
                // opened goes with it, as one the turn's emitted end lets go.
                if reader_carried {
                    self.dependencies.routes.unbind_run(lead.run_id);
                } else {
                    self.dependencies
                        .routes
                        .release_turn_claude_code_opened(lead.run_id);
                }
                return None;
            };
            // A turn too long for the window that Claude Code ended after it answered the
            // interrupt is still in its conversation, so it is cut and fails as any other.
            let is_interrupted = readings.interrupted_runs.remove(&lead.run_id)
                && !frame.as_object().is_some_and(is_too_long_for_window);
            let marked = readings
                .daemon_ended
                .get(&lead.run_id)
                .map(|marked| (marked.is_for_interrupt, marked.is_confirmed));
            let holds_too_long_end = readings
                .daemon_ended
                .get(&lead.run_id)
                .and_then(|marked| marked.held.as_ref())
                .is_some_and(|held| held.end.too_long_message().is_some());
            if readings.pending_command_notification == Some(lead.run_id) {
                readings.pending_command_notification = None;
            }
            let marks = ClaudeTurnEndMarks {
                previous_output: readings
                    .carried_ends
                    .remove(&lead.run_id)
                    .and_then(|previous| previous.end.into_structured_output()),
                is_interrupted,
                is_held_for_interrupt: marked.is_some_and(|(is_for_interrupt, _)| is_for_interrupt),
                is_intended_close: intended_close,
                is_pause_effect: pause_effect == Some(lead.run_id),
                is_resting_paused: pause_effect.is_none() && reported_pause == Some(lead.run_id),
                refusal: readings.refusal.clone(),
                allowance,
                has_final_retry: open_turn.is_some()
                    && readings.turn_readings.final_retry.take().is_some(),
            };
            let mut end = compose_claude_turn_end(frame, kind, lead.run_id, marks);
            if let Some(native) = notification
                && let Some(child) = readings.helper_resumes.take_notification(native)
                && *kind == ClaudeWireFrameKind::ResultSuccess
                && end.outcome == TurnOutcome::Completed
                && end.change.as_ref().is_some_and(|change| {
                    matches!(
                        change.entry,
                        RunStateEntry::Completed {
                            intended_close: None,
                            structured_output: None
                        }
                    )
                })
                && open_turn.as_ref().is_some_and(|turn| {
                    turn.turn_number.is_some()
                        && turn.binding_id == lead.binding_id
                        && !turn.has_input
                })
                && !has_untaken_message
                && marked.is_none()
            {
                end.outcome = TurnOutcome::CompletedNotification(child);
            }
            // An interrupted turn leaves no task list behind.
            let is_interrupted = end
                .change
                .as_ref()
                .is_some_and(|change| matches!(change.entry, RunStateEntry::Interrupted { .. }));
            if is_interrupted && let Some(tasks) = readings.turn_readings.interrupt() {
                self.publish_turn_tasks(session, tasks);
            }
            (
                end,
                reader_carried,
                marked,
                holds_too_long_end,
                intended_close,
            )
        };
        let peer_turn = std::mem::take(&mut session.lock().peer_turn);
        let publisher = self.dependencies.session_message_readings.port();
        if let Some(publisher) = publisher {
            peer_turn.finish(lead.run_id, end.outcome, frame, publisher.as_ref());
        }
        // Under another cut or an interrupt of the daemon's no cut of this turn is sent now, so its
        // failure, delivered should that cut not land or that interrupt not reach Claude Code,
        // says the conversation still holds it; an interrupt Claude Code answers has it cut.
        if marked.is_some() && end.too_long_message().is_some() {
            end.set_cut_failure(Some(too_long_cut_failure(
                TooLongTurnCutFailureCause::AnotherCutUnderWay,
                None,
            )));
        }
        let goal_ending = self.classify_goal_turn_end(session, frame, &end, has_goal_record);
        self.deliver_goal_ending(session, goal_ending, "result")
            .await;
        let delivery = ClaudeTurnEndDelivery {
            binding_id: lead.binding_id.clone(),
            end: end.clone(),
            turn_number,
        };
        // A turn too long for the window even after compaction is cut out of the conversation
        // before its run fails: the failure waits for that cut's answer, the run keeping its turn
        // open and the session's turn meanwhile. A run whose end the daemon already writes is
        // under a cut or an interrupt of its own. The refusal is written first, so a run that
        // ends any other way, a restart's settle among them, still has the turn cut and handed
        // back; this end is on the session's task, which spawns the cut only once it returns.
        if marked.is_none()
            && let Some(message) = end.too_long_message()
        {
            let marker = RunMarker::ContextWindowExceeded {
                run_id: lead.run_id,
                cut_target_id: FreeFormText::new(message.to_owned()).ok(),
            };
            self.send_marker(session, lead, marker, Some("result"))
                .await;
            {
                let mut readings = session.lock();
                readings.too_long_run = Some(ClaudeTooLongRun::new(lead.run_id, delivery));
                if readings.turn.is_none() {
                    readings.turn = open_turn;
                }
            }
            self.release_reader_carry(lead.run_id, reader_carried, true);
            return Some(lead.run_id);
        }
        // A paused run whose turn Claude Code opened took the turn on the session's task, after
        // the reader may have read this `result` and found nothing of it to release; the turn's
        // end lets that hold go, a no-op where the reader already did.
        if ClaudeEndedAs::of(end.change.as_ref()) == ClaudeEndedAs::Paused && !reader_carried {
            self.dependencies
                .routes
                .release_turn_claude_code_opened(lead.run_id);
        }
        // A turn Claude Code started by itself on a paused run moves no run.
        let Some(change) = &end.change else {
            self.release_reader_carry(lead.run_id, reader_carried, false);
            self.record_turn_end_alone(session, lead.run_id, &delivery)
                .await;
            return None;
        };
        // A steer, a resume's message or an independent agent's background task can start
        // another turn on the same run. Record this turn once and hold its successful end.
        if matches!(change.entry, RunStateEntry::Completed { .. })
            && !intended_close
            && marked.is_none()
            && (has_untaken_message || session.is_agent_busy(lead.run_id))
        {
            self.release_reader_carry(lead.run_id, reader_carried, true);
            self.record_turn_end_alone(session, lead.run_id, &delivery)
                .await;
            session.lock().carried_ends.insert(
                lead.run_id,
                ClaudeTurnEndDelivery {
                    turn_number: None,
                    ..delivery
                },
            );
            return None;
        }
        // The same holds for a run an interrupt stops: Claude Code starts its next turn with the
        // steers the interrupt left it, which the run holds and goes on in. A run whose daemon end
        // is already confirmed, a refusal canceled at an interrupt, has ended and carries nothing.
        let is_confirmed_end = marked.is_some_and(|(_, is_confirmed)| is_confirmed);
        let is_carried = !is_confirmed_end
            && (end.is_daemon_interrupt_end
                || marked.is_some_and(|(is_for_interrupt, _)| is_for_interrupt))
            && has_untaken_message;
        // A turn too long for the window under an interrupt not yet answered, this one or one
        // held before it, keeps the session's turn, since that answer leaves it to be cut; a
        // release or a landed cut lets it go.
        let is_too_long_under_interrupt = !is_confirmed_end
            && marked.is_some_and(|(is_for_interrupt, _)| is_for_interrupt)
            && (holds_too_long_end || end.too_long_message().is_some());
        self.release_reader_carry(
            lead.run_id,
            reader_carried,
            is_carried || is_too_long_under_interrupt,
        );
        let routes = &self.dependencies.routes;
        if let Some((_, is_confirmed)) = marked {
            // The daemon writes this run's end; a turn end is held while that write is uncertain.
            if is_confirmed {
                session.lock().settle_confirmed_daemon_end(
                    routes,
                    lead.run_id,
                    ClaudeEndedAs::of(end.change.as_ref()),
                    is_carried,
                );
                self.record_turn_end_alone(session, lead.run_id, &delivery)
                    .await;
            } else {
                let mut readings = session.lock();
                readings.hold_daemon_turn_end(lead.run_id, delivery, is_carried);
                // A turn too long for the window stays open while the interrupt's answer may
                // leave it to be cut, so a steer Claude Code starts its own turn with lands in it,
                // as it does with no interrupt.
                if is_too_long_under_interrupt && readings.turn.is_none() {
                    readings.turn = open_turn;
                }
            }
            return None;
        }
        session.lock().settle_ended_run(
            routes,
            lead.run_id,
            ClaudeEndedAs::of(end.change.as_ref()),
            is_carried,
        );
        self.deliver_turn_end(session, lead.run_id, delivery).await;
        None
    }

    /// Ends `run_id`, whose turn did not fit the window, with the failure kept for it, once Claude
    /// Code answered that turn's cut; nothing where another end took that failure. A message the
    /// landed cut removed that Claude Code never reported taken is reported taken in the run's
    /// turn first, so it goes back with the turn's others; the landed cut then retires the
    /// session's turn and its sent messages, which the conversation no longer holds.
    pub(super) async fn end_too_long_run(
        &self,
        session: &ClaudeSessionStream,
        run_id: RunId,
        cut_failure: Option<TooLongTurnCutFailure>,
        removed: Vec<String>,
    ) {
        let Some(mut failure) = session.lock().take_too_long_failure(run_id) else {
            return;
        };
        let is_landed = cut_failure.is_none();
        let untaken: Vec<String> = {
            let prompts = session.lock_prompts();
            let untaken: HashSet<&str> = prompts.untaken_for(session.session_id, run_id).collect();
            removed
                .into_iter()
                .filter(|uuid| untaken.contains(uuid.as_str()))
                .collect()
        };
        for uuid in &untaken {
            self.report_taken(session, uuid).await;
        }
        failure.end.set_cut_failure(cut_failure);
        let routes = &self.dependencies.routes;
        session.lock().settle_run_ended_outside_turn(routes, run_id);
        if is_landed {
            routes.retire_run_turn(session.session_id);
            session.lock_prompts().forget_session(session.session_id);
        }
        self.deliver_turn_end(session, run_id, failure).await;
        session.lock().note_too_long_run_ended(run_id);
    }

    // A steer or an independent agent keeps the reader's hold until the stream decides whether
    // the run goes on. A steer written after the reader read the end takes the hold back.
    fn release_reader_carry(&self, run_id: RunId, reader_carried: bool, is_carried: bool) {
        let routes = &self.dependencies.routes;
        match (reader_carried, is_carried) {
            (true, false) => routes.unbind_run(run_id),
            (false, true) => {
                if let Err(refusal) = routes.hold_turn_again(run_id, ClaudeTurnOpener::Daemon) {
                    tracing::debug!(
                        %run_id,
                        ?refusal,
                        "a run that goes on into Claude Code's next turn found its turn taken"
                    );
                }
            }
            (true, true) | (false, false) => {}
        }
    }

    /// Delivers a turn's end on its run; an end the run engine did not take ends the run failed
    /// instead, naming why. Either way the routes then note the end, so a write waiting on the
    /// session's turn tries again.
    pub(super) async fn deliver_turn_end(
        &self,
        session: &ClaudeSessionStream,
        run_id: RunId,
        delivery: ClaudeTurnEndDelivery,
    ) {
        let ClaudeTurnEndDelivery {
            binding_id,
            end,
            turn_number,
        } = delivery;
        let Some(change) = end.change else {
            return;
        };
        let binding = DeliveryBinding {
            binding_id: binding_id.clone(),
            operation: None,
        };
        let outcome = self
            .send(
                session,
                InboundDelivery::RunLifecycle {
                    binding,
                    change,
                    turn_end: turn_number.map(|turn_number| ProviderTurnEnd {
                        turn_number,
                        outcome: end.outcome,
                    }),
                    is_daemon_interrupt_end: end.is_daemon_interrupt_end,
                },
                Some("result"),
            )
            .await;
        if outcome.is_none() {
            self.deliver_unrecorded_turn_end(session, run_id, binding_id)
                .await;
        }
        self.dependencies.routes.note_turn_freed(session.session_id);
    }

    // Ends the run failed where the run engine did not take its turn's end, naming why.
    async fn deliver_unrecorded_turn_end(
        &self,
        session: &ClaudeSessionStream,
        run_id: RunId,
        binding_id: RuntimeBindingId,
    ) {
        tracing::warn!(
            session_id = %session.session_id,
            %run_id,
            "Claude Code ended the run's turn, but the end it reported could not be recorded; the \
             run ends failed"
        );
        let failed = RunStateReport {
            failure_category: Some(RunFailureCategory::ProviderFailure),
            ..RunStateReport::new(
                run_id,
                RunStateEntry::Failed {
                    intended_close: None,
                    failure_cause: None,
                    provider_failure_detail: None,
                    process_exit: None,
                },
            )
        };
        let binding = DeliveryBinding {
            binding_id,
            operation: None,
        };
        self.send(
            session,
            InboundDelivery::RunLifecycle {
                binding,
                change: failed,
                turn_end: None,
                is_daemon_interrupt_end: false,
            },
            None,
        )
        .await;
    }

    // Writes a turn's end that moves no run, so every started turn gets exactly one end.
    async fn record_turn_end_alone(
        &self,
        session: &ClaudeSessionStream,
        run_id: RunId,
        delivery: &ClaudeTurnEndDelivery,
    ) {
        let Some(turn_number) = delivery.turn_number else {
            return;
        };
        let turn_end = ProviderTurnEnd {
            turn_number,
            outcome: delivery.end.outcome,
        };
        if let Err(error) = self
            .dependencies
            .engine
            .record_turn_end(run_id, turn_end)
            .await
        {
            report_engine_failure(session, "a turn's end", &*error);
        }
    }

    /// Releases the last turn's successful end when no pending work can start another turn.
    pub(crate) async fn release_carried_turn(&self, session: &ClaudeSessionStream, run_id: RunId) {
        if session.is_agent_busy(run_id) || session.lock_prompts().has_untaken_message(run_id) {
            return;
        }
        let carried = {
            let mut readings = session.lock();
            if session.is_independent_agent
                && (readings.turn.is_some()
                    || readings.daemon_ended.contains_key(&run_id)
                    || readings.interrupted_runs.contains(&run_id))
            {
                return;
            }
            let Some(carried) = readings.carried_ends.remove(&run_id) else {
                return;
            };
            carried
        };
        // A run that ended meanwhile holds no turn and has nothing left to end.
        if self.dependencies.routes.route_of(run_id).is_none() {
            return;
        }
        self.dependencies.routes.unbind_run(run_id);
        session.lock().settle_ended_run(
            &self.dependencies.routes,
            run_id,
            ClaudeEndedAs::of(carried.end.change.as_ref()),
            false,
        );
        self.deliver_turn_end(session, run_id, carried).await;
    }
}
