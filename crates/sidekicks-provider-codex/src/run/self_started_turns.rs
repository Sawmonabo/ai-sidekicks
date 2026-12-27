//! A turn Codex starts on a session by itself, such as its work on an active goal: the session's
//! own run opens on the turn's `turn/started`, never before, so a goal Codex leaves alone makes no
//! run. A goal set on a session with no process already has its run, which claimed the turn, so
//! the turn routes to that run and none opens; a turn that starts once that run gave its claim back
//! opens its own, which that still-starting run gives way to. The open runs on
//! the session's task before that frame is delivered, so the frames behind it wait in the
//! session's queue, in order, and none of the turn's frames reaches the run engine before its run
//! exists. The open runs on the conversation as it stands and waits for no config fork, whose call
//! sits behind it in the same queue. A turn whose run cannot open, as one Codex starts while a lead
//! run of the session waits on the person, is interrupted, so no turn runs with no run, and a start
//! waits for its end; while the person's compaction is marked no such turn is interrupted, since
//! Codex interrupts only the turn it runs now, which may be the compaction's own, so the turns
//! spared are interrupted once the mark clears unproven. Each turn Codex
//! starts by itself while the compaction waits for its turn is held by it, with no run, until
//! proven the compaction's; one it gives back, or that Codex goes on with once it refused the
//! compaction, has its run opened by its id before the frame that let it go, or the next one, is
//! delivered, and its start, which went by while it was held, opened on that run.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::run_control::{
    DaemonTurnBinding, DaemonTurnBindingResolver, DaemonTurnProcess,
};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{TURN_COMPLETED_METHOD, TURN_STARTED_METHOD};
use crate::compaction::turn::{follow_codex_compaction_turn, take_codex_compaction_turn};
use crate::delivery::frames::CodexFrameDelivery;
use crate::run::routes::CodexRunBinding;
use crate::run::start::record::{CodexRunCallDependencies, route_accepted_turn};
use crate::run::turn_interrupt::{CodexTurnInterrupt, interrupt_codex_turn};
use crate::session::calls::CodexSessionTask;
use crate::session::context_reading::CodexSessionContextReadings;
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::take_owed_codex_continuation;
use crate::session::fork::bind_codex_first_run;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::read_codex_object;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// What opening the run of a turn Codex started acts through beside the record's own.
pub(crate) struct CodexSelfStartedTurnDependencies {
    /// The run engine, which opens the session's own run.
    pub(crate) engine: Arc<dyn RunHost>,
    /// Opens the run's binding.
    pub(crate) daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
    /// The frame delivery, which opens on its run the start of a turn the compaction let go.
    pub(crate) delivery: Arc<CodexFrameDelivery>,
}

/// The members of a `turn/started` or `turn/completed` the open reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnFrame {
    thread_id: Option<String>,
    turn: Option<StartedTurn>,
}

#[derive(Deserialize)]
struct StartedTurn {
    id: Option<String>,
}

/// Opens, before the frame `method` with `params` is delivered, the session's own run for a turn
/// Codex started by itself, gave back from the person's compaction, or owed its opening, so the
/// frame reaches it; a turn the compaction waits for is held by it instead, and one a goal's run
/// claimed routes to that run. A turn whose run does not open is kept as one no run holds and
/// interrupted, each failure reported.
pub(crate) async fn open_codex_self_started_turn(
    task: &mut CodexSessionTask<'_>,
    runs: &CodexRunCallDependencies,
    dependencies: &CodexSelfStartedTurnDependencies,
    method: &str,
    params: &RawValue,
) {
    if let Some(turn_id) = task.record.delivery.self_started_turn_opening.clone() {
        // A frame that is the turn's own `turn/completed` means Codex already ended it.
        let has_turn_ended = method == TURN_COMPLETED_METHOD
            && read_frame_turn_id(task.record, params).as_deref() == Some(turn_id.as_str());
        open_released_turn(task, runs, dependencies, &turn_id, has_turn_ended).await;
    }
    if let Some(turn_id) = follow_codex_compaction_turn(task.record, method, params) {
        // A give-back with no call waiting cleared the mark, which frees the turns it spared.
        if task.record.delivery.compaction.is_none() {
            interrupt_turns_spared_by_compaction(task.record).await;
        }
        // A turn given back on a `turn/completed` is that frame's own, which Codex ended.
        let has_turn_ended = method == TURN_COMPLETED_METHOD;
        open_released_turn(task, runs, dependencies, &turn_id, has_turn_ended).await;
    }
    let Some(turn_id) = read_self_started_turn_id(task.record, method, params) else {
        return;
    };
    open_self_started_turn_run(task, runs, dependencies, &turn_id, false).await;
}

// Opens the run of a turn the person's compaction held and let go, then, where it opened, the
// turn's start on that run, as its `turn/started`, which went by while the compaction held it,
// would have.
async fn open_released_turn(
    task: &mut CodexSessionTask<'_>,
    runs: &CodexRunCallDependencies,
    dependencies: &CodexSelfStartedTurnDependencies,
    turn_id: &str,
    has_turn_ended: bool,
) {
    if open_self_started_turn_run(task, runs, dependencies, turn_id, has_turn_ended).await {
        dependencies
            .delivery
            .open_started_turn(task.record, turn_id)
            .await;
    }
}

