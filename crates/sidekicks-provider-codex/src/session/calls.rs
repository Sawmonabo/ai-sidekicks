//! The calls the Codex driver makes on a session's record, each run on the session's task in its
//! place among the session's frames, so no frame and no call ever sees the record half changed.
//! A call that waits on Codex waits only for a reply, which the service's reader answers, never
//! for a frame of its own session, which sits behind it in the same queue.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::run_control::SteerTurnEndedError;
use sidekicks_provider::driver::session_control::SelectedModel;
use tokio::sync::oneshot;

use crate::app_server_protocol::TurnItemsView;
use crate::intervention::CodexSteerTarget;
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::run::control::record::run_codex_run_control_call;
use crate::run::faster_model_retry::{restore_codex_retried_turn, stop_codex_turn_for_retry};
use crate::run::helper_move::{begin_codex_helper_move, settle_codex_helper_move};
use crate::run::start::record::{
    CodexRunCallDependencies, CodexTurnAuthority, CodexTurnBeginAnswer, CodexTurnStartOutcome,
    begin_codex_turn_start, check_turn_authority, settle_codex_turn_start,
};
use crate::run::steer::{register_codex_steer, withdraw_codex_steer};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnEndWaiters, CodexTurnWait};
use crate::service::supervisor::CodexService;
use crate::session::context_reading::CodexSessionContextReadings;
use crate::session::errors::CodexError;
use crate::session::establishment::helpers::restore_reattached_codex_helper;
use crate::session::establishment::resumed_thread::ReopenTarget;
use crate::session::fork::config_change::{fork_codex_model, run_codex_config_fork};
use crate::session::fork::{CodexForkDependencies, move_codex_session_to_fork};
use crate::session::inbound::{
    CodexHelperReopen, CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender,
};
use crate::session::recovery::dropped_turns::drop_codex_turns;
use crate::session::recovery::in_place_resume::{
    reopen_released_codex_helper, resume_codex_session_in_place, take_codex_helper_reopen_waits,
};
use crate::session::rewind::{
    adopt_codex_cut, read_codex_message_turn, record_codex_message_turn, revert_codex_turns,
};
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CodexAppServerConnection;

/// What a session's task holds beside its queue: the record, its routing band, the waits on its
/// turns and its context readings.
pub(crate) struct CodexSessionTask<'task> {
    /// The session's record.
    pub(crate) record: &'task mut CodexSessionRecord,
    /// The session's routing band.
    pub(crate) routing: &'task mut CodexSessionRouting,
    /// The waits on the session's turns, settled after each frame and call.
    pub(crate) waiters: &'task mut CodexTurnEndWaiters,
    /// The session's context readings, whose fixed start each binding and each left conversation
    /// keeps.
    pub(crate) context_readings: &'task CodexSessionContextReadings,
}

/// What the calls act through beside the session's task, shared by every session of the driver.
pub(crate) struct CodexSessionCallDependencies {
    /// What a fork reads and acts through.
    pub(crate) forks: CodexForkDependencies,
    /// What a turn's start acts through on the record.
    pub(crate) runs: CodexRunCallDependencies,
}

/// The exact thread requested by an approval, which can be a resting helper.
pub(super) struct RequestedThread {
    /// The most recent turn observed before checking the approval.
    pub(super) last_turn_id: Option<String>,
    /// The helper has a live run or a turn waiting to be attributed.
    pub(super) helper_turn_in_flight: bool,
    /// Whether the requested conversation is loaded on this service.
    pub(super) loaded: bool,
}

