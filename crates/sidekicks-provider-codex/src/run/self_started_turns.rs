//! A turn Codex starts on a session by itself, such as its work on an active goal: the session's
//! own run opens on the turn's `turn/started`, never before, so a goal Codex leaves alone makes no
//! run. A goal set on a session with no process already has its run, which claimed the turn, so
//! the turn routes to that run and none opens; a turn that starts once that run gave its claim back
//! waits, within the request deadline, for that run to end before its own opens. The open runs on
//! the session's task before that frame is delivered, so the frames behind it wait in the
//! session's queue, in order, and none of the turn's frames reaches the run engine before its run
//! exists. The open runs on the conversation as it stands and waits for no config fork, whose call
//! sits behind it in the same queue. A turn whose run cannot open, such as one Codex starts while a
//! lead run waits to start, is interrupted, so no turn runs with no run, and a start waits for its
//! end. The first turn Codex starts by itself once the person's compaction is asked for is that
//! compaction's, which no run takes; Codex answers the compaction's request before that turn
//! starts, and the turn is awaited no longer than the request deadline after the answer.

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
use crate::app_server_protocol::TURN_STARTED_METHOD;
use crate::compaction::turn::take_codex_compaction_turn;
use crate::run::routes::CodexRunBinding;
use crate::run::start::record::{CodexRunCallDependencies, route_accepted_turn};
use crate::run::turn_interrupt::{CodexTurnInterrupt, interrupt_codex_turn};
use crate::session::calls::CodexSessionTask;
use crate::session::context_reading::CodexSessionContextReadings;
use crate::session::errors::CodexError;
use crate::session::fork::bind_codex_first_run;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, read_codex_object};
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// What opening the run of a turn Codex started acts through beside the record's own.
pub(crate) struct CodexSelfStartedTurnDependencies {
    /// The run engine, which opens the session's own run.
    pub(crate) engine: Arc<dyn RunHost>,
    /// Opens the run's binding.
    pub(crate) daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
}

/// The members of a `turn/started` the open reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnStartedFrame {
    thread_id: Option<String>,
    turn: Option<StartedTurn>,
}

#[derive(Deserialize)]
struct StartedTurn {
    id: Option<String>,
}

/// Opens the session's own run for a turn Codex started by itself on the session's conversation,
/// on the session's task before the frame `method` with `params` is delivered: the run takes the
/// turn, so the frame and those behind it reach it. A turn a goal's run claimed routes to that run
/// instead, and one the person's compaction waits for is that compaction's, and no run opens. A
/// turn whose run does not open is kept as one no run holds and interrupted; each failure is
/// reported. Any other frame passes untouched.
pub(crate) async fn open_codex_self_started_turn(
    task: &mut CodexSessionTask<'_>,
    runs: &CodexRunCallDependencies,
    dependencies: &CodexSelfStartedTurnDependencies,
    method: &str,
    params: &RawValue,
) {
    let Some(turn_id) = read_self_started_turn_id(task.record, method, params) else {
        return;
    };
    let record = &mut *task.record;
    // Taken before the waits settle, so the goal's run, woken by the turn in flight, finds its
    // claim gone.
    let claimed_run_id = runs.run_routes.take_goal_turn_claim(record.session_id);
    record
        .delivery
        .self_started_turn_ids
        .insert(turn_id.clone());
    record.delivery.self_started_turn_opening = Some(turn_id.clone());
    task.waiters.settle(record);
    let opened = if let Some(run_id) = claimed_run_id {
        take_claimed_turn(record, task.context_readings, runs, run_id, &turn_id).await
    } else {
        // A goal's run that gave its claim back is ending failed, and the engine takes no second
        // lead run while it is live; past the deadline the open goes on.
        if let Some(mut ending) = runs.run_routes.goal_run_ending(record.session_id) {
            let _ended = tokio::time::timeout(CODEX_REQUEST_TIMEOUT, ending.changed()).await;
        }
        open_run(record, task.context_readings, runs, dependencies, &turn_id).await
    };
    record.delivery.self_started_turn_opening = None;
    if let Err(error) = opened {
        // No run takes the turn: its frames go on as frames of a turn no run holds.
        if !record.is_turn_settled(&turn_id) {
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
    let run_id = dependencies
        .engine
        .start_daemon_turn(DaemonTurnStartRequest {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            admitted_provider_account_id: record.provider_account_id.clone(),
            execution_posture: record.execution_posture.clone(),
            is_provider_started: true,
            start_turn: Box::new(move |run_id| {
                let resolver = Arc::clone(&resolver);
                let binding_slot = Arc::clone(&binding_slot);
                async move {
                    let binding = resolver
                        .open_daemon_turn_binding(
                            run_id,
                            session_id,
                            DaemonTurnProcess::OpenWhenAbsent,
                        )
                        .await?;
                    *lock(&binding_slot) = Some(binding);
                    Ok(())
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

// Ends a turn no run holds, unless its frames already ended it or the daemon is already stopping
// it.
async fn interrupt_unowned_turn(record: &CodexSessionRecord, turn_id: &str) {
    if !record.delivery.unowned_turn_ids.contains(turn_id)
        || record.interrupted_turn_run(turn_id).is_some()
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
// open or that already ended. A turn the person's compaction waits for is taken as its own here.
fn read_self_started_turn_id(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) -> Option<String> {
    if method != TURN_STARTED_METHOD {
        return None;
    }
    let frame = read_codex_object::<TurnStartedFrame>(params.get())?;
    if frame.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return None;
    }
    let turn_id = frame.turn?.id.filter(|id| !id.is_empty())?;
    if take_codex_compaction_turn(record, &turn_id) {
        return None;
    }
    let is_taken = record.is_turn_in_flight(None)
        || record.is_turn_settled(&turn_id)
        || record.delivery.unowned_turn_ids.contains(&turn_id);
    (!is_taken).then_some(turn_id)
}
