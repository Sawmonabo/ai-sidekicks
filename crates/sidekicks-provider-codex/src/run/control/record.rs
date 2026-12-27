//! Serialize turn interrupts, live hook holds and continuation placement with session frames.

use std::sync::Arc;

use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{
    ResumeRunOutcome, ResumeRunParams, SteerTurnEndedError,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use crate::run::routes::CodexRunRoutes;
use crate::run::start::record::CodexRunCallDependencies;
use crate::session::errors::CodexError;
use crate::session::state::{CodexSessionRecord, CodexWaitingContinue};
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// One call of run control on a session's record.
pub(crate) enum CodexRunControlCall {
    /// Marks the run's newest live turn as being interrupted, so no steer goes into it, before the
    /// interrupt goes out.
    BeginInterrupt {
        /// The run.
        run_id: RunId,
        /// Where the interrupt to send goes, `None` when the run has no live turn, or why the
        /// service has no connection.
        reply: oneshot::Sender<Result<Option<CodexInterruptSend>, CodexError>>,
    },
    /// Settles an interrupt with Codex's answer: a stopped turn is taken from its run and kept for
    /// its coming end; one Codex refused runs on as the run's.
    SettleInterrupt {
        /// The run.
        run_id: RunId,
        /// The turn.
        turn_id: String,
        /// Whether Codex stopped the turn.
        is_stopped: bool,
    },
    /// Takes the steers an interrupted turn still holds unechoed, which Codex dropped.
    TakeDroppedSteers {
        /// The turn.
        turn_id: String,
        /// Where the steered messages' ids go, in send order.
        reply: oneshot::Sender<Vec<QueueItemId>>,
    },
    /// Hold the next calls on the run's newest live turn.
    MarkPause {
        /// The run.
        run_id: RunId,
        /// Where the refusal of a run with no live turn goes.
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    /// Places a continue by how its run's pause stands.
    PlaceContinue {
        /// The continue.
        params: ResumeRunParams,
        /// Where its place goes.
        reply: oneshot::Sender<CodexContinuePlace>,
    },
    /// Commit a continue only after Codex accepted the person's steers.
    ReleasePause {
        /// The run.
        run_id: RunId,
        /// The original paused turn.
        turn_id: String,
        /// Instructions supersede the held work.
        steered: bool,
        /// The result, including any lost callback.
        reply: oneshot::Sender<Result<ResumeRunOutcome, DriverError>>,
    },
}

/// An interrupt the session's task marked, to send off it: the turn, where it goes, and the
/// conversation's steers already registered, which reach Codex first.
pub(crate) struct CodexInterruptSend {
    /// The connection the turn runs on.
    pub(crate) connection: Arc<CodexAppServerConnection>,
    /// The conversation.
    pub(crate) thread_id: String,
    /// The turn to stop.
    pub(crate) turn_id: String,
    /// Settled once every steer registered before the interrupt was answered.
    pub(crate) steers_sent: Option<Shared<BoxFuture<'static, ()>>>,
}

/// Where a continue goes, by how its run's pause stands.
pub(crate) enum CodexContinuePlace {
    /// The original turn is live. Keep the hold through steer admission.
    SteerInto {
        /// The turn.
        turn_id: String,
        /// The continue.
        params: ResumeRunParams,
    },
    /// The pause's interrupt is on its way; the continue starts once its turn ends, and
    /// `resolved` answers once it started, or with a refusal when the run ended first.
    AwaitsPause {
        /// The resume's answer.
        resolved: oneshot::Receiver<Result<(), DriverError>>,
    },
    /// The run is paused: its next turn starts with the messages.
    StartTurn(ResumeRunParams),
}

/// Runs one call of run control on the record, on the session's task.
pub(crate) fn run_codex_run_control_call(
    call: CodexRunControlCall,
    record: &mut CodexSessionRecord,
    dependencies: &CodexRunCallDependencies,
) {
    match call {
        CodexRunControlCall::BeginInterrupt { run_id, reply } => {
            // A stop ends a run owed a continuation, or the lead an adoption held with no turn, so
            // a turn arriving later is no run's.
            let was_owed = record
                .owed_continuation
                .take_if(|owed| owed.run_id == run_id)
                .is_some();
            let was_held = record
                .held_lead_run_id
                .take_if(|held| *held == run_id)
                .is_some();
            if was_owed || (was_held && record.newest_active_turn_for_run(run_id).is_none()) {
                dependencies.run_routes.forget_turnless_run(run_id);
            }
            let _unheard = reply.send(begin_interrupt(record, run_id));
        }
        CodexRunControlCall::SettleInterrupt {
            run_id,
            turn_id,
            is_stopped,
        } => settle_interrupt(record, dependencies, run_id, &turn_id, is_stopped),
        CodexRunControlCall::TakeDroppedSteers { turn_id, reply } => {
            let dropped = record
                .unechoed_steers_by_turn_id
                .remove(&turn_id)
                .map_or_default(|unechoed| unechoed.message_ids());
            let _unheard = reply.send(dropped);
        }
        CodexRunControlCall::MarkPause { run_id, reply } => {
            let _unheard = reply.send(mark_pause(record, dependencies, run_id));
        }
        CodexRunControlCall::PlaceContinue { params, reply } => {
            let _unheard = reply.send(place_continue(record, params));
        }
        CodexRunControlCall::ReleasePause {
            run_id,
            turn_id,
            steered,
            reply,
        } => {
            let _unheard = reply.send(release_pause(
                record,
                dependencies,
                run_id,
                &turn_id,
                steered,
            ));
        }
    }
}

// The run's newest live turn, marked as being interrupted, with what the interrupt goes on.
fn begin_interrupt(
    record: &mut CodexSessionRecord,
    run_id: RunId,
) -> Result<Option<CodexInterruptSend>, CodexError> {
    let Some(turn_id) = record.newest_active_turn_for_run(run_id).map(str::to_owned) else {
        return Ok(None);
    };
    let connection = record.service.connection()?;
    record.interrupting_turn_ids.insert(turn_id.clone());
    Ok(Some(CodexInterruptSend {
        connection,
        thread_id: record.thread_id.clone(),
        turn_id,
        steers_sent: record.last_steer_send.clone(),
    }))
}

// A stopped turn leaves its run's routes and is kept for its coming end, a pause waiting on it
// dropped; one whose end already arrived is owed nothing. A turn Codex did not stop whose end
// already arrived lets go of its unechoed steers, which no take follows. Past the memory's bound
// the session is let go rather than lose an end silently.
fn settle_interrupt(
    record: &mut CodexSessionRecord,
    dependencies: &CodexRunCallDependencies,
    run_id: RunId,
    turn_id: &str,
    is_stopped: bool,
) {
    record.interrupting_turn_ids.remove(turn_id);
    if !is_stopped {
        forget_ended_turn_steers(record, turn_id);
        return;
    }
    record.pause_run_id_by_turn_id.remove(turn_id);
    if record.is_turn_settled(turn_id) {
        return;
    }
    if record
        .remember_interrupted_run(turn_id.to_owned(), run_id)
        .is_err()
    {
        CodexTransportDiagnostic::InterruptedRouteMemoryOverflowed {
            retained_turn_count: record.interrupted_run_by_turn_id.len(),
        }
        .report();
        dependencies.disposal.dispose(record.session_id);
        return;
    }
    dependencies.run_routes.retire_turn_route(record, turn_id);
}

// The steers a turn whose end arrived while its interrupt was on the wire still holds unechoed,
// kept at that end for the interrupt, let go once no take of them follows.
fn forget_ended_turn_steers(record: &mut CodexSessionRecord, turn_id: &str) {
    if record.is_turn_settled(turn_id) {
        record.unechoed_steers_by_turn_id.remove(turn_id);
    }
}

// A hook can arrive on its own connection while the session is handling this request.
fn mark_pause(
    record: &mut CodexSessionRecord,
    dependencies: &CodexRunCallDependencies,
    run_id: RunId,
) -> Result<(), DriverError> {
    let turn = record
        .newest_active_turn_for_run(run_id)
        .filter(|turn| !record.interrupting_turn_ids.contains(*turn))
        .filter(|turn| {
            dependencies
                .run_routes
                .hook_run(record.session_id, &record.thread_id, Some(turn))
                .is_some_and(|owner| owner.run_id == run_id)
        })
        .ok_or(SteerTurnEndedError { run_id })?
        .to_owned();
    if !record.has_tool_hooks() {
        return Err(DomainError::new(
            "This conversation cannot pause without a tool hook",
            RefusalCode::ProviderCapabilityUnsupported,
        )
        .into());
    }
    arm_lead_pause(record, &dependencies.run_routes, &turn, run_id, false);
    Ok(())
}

/// The same turn guard applies when recovering a pause on a still-running conversation.
pub(crate) fn arm_lead_pause(
    record: &mut CodexSessionRecord,
    routes: &CodexRunRoutes,
    turn: &str,
    run_id: RunId,
    lost_callback: bool,
) {
    lock(&routes.helper_holds).arm_lead(record, turn, run_id, lost_callback);
    record
        .pause_run_id_by_turn_id
        .retain(|_, run| *run != run_id);
    record
        .pause_run_id_by_turn_id
        .insert(turn.to_owned(), run_id);
}

fn release_pause(
    record: &mut CodexSessionRecord,
    dependencies: &CodexRunCallDependencies,
    run_id: RunId,
    turn: &str,
    steered: bool,
) -> Result<ResumeRunOutcome, DriverError> {
    if record.active_turn_run(turn) != Some(run_id)
        || record.interrupting_turn_ids.contains(turn)
        || record.pause_run_id_by_turn_id.get(turn) != Some(&run_id)
    {
        return Err(SteerTurnEndedError { run_id }.into());
    }
    let is_hold_lost =
        lock(&dependencies.run_routes.helper_holds).release_lead(record, turn, run_id, steered)?;
    record.pause_run_id_by_turn_id.remove(turn);
    Ok(ResumeRunOutcome { is_hold_lost })
}

// Only the interrupted recovery path opens a replacement turn.
fn place_continue(record: &mut CodexSessionRecord, params: ResumeRunParams) -> CodexContinuePlace {
    let pausing_turn_id = record
        .pause_run_id_by_turn_id
        .iter()
        .find(|(_, run_id)| **run_id == params.run_id)
        .map(|(turn_id, _)| turn_id.clone());
    if let Some(turn_id) = pausing_turn_id {
        return CodexContinuePlace::SteerInto { turn_id, params };
    }
    let is_pause_on_its_way = record
        .paused_run_id_by_interrupted_turn_id
        .values()
        .any(|run_id| *run_id == params.run_id);
    if is_pause_on_its_way {
        let (started, resolved) = oneshot::channel();
        record
            .continues_awaiting_pause
            .insert(params.run_id, CodexWaitingContinue { params, started });
        return CodexContinuePlace::AwaitsPause { resolved };
    }
    // The held lead's continue starts its own turn, so no turn Codex starts takes its routes.
    if record.held_lead_run_id == Some(params.run_id) {
        record.held_lead_run_id = None;
    }
    CodexContinuePlace::StartTurn(params)
}