/// What a goal's turn, a rewind, `Allow once`, a helper's reopen and a message's delivery read of
/// a session: the service and connection its conversation is on, the conversation, the state of
/// its turns, and the posture and account a turn the daemon starts on it runs at.
pub(crate) struct CodexSessionReading {
    /// Model used for V3 calls when the accepted thread settings establish one.
    pub(crate) realtime_model: Option<String>,
    /// The saved hooks for the specific conversation being read.
    pub(crate) hook_target: Option<crate::hooks::agents::AgentHookTarget>,
    /// The service, which a reopened helper is registered on.
    pub(crate) service: Arc<CodexService>,
    /// The connection, or why the service has none.
    pub(crate) connection: Result<Arc<CodexAppServerConnection>, CodexError>,
    /// The session's conversation.
    pub(crate) thread_id: String,
    /// Thread-specific state observed on the same queue as the session.
    pub(super) requested: RequestedThread,
    /// Which settled turn and selection an outstanding catalog read still applies to.
    pub(crate) settled_selection: Option<SettledTurnSelection>,
    /// A goal cannot start on this conversation until its pending settings are repaired.
    pub(crate) needs_repair: bool,
    /// Whether a turn runs, starts or still ends, so a turn the daemon starts would fold into it.
    pub(crate) is_turn_in_flight: bool,
    /// A service move must also wait for background work on this record.
    pub(crate) is_move_held: bool,
    /// The runs whose turns are live, one entry per live turn.
    pub(crate) live_turn_runs: Vec<RunId>,
    /// The session's level and roots as they stand now.
    pub(crate) execution_posture: ExecutionPosture,
    /// The account the session's process was admitted against.
    pub(crate) provider_account_id: ProviderAccountId,
}

/// A selection can change on the same thread, even between two turns of one run.
#[derive(PartialEq, Eq)]
pub(crate) struct SettledTurnSelection {
    /// The last turn whose completion the session received.
    pub(crate) turn_id: String,
    /// The conversation holding the selection.
    pub(crate) binding_id: RuntimeBindingId,
    /// The model currently selected on the thread.
    pub(crate) model: String,
}

impl CodexSessionRecord {
    /// The latest turn and model on a bound conversation that has received a turn end.
    pub(crate) fn settled_selection(&self) -> Option<SettledTurnSelection> {
        Some(SettledTurnSelection {
            turn_id: self.settled_turn_ids.back()?.clone(),
            binding_id: self.binding_id.clone()?,
            model: self.thread_settings.model.clone(),
        })
    }
}