// Opens the session's own run for the turn `turn_id` Codex started by itself, or holds it as the
// continuation the record owes a run, or routes it to the goal's run that claimed it, and answers
// whether it did; a turn still running whose run does not
// open is kept as one no run holds and interrupted, and each failure reported.
async fn open_self_started_turn_run(
    task: &mut CodexSessionTask<'_>,
    runs: &CodexRunCallDependencies,
    dependencies: &CodexSelfStartedTurnDependencies,
    turn_id: &str,
    has_turn_ended: bool,
) -> bool {
    let turn_id = turn_id.to_owned();
    let record = &mut *task.record;
    if take_owed_codex_continuation(&runs.run_routes, record, &turn_id) {
        return true;
    }
    // Taken before the waits settle, so the goal's run, woken by the turn in flight, finds its
    // claim gone.
    let claimed_run_id = runs.run_routes.take_goal_turn_claim(record.session_id);
    record
        .delivery
        .self_started_turn_ids
        .insert(turn_id.clone());
    record.delivery.self_started_turn_opening = Some(turn_id.clone());
    task.waiters.settle(record);
    // A goal's run that gave its claim back is still starting, so the engine's open takes the
    // turn from it.
    let opened = if let Some(run_id) = claimed_run_id {
        take_claimed_turn(record, task.context_readings, runs, run_id, &turn_id).await
    } else {
        open_run(record, task.context_readings, runs, dependencies, &turn_id).await
    };
    record.delivery.self_started_turn_opening = None;
    let is_opened = opened.is_ok();
    if let Err(error) = opened {
        // No run takes the turn: its frames go on as frames of a turn no run holds, and one Codex
        // already ended draws no interrupt.
        if !has_turn_ended && !record.is_turn_settled(&turn_id) {
            record.delivery.unowned_turn_ids.insert(turn_id.clone());
        }
        CodexTransportDiagnostic::ProviderTurnRunFailed {
            session_id: record.session_id,
            error,
        }
        .report();
        interrupt_unowned_turn(record, &turn_id).await;
    }
    task.waiters.settle(record);
    is_opened
}

// Opens the run through the run engine, the turn's id standing for the reply a turn the daemon
// starts waits for, then binds the run and routes the turn to it.
async fn open_run(
    record: &mut CodexSessionRecord,
    context_readings: &CodexSessionContextReadings,
    runs: &CodexRunCallDependencies,
    dependencies: &CodexSelfStartedTurnDependencies,
    turn_id: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let session_id = record.session_id;
    let opened_binding: Arc<Mutex<Option<DaemonTurnBinding>>> = Arc::new(Mutex::new(None));
    let resolver = Arc::clone(&dependencies.daemon_turn_bindings);
    let binding_slot = Arc::clone(&opened_binding);
    let connection = record.service.connection()?;
    let thread_id = record.thread_id.clone();
    let interrupted_turn_id = turn_id.to_owned();
    // This turn already runs on the conversation. Its reported fallback can still be
    // waiting for the daemon to store it when the first frame arrives.
    let posture = record.running_posture();
    let run_id = dependencies
        .engine
        .start_daemon_turn(DaemonTurnStartRequest {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            admitted_provider_account_id: record.provider_account_id.clone(),
            execution_posture: posture.clone(),
            is_provider_started: true,
            start_turn: Box::new(move |run_id, provider| {
                let resolver = Arc::clone(&resolver);
                let binding_slot = Arc::clone(&binding_slot);
                let posture = posture.clone();
                async move {
                    let binding = resolver
                        .open_daemon_turn_binding(
                            run_id,
                            session_id,
                            provider,
                            DaemonTurnProcess::ProviderStarted,
                        )
                        .await?;
                    if !binding.delivery.confirm(run_id, &posture) {
                        return Err(Box::new(CodexError::TurnWithdrawn { run_id })
                            as Box<dyn Error + Send + Sync>);
                    }
                    *lock(&binding_slot) = Some(binding);
                    Ok(posture)
                }
                .boxed()
            }),
            interrupt_turn: Box::new(move |_run_id| {
                let connection = Arc::clone(&connection);
                let thread_id = thread_id.clone();
                let turn_id = interrupted_turn_id.clone();
                async move {
                    match interrupt_codex_turn(&connection, &thread_id, &turn_id).await {
                        // A turn that already ended has nothing left to stop.
                        Ok(CodexTurnInterrupt::Stopped | CodexTurnInterrupt::AlreadyEnded) => {
                            Ok(())
                        }
                        Err(error) => Err(Box::new(error) as Box<dyn Error + Send + Sync>),
                    }
                }
                .boxed()
            }),
        })
        .await?;
    let binding = lock(&opened_binding)
        .take()
        .ok_or_else(|| CodexError::Transport {
            detail: format!(
                "The run of the turn Codex started on \"{session_id}\" has no binding."
            ),
            cause: None,
        })?;
    // The daemon ended the lead it held on the person as this turn took the session.
    if let Some(held) = record.held_lead_run_id.take()
        && record.newest_active_turn_for_run(held).is_none()
    {
        runs.run_routes.forget_turnless_run(held);
    }
    runs.run_routes.bind_run_delivery(
        run_id,
        CodexRunBinding {
            session_id,
            binding_id: binding.binding_id.clone(),
            agent_id: binding.agent_id,
            step_bound: binding.step_bound,
        },
    );
    route_turn_to_run(
        record,
        context_readings,
        runs,
        run_id,
        binding.binding_id,
        turn_id,
    )
    .await;
    Ok(())
}