/// Runs `call` on the session's task, answering on the call's own reply, and settles the waits
/// the call may have answered. Answers the frames a fork released, which the task applies as it
/// applies a routed frame's.
pub(crate) async fn run_codex_session_call(
    call: CodexSessionCall,
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
) -> CodexRoutedFrames {
    let mut routed = CodexRoutedFrames::default();
    match call {
        CodexSessionCall::RegisterSteer {
            run_id,
            target:
                Some(CodexSteerTarget::Helper {
                    route,
                    pauses,
                    held: paused,
                }),
            held: None,
            message_id,
            content: crate::session::state::CodexSteerContent::Message,
            reply,
        } => {
            let registered = crate::run::steer::helper::register(
                task,
                dependencies,
                run_id,
                *route,
                pauses,
                paused,
                message_id,
            );
            if let Err(Ok(send)) = reply.send(registered) {
                withdraw_codex_steer(task.record, &send.turn_id, message_id);
            }
        }
        CodexSessionCall::RegisterSteer {
            run_id,
            target,
            held,
            message_id,
            content,
            reply,
        } => {
            // Registration captures this very connection and thread for the wire,
            // even if another steer is still waiting for its answer.
            let expected_turn_id = match target {
                Some(CodexSteerTarget::Turn(turn)) => Some(turn),
                Some(CodexSteerTarget::Helper { .. }) => {
                    let _unheard = reply.send(Err(SteerTurnEndedError { run_id }.into()));
                    return routed;
                }
                Some(CodexSteerTarget::Caller(expected)) => {
                    if let Err(error) = super::peer_delivery::CallerChanged::check(
                        expected,
                        &task.record.service,
                        &task.record.thread_id,
                    ) {
                        let _unheard = reply.send(Err(error));
                        return routed;
                    }
                    None
                }
                None => None,
            };
            let untaken = held.as_ref().is_some_and(|target| {
                !target.matches(task.record)
                    || !expected_turn_id
                        .as_ref()
                        .and_then(|turn| task.record.answer_steer_by_turn_id.get(turn))
                        .is_some_and(|answer| {
                            Arc::ptr_eq(answer, &target.answer) && answer.message_id == message_id
                        })
                    || task.record.newest_active_turn_for_run(run_id) != expected_turn_id.as_deref()
            });
            let registered = if untaken {
                Err(SteerTurnEndedError { run_id }.into())
            } else {
                register_codex_steer(task.record, run_id, expected_turn_id, message_id, content)
                    .map(|mut send| {
                        send.held = held;
                        send
                    })
            };
            if let Err(Ok(send)) = reply.send(registered)
                && send.held.is_some()
            {
                withdraw_codex_steer(task.record, &send.turn_id, message_id);
            }
        }
        CodexSessionCall::BeginHelperMove { params, reply } => {
            let _unheard = reply.send(begin_codex_helper_move(task.record, &params));
        }
        CodexSessionCall::SettleHelperMove {
            note_id,
            is_taken,
            reply,
        } => {
            let delivery = &dependencies.forks.delivery;
            settle_codex_helper_move(task.record, delivery, note_id, is_taken).await;
            let _unheard = reply.send(());
        }
        CodexSessionCall::LetGoHelper {
            helper_thread_id,
            reply,
        } => {
            task.routing.let_go_helper(
                task.record,
                &dependencies.forks.delivery.dependencies.stopped_helpers,
                &helper_thread_id,
            );
            let _unheard = reply.send(());
        }
        CodexSessionCall::RestoreHelperMoves {
            moved_helper_thread_ids,
            reply,
        } => {
            dependencies
                .forks
                .delivery
                .restore_helper_moves(task.record, &moved_helper_thread_ids)
                .await;
            let _unheard = reply.send(());
        }
        CodexSessionCall::WithdrawSteer {
            turn_id,
            message_id,
        } => withdraw_codex_steer(task.record, &turn_id, message_id),
        CodexSessionCall::TakeAnswerTurnOwed {
            run_id,
            turn_id,
            target,
            reply,
        } => {
            let record = &mut *task.record;
            let owed = if !target.matches(record) || target.answer.confirmed() {
                false
            } else if record.answer_turn_owed_run_ids.get(&run_id) == Some(&target.answer.hand) {
                record.answer_turn_owed_run_ids.remove(&run_id);
                true
            } else if record.newest_active_turn_for_run(run_id) == Some(turn_id.as_str())
                && record
                    .answer_steer_by_turn_id
                    .get(&turn_id)
                    .is_some_and(|held| Arc::ptr_eq(held, &target.answer))
                && !record.interrupting_turn_ids.contains(&turn_id)
                && task
                    .routing
                    .resumed_delivery_hold
                    .ended(&record.thread_id, &turn_id)
            {
                // The terminal frame will still end the old held turn once.
                // Its answer is already starting, so it owes no further turn.
                record.answer_steer_by_turn_id.remove(&turn_id);
                true
            } else {
                false
            };
            let _unheard = reply.send(owed);
        }
        CodexSessionCall::WaitForTurns { wait, reply } => {
            let _unheard = reply.send(task.waiters.wait(task.record, wait));
        }
        CodexSessionCall::RefreshSkills {
            force_reload,
            reply,
        } => {
            let refreshed = crate::session_pack::refresh_session(
                task.record,
                &dependencies.runs.config_forks,
                &dependencies.forks.services,
                force_reload,
            )
            .await;
            let _unheard = reply.send(refreshed);
        }
        CodexSessionCall::ConfigFork { reply } => {
            let forked = match run_codex_config_fork(task, &dependencies.forks).await {
                Ok((has_forked, released)) => {
                    routed = released;
                    Ok(has_forked)
                }
                Err(error) => Err(error),
            };
            let _unheard = reply.send(forked);
        }
        CodexSessionCall::MoveToFork { params, reply } => {
            let moved = match move_codex_session_to_fork(task, &dependencies.forks, &params).await {
                Ok((moved, released)) => {
                    routed = released;
                    Ok(moved)
                }
                Err(error) => Err(error),
            };
            let _unheard = reply.send(moved);
        }
        CodexSessionCall::PrepareGoal {
            thread_id,
            connection,
            opening,
            is_dispatch,
            reply,
        } => {
            let record = &mut *task.record;
            let checked = async {
                if record.thread_id != thread_id
                    || !Arc::ptr_eq(&record.service.connection()?, &connection)
                {
                    return Err(crate::session::slots::no_live_session_refusal(
                        record.session_id,
                    ));
                }
                let authority = check_turn_authority(
                    record,
                    &dependencies.runs.config_forks,
                    &connection,
                    None,
                    opening.as_ref().map(|(id, delivery)| (*id, delivery)),
                )
                .await?;
                if is_dispatch
                    && matches!(authority, CodexTurnAuthority::Ready)
                    && let Some((run_id, delivery)) = opening
                    && (reply.is_closed() || !delivery.confirm(run_id, &record.running_posture()))
                {
                    return Err(CodexError::TurnWithdrawn { run_id });
                }
                Ok(authority)
            }
            .await;
            let _unheard = reply.send(checked);
        }
        CodexSessionCall::BeginTurnStart { begin, reply } => {
            let run_id = begin.run_id;
            let answer = begin_codex_turn_start(task, &dependencies.runs, *begin).await;
            if let Err(CodexTurnBeginAnswer::Ready(send)) = reply.send(answer) {
                // The request never left this task. Undo its adoption before the next frame.
                let outcome =
                    CodexTurnStartOutcome::NotStarted(CodexError::TurnWithdrawn { run_id });
                let _withdrawn = settle_codex_turn_start(
                    task,
                    &dependencies.runs,
                    run_id,
                    send.accepted,
                    outcome,
                )
                .await;
            }
        }
        CodexSessionCall::SettleTurnStart {
            run_id,
            accepted,
            outcome,
            reply,
        } => {
            let settled =
                settle_codex_turn_start(task, &dependencies.runs, run_id, *accepted, outcome).await;
            let _unheard = reply.send(settled);
        }
        CodexSessionCall::HaltResumed { halt, reply } => {
            if !reply.is_closed() {
                let result = task
                    .routing
                    .resumed_delivery_hold
                    .halt(task.record, &dependencies.runs.run_routes, halt)
                    .await;
                let _unheard = reply.send(result);
            }
        }
        CodexSessionCall::ReleaseResumed {
            binding_id,
            written_items,
            reply,
        } => {
            let released = task
                .routing
                .release_resumed_deliveries(
                    &dependencies.forks.delivery,
                    task.record,
                    &binding_id,
                    written_items,
                )
                .await;
            let _unheard = reply.send(released.map(|frames| {
                routed = frames;
            }));
        }
        CodexSessionCall::ReadClosingHooks { reply } => {
            let _unheard = reply.send(crate::hooks::agents::AgentHookTarget::closing(task.record));
        }
        CodexSessionCall::SelectIdleHelper { target, reply } => {
            let service = &task.record.service;
            let reservation = service.dependencies().switching.lease_opening(service);
            let selected = reservation.map(|lease| {
                dependencies
                    .forks
                    .delivery
                    .select_idle_helper(task, target, lease)
            });
            let _unheard = reply.send(selected);
        }
        CodexSessionCall::ContinueHelper {
            target,
            input,
            reply,
        } => {
            let result = dependencies
                .forks
                .delivery
                .continue_helper(task, &dependencies.runs, &target, input)
                .await;
            let _unheard = reply.send(result);
        }
        CodexSessionCall::FinishHistoryScan {
            connection,
            thread_id,
            reply,
        } => {
            let mut launches = task
                .routing
                .resumed_delivery_hold
                .finish_history_scan(&connection, &thread_id);
            launches.retain(|(child, _)| !task.routing.is_metered_thread(child));
            let _unheard = reply.send(launches);
        }
        CodexSessionCall::ReadSession { thread_id, reply } => {
            let _unheard = reply.send(read_codex_session(task, thread_id.as_deref()));
        }
        CodexSessionCall::ReopenThread {
            thread_id,
            source,
            reply,
        } => {
            let resumed = match task.record.service.connection() {
                Ok(connection)
                    if matches!(&source,
                        CodexHelperReopen::Direct { root, account, connection: selected, .. }
                        if root != &task.record.thread_id
                            || account != &task.record.provider_account_id
                            || !Arc::ptr_eq(selected, &connection)
                    ) =>
                {
                    Err(CodexError::Transport {
                        detail: "The conversation changed before the message could be sent."
                            .to_owned(),
                        cause: None,
                    })
                }
                Ok(connection) => {
                    task.record
                        .reopen_thread(
                            &dependencies.forks.services,
                            &connection,
                            &thread_id,
                            TurnItemsView::NotLoaded,
                            match &source {
                                CodexHelperReopen::Direct { .. } => ReopenTarget::DirectHelper(
                                    dependencies.runs.run_routes.helper_tree(),
                                ),
                                CodexHelperReopen::Restored { role } => {
                                    ReopenTarget::RestoreHelper(role.as_deref())
                                }
                            },
                        )
                        .await
                }
                Err(error) => Err(error),
            };
            if let (Ok(reopened), CodexHelperReopen::Direct { parent, .. }) = (&resumed, source) {
                routed = task
                    .routing
                    .restore_direct_helper(task.record, dependencies, thread_id, parent, reopened)
                    .await;
            }
            let _unheard = reply.send(resumed);
        }
        CodexSessionCall::RunControl(call) => {
            run_codex_run_control_call(call, task.record, &dependencies.runs);
        }
        CodexSessionCall::RestoreHelper {
            helper,
            prior_emitted,
            reopened,
            reply,
        } => {
            routed = restore_reattached_codex_helper(
                task,
                dependencies,
                *helper,
                prior_emitted,
                *reopened,
            )
            .await;
            let _unheard = reply.send(());
        }
        CodexSessionCall::StopTurnForRetry {
            run_id,
            turn_id,
            model,
            reply,
        } => {
            let stop = stop_codex_turn_for_retry(
                task.record,
                &dependencies.runs,
                run_id,
                &turn_id,
                model.as_str(),
            );
            let _unheard = reply.send(stop);
        }
        CodexSessionCall::RestoreRetriedTurn {
            run_id,
            turn_id,
            reply,
        } => {
            let restored =
                restore_codex_retried_turn(task.record, &dependencies.runs, run_id, &turn_id);
            let _unheard = reply.send(restored);
        }
        CodexSessionCall::DropTurns { reply, .. } => {
            task.routing.resumed_delivery_hold.disconnect();
            // The status sink's leg ran on the process that ended, so it ends with the turns.
            task.record.end_mcp_server_status_leg();
            // No change the ended process left open will end.
            dependencies
                .forks
                .delivery
                .settle_open_file_changes_unread(task.record, None);
            // Its turns ended with it, so no command still running holds one.
            dependencies
                .forks
                .delivery
                .move_unchecked_commands_to_background(task.record, None);
            let dropped = drop_codex_turns(task, dependencies);
            dependencies
                .forks
                .delivery
                .end_safety_holds(task.record)
                .await;
            let _unheard = reply.send(dropped);
        }
        CodexSessionCall::ResumeInPlace { resume, reply } => {
            let (result, released) =
                Box::pin(resume_codex_session_in_place(task, dependencies, *resume)).await;
            routed = released;
            let _unheard = reply.send(result);
        }
        CodexSessionCall::TakeHelperReopenWaits { reply } => {
            let _unheard = reply.send(take_codex_helper_reopen_waits(task.record));
        }
        CodexSessionCall::ReopenHelper {
            thread_id,
            service_id,
        } => {
            routed = Box::pin(reopen_released_codex_helper(
                task,
                dependencies,
                &thread_id,
                service_id,
            ))
            .await;
        }
        CodexSessionCall::RevertHelper {
            target,
            apply,
            reply,
        } => {
            let result =
                crate::session::rewind::revert_helper(task, dependencies, &target, apply).await;
            let _unheard = reply.send(result);
        }
        CodexSessionCall::RevertBefore {
            thread_id,
            turn_id,
            reply,
        } => {
            let cut = revert_codex_turns(task, &dependencies.forks, &thread_id, &turn_id)
                .await
                .map(|(landed, released)| {
                    routed = released;
                    landed
                });
            let _unheard = reply.send(cut);
        }
        CodexSessionCall::ReadMessageTurn { message_id, reply } => {
            let _unheard = reply.send(read_codex_message_turn(task.record, &message_id));
        }
        CodexSessionCall::RecordMessageTurn {
            thread_id,
            message_id,
            turn_id,
        } => record_codex_message_turn(task.record, &thread_id, message_id, turn_id),
        CodexSessionCall::AdoptCut {
            thread_id,
            listed_turn_ids,
            message_id,
        } => adopt_codex_cut(task.record, &thread_id, listed_turn_ids, message_id),
        CodexSessionCall::ForkForRetry {
            turn_id,
            model,
            binding_id,
            reply,
        } => {
            let selected = SelectedModel {
                model,
                larger_window: None,
                effort: task.record.thread_settings.effort.clone(),
            };
            let forked = match fork_codex_model(
                task,
                &dependencies.forks,
                Some(&turn_id),
                &selected,
                Some(binding_id),
            )
            .await
            {
                Ok(released) => {
                    routed = released;
                    Ok(())
                }
                Err(error) => Err(error),
            };
            let _unheard = reply.send(forked);
        }
    }
    task.waiters.settle(task.record);
    routed
}