// Routes the turn to the goal's run that claimed it, on the binding that run's start bound.
async fn take_claimed_turn(
    record: &mut CodexSessionRecord,
    context_readings: &CodexSessionContextReadings,
    runs: &CodexRunCallDependencies,
    run_id: RunId,
    turn_id: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let binding = runs
        .run_routes
        .binding_for(run_id)
        .ok_or_else(|| CodexError::Transport {
            detail: format!(
                "The goal's run \"{run_id}\" that claimed a turn Codex started on \"{}\" has \
                 ended.",
                record.session_id
            ),
            cause: None,
        })?;
    route_turn_to_run(
        record,
        context_readings,
        runs,
        run_id,
        binding.binding_id,
        turn_id,
    )
    .await;
    Ok(())
}

// Adopts the run's binding as the session's and routes the turn to the run.
async fn route_turn_to_run(
    record: &mut CodexSessionRecord,
    context_readings: &CodexSessionContextReadings,
    runs: &CodexRunCallDependencies,
    run_id: RunId,
    binding_id: RuntimeBindingId,
    turn_id: &str,
) {
    let adoption = runs.adoptions.adopt(record, binding_id.clone());
    // The run already runs, so a failed write leaves what it held owed: the conversations to the
    // next write, the fixed start to the next usage report.
    if adoption.is_first_binding()
        && let Err(error) = bind_codex_first_run(
            record,
            context_readings,
            runs.bindings.as_ref(),
            &binding_id,
        )
        .await
    {
        tracing::error!(
            session_id = %record.session_id,
            run_id = %run_id,
            error = &error as &(dyn Error + 'static),
            "a Codex session's first run's binding did not keep its recovery data or the \
             conversations it left"
        );
    }
    // A turn Codex started by itself opened with no message the daemon queued.
    route_accepted_turn(&runs.run_routes, record, run_id, turn_id, None);
}

/// Interrupts each turn no run holds, once the person's compaction's mark cleared unproven, so
/// none runs on with no run.
pub(crate) async fn interrupt_turns_spared_by_compaction(record: &CodexSessionRecord) {
    // A compaction is begun only while no such turn runs, so each one here was spared.
    for turn_id in &record.delivery.unowned_turn_ids {
        interrupt_unowned_turn(record, turn_id).await;
    }
}

// Ends a turn no run holds, unless its frames already ended it, the daemon is already stopping
// it, or the person's compaction is marked: Codex sends an interrupt to whichever turn runs, so
// one queued behind the compaction would end the compaction's own turn.
async fn interrupt_unowned_turn(record: &CodexSessionRecord, turn_id: &str) {
    if !record.delivery.unowned_turn_ids.contains(turn_id)
        || record.interrupted_turn_run(turn_id).is_some()
        || record.delivery.compaction.is_some()
    {
        return;
    }
    let interrupted = match record.service.connection() {
        Ok(connection) => interrupt_codex_turn(&connection, &record.thread_id, turn_id).await,
        Err(error) => Err(error),
    };
    if let Err(error) = interrupted {
        CodexTransportDiagnostic::ProviderTurnInterruptFailed {
            session_id: record.session_id,
            error: Box::new(error),
        }
        .report();
    }
}

// The turn a `turn/started` names on the session's own conversation when no run started it: no
// turn of the session's runs in flight, nothing starting, and not one whose run already failed to
// open or that already ended. A turn the person's compaction waits for is held by it here,
// provisionally.
fn read_self_started_turn_id(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) -> Option<String> {
    if method != TURN_STARTED_METHOD {
        return None;
    }
    let turn_id = read_frame_turn_id(record, params)?;
    if take_codex_compaction_turn(record, &turn_id) {
        return None;
    }
    let is_taken = record.is_turn_in_flight(None)
        || record.is_turn_settled(&turn_id)
        || record.delivery.unowned_turn_ids.contains(&turn_id);
    (!is_taken).then_some(turn_id)
}

// The turn a `turn/started` or `turn/completed` on the session's own conversation names.
fn read_frame_turn_id(record: &CodexSessionRecord, params: &RawValue) -> Option<String> {
    let frame = read_codex_object::<TurnFrame>(params.get())?;
    if frame.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return None;
    }
    frame.turn?.id.filter(|id| !id.is_empty())
}