/// Runs the call `compose` builds on the session's task `inbound` reaches and answers its reply.
/// Fails with `CodexError::Transport` once the session's task let its record go.
pub(crate) async fn call_codex_session<Answer>(
    inbound: &CodexSessionInboundSender,
    compose: impl FnOnce(oneshot::Sender<Answer>) -> CodexSessionCall,
) -> Result<Answer, CodexError> {
    ask_codex_session(inbound, |reply| CodexSessionInbound::Call(compose(reply))).await
}

/// Queues the item `compose` builds on the session's task `inbound` reaches and answers its
/// reply. Fails with `CodexError::Transport` once the session's task let its record go.
pub(crate) async fn ask_codex_session<Answer>(
    inbound: &CodexSessionInboundSender,
    compose: impl FnOnce(oneshot::Sender<Answer>) -> CodexSessionInbound,
) -> Result<Answer, CodexError> {
    let (reply, replied) = oneshot::channel();
    let let_go = || CodexError::Transport {
        detail: format!(
            "Codex session \"{}\" let its record go before it answered.",
            inbound.session_id()
        ),
        cause: None,
    };
    if inbound.push(compose(reply)).is_err() {
        return Err(let_go());
    }
    replied.await.map_err(|_dropped| let_go())
}

/// Waits on the session's turns for `wait`, within `deadline` where one bounds it: `true` once it
/// happened, `false` past the deadline or when the session's task dropped the wait. Fails as
/// [`call_codex_session`] does, and with `CodexError::SessionClosed` when the session closed.
pub(crate) async fn wait_for_codex_turns(
    inbound: &CodexSessionInboundSender,
    wait: CodexTurnWait,
    deadline: Option<&CodexTurnEndDeadline>,
) -> Result<bool, CodexError> {
    let answered = call_codex_session(inbound, |reply| CodexSessionCall::WaitForTurns {
        wait,
        reply,
    })
    .await?;
    match deadline {
        Some(deadline) => deadline.bound(answered).await,
        None => answered.await.unwrap_or(Ok(false)),
    }
}

// What the session's task reads for a goal's turn, a rewind, an `Allow once`, a helper's reopen
// or a message's delivery.
fn read_codex_session(task: &CodexSessionTask<'_>, thread_id: Option<&str>) -> CodexSessionReading {
    let record = &*task.record;
    CodexSessionReading {
        realtime_model: record.realtime_model.clone(),
        hook_target: crate::hooks::agents::AgentHookTarget::on(record, thread_id),
        service: Arc::clone(&record.service),
        connection: record.service.connection(),
        thread_id: record.thread_id.clone(),
        requested: RequestedThread {
            last_turn_id: match thread_id {
                Some(thread) if thread != record.thread_id => record
                    .delivery
                    .resting_helper_by_thread_id
                    .get(thread)
                    .and_then(|helper| helper.hook_turn_id.clone()),
                _ => record.settled_turn_ids.back().cloned(),
            },
            helper_turn_in_flight: thread_id.is_some_and(|thread| {
                record.delivery.child_run_by_thread_id.contains_key(thread)
                    || record.delivery.waiting_helper_thread_ids.contains(thread)
            }),
            // A resting helper may have been unloaded since its run ended, so it is resumed first.
            loaded: thread_id.is_none_or(|thread_id| {
                thread_id == record.thread_id
                    || (task.routing.is_helper_thread(thread_id)
                        && !record
                            .delivery
                            .resting_helper_by_thread_id
                            .contains_key(thread_id))
            }),
        },
        settled_selection: record.settled_selection(),
        needs_repair: record.needs_turn_repair(),
        is_turn_in_flight: record.is_turn_in_flight(None),
        is_move_held: record.is_move_held(),
        live_turn_runs: record
            .active_turns
            .iter()
            .map(|(_, run_id)| *run_id)
            .collect(),
        execution_posture: record.running_posture(),
        provider_account_id: record.provider_account_id.clone(),
    }
}
