//! The session task checks the turn, adopts its binding and marks the run starting
//! before sending so an early turn belongs to it. At settlement it routes an accepted
//! turn, keeps any settings Codex took even on refusal and releases the conversation
//! after interrupting a turn whose outcome is unknown.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionReviewTarget};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::{
    ProviderSessionHandle, RequestedEffort, SelectedModel, permission_level_not_offered,
};
use sidekicks_provider::run::posture::{ExecutionPostureService, RunDelivery};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::attachments::compose_codex_message_input;
use crate::delivery::memory::{CodexStartingTurn, CodexTurnOpening};
use crate::exec_relay::session_environments::{SessionEnvironment, add_codex_session_environment};
use crate::output_speed::{
    CodexSettledOutputSpeed, CodexTurnSpeed, apply_review_speed, arm_codex_run_output_speed,
    compose_codex_service_tier, prepare_turn_speed,
};
use crate::permission_level::compose_codex_approvals_reviewer;
use crate::run::routes::CodexRunRoutes;
use crate::run::turn_interrupt::interrupt_codex_turn;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::calls::CodexSessionTask;
use crate::session::controls::{IdleApproval, update_codex_session_mode};
use crate::session::errors::CodexError;
use crate::session::establishment::answer_steer::CodexAnswerTarget;
use crate::session::establishment::continuation::receipt;
use crate::session::fork::binding::bind_codex_opening;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::slots::no_live_session_refusal;
use crate::session::starting_level::read_allowed_levels;
use crate::session::state::{CodexSessionRecord, CodexTurnInput, CodexTurnMessage};
use crate::thread::settings::{
    CodexTurnStartParams, compose_codex_collaboration_mode, compose_codex_relay_environments,
};
use crate::thread::view::read_turn_id;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};

/// One run's turn to start: the person's messages with their skills and files, in send order, and
/// what the turn carries.
#[derive(Clone, Debug)]
pub(crate) struct CodexTurnRequest {
    /// The original owner when this turn carries a held answer after the steer ended.
    pub(crate) held_target: Option<Arc<CodexAnswerTarget>>,
    /// The messages.
    pub(crate) messages: Vec<CodexTurnMessage>,
    /// The ids the messages went under, which an undo's cut later names.
    pub(crate) client_message_ids: Vec<String>,
    /// The model the turn runs on from this turn on; `None` keeps the conversation's.
    pub(crate) model: Option<String>,
    /// The settled model's larger window, or `None` for its default.
    pub(crate) larger_window: Option<SafeInt<1>>,
    /// The requested reasoning effort, or `None` to keep the conversation's.
    pub(crate) effort: Option<RequestedEffort>,
    /// The output speed the run asks for; `None` keeps the session's.
    pub(crate) output_speed: Option<String>,
    /// A level for this turn alone, the conversation keeping its own for the turns after it.
    pub(crate) output_speed_for_turn: Option<String>,
    /// The JSON Schema the turn's final message must follow.
    pub(crate) output_schema: Option<Value>,
}

/// The requests that can open a turn on the session's conversation.
#[derive(Clone, Debug)]
pub(crate) enum CodexTurnKind {
    /// A message sent as `turn/start`.
    Message(CodexTurnRequest),
    /// A provider review, which takes its model and effort only from the conversation.
    Review {
        /// The changes Codex reviews.
        target: SessionReviewTarget,
        /// The model requested for the review and subsequent turns.
        model: Option<String>,
        /// The settled model's larger window, or `None` for its default.
        larger_window: Option<SafeInt<1>>,
        /// The requested effort, or `None` to keep the conversation's.
        effort: Option<RequestedEffort>,
        /// The review inherits the thread tier set before dispatch.
        output_speed: Option<String>,
    },
}

/// A turn's run, its opening and the binding the session takes for it.
#[derive(Clone)]
pub(crate) struct CodexTurnBegin {
    /// A guardian approval can only continue its original conversation.
    pub(crate) approval: Option<Arc<IdleApproval>>,
    /// The independent opening recorded before any last-minute repair.
    pub(crate) agent_opening: Option<Arc<ProviderSessionHandle>>,
    /// An opening's gate and receipt. Turns of an existing run have no new opening.
    pub(crate) delivery: Option<RunDelivery>,
    /// The run.
    pub(crate) run_id: RunId,
    /// The request that opens the turn.
    pub(crate) turn: CodexTurnKind,
    /// The run's binding, which a fork during or after the start points at its conversation.
    pub(crate) binding_id: RuntimeBindingId,
    /// Withdrawn by the run before dispatch or while an account switch holds this start.
    pub(crate) withdrawn: CancellationToken,
}

/// How the record took a turn's start.
pub(crate) enum CodexTurnBeginAnswer {
    /// The turn goes now: the run waits as the turn starting next.
    Ready(Box<CodexTurnSend>),
    /// A turn the daemon is stopping, one Codex started that no run holds, or the person's
    /// compaction ends first.
    WaitForStoppedTurns,
    /// Wait until the pending account login count falls to zero.
    WaitForAccountSwitch(watch::Receiver<usize>),
    /// The conversation owes a fork onto a changed config first.
    ForkOwed,
    /// The session cannot take the turn.
    Refused(CodexError),
}

/// A turn's start the record took, to send off the task.
pub(crate) struct CodexTurnSend {
    /// A held fallback must open a new turn, never reuse a named or active one.
    pub(crate) excluded_turns: Vec<String>,
    /// The connection the turn goes on.
    pub(crate) connection: Arc<CodexAppServerConnection>,
    /// The conversation it starts on.
    pub(crate) thread_id: String,
    /// The `turn/start` params; `None` for a turn the daemon starts with a request of its own.
    pub(crate) params: Option<CodexTurnStartParams>,
    /// What the turn's acceptance changes on the record.
    pub(crate) accepted: CodexAcceptedTurn,
}

/// What a turn's acceptance changes on the record, and the binding its start adopted.
pub(crate) struct CodexAcceptedTurn {
    // Moves with both turn and review starts through dispatch and settlement.
    _payer: CodexTurnLease,
    adoption: CodexBindingAdoption,
    /// What a run's own turn carries; `None` for a turn the daemon starts.
    run_turn: Option<CodexAcceptedRunTurn>,
    review_speed: Option<CodexTurnSpeed>,
}

/// What a run's own turn changes on the record once Codex accepts it.
pub(crate) struct CodexAcceptedRunTurn {
    speed: CodexTurnSpeed,
    /// The turn's input, kept for a faster-model retry.
    input: CodexTurnInput,
}

/// How a turn's start went at Codex: the turn it started, or the request's failure, with whether
/// that failure proves no turn started.
pub(crate) enum CodexTurnStartOutcome {
    /// Codex started the turn.
    Started {
        /// The turn.
        turn_id: String,
    },
    /// Codex started no turn: it refused the request, the request was never sent, or no turn
    /// started within the start's deadline.
    NotStarted(CodexError),
    /// The request failed in a way that may hide a turn Codex accepted.
    Unclear(CodexError),
}

/// Lets a session whose turn's start had an unknown outcome go, its conversation unsubscribed so
/// nothing of a turn Codex may have accepted runs on unseen; the service stays.
pub(crate) trait CodexSessionDisposal: Send + Sync {
    /// Lets `session_id`'s record go, off the caller's task, and tells the queue its process is
    /// gone.
    fn dispose(&self, session_id: SessionId);
}

/// Each session's latest binding adoption, so a failed start undoes only an adoption no later
/// start made since, even one adopting the same binding.
#[derive(Default)]
pub(crate) struct CodexBindingAdoptions {
    latest_by_session: Mutex<HashMap<SessionId, u64>>,
}

/// One start's adoption of its run's binding as the session's: the binding the session had, and
/// the adoption's place among the session's.
pub(crate) struct CodexBindingAdoption {
    binding_id: RuntimeBindingId,
    previous_binding_id: Option<RuntimeBindingId>,
    generation: u64,
}

/// What a turn's start acts through on the record.
pub(crate) struct CodexRunCallDependencies {
    /// The live gates of existing runs, including retries on an independent agent.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// The driver's run routes.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The config forks, which a start that leaves no turn running lets go on.
    pub(crate) config_forks: Arc<CodexConfigForks>,
    /// The sessions' binding adoptions.
    pub(crate) adoptions: Arc<CodexBindingAdoptions>,
    /// The runtime bindings, where a session's first run records the conversations it left.
    pub(crate) bindings: Arc<dyn RuntimeBindingWriter>,
    /// Lets a session whose start had an unknown outcome go.
    pub(crate) disposal: Arc<dyn CodexSessionDisposal>,
}

/// Takes a turn's start on the record, on the session's task: refuses a turn its run withdrew, any
/// other once the session's close began, so no turn starts between the close's interrupts and its
/// let-go, one while a turn Codex started by itself runs as a run's or is owed its run's opening,
/// and a turn the daemon starts while any turn is in flight, since Codex would fold it in; owes a
/// wait for a held account switch to land, whose login would cut the turn, a wait for the person's
/// compaction to end, a wait or a fork first where one is owed; else adopts the run's binding,
/// resolves the turn's output speed against the model's tier list and puts the run first among the
/// runs whose turn is starting.
pub(crate) async fn begin_codex_turn_start(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexRunCallDependencies,
    begin: CodexTurnBegin,
) -> CodexTurnBeginAnswer {
    let record = &mut *task.record;
    let session_id = record.session_id;
    let session_turn_in_flight =
        || CodexTurnBeginAnswer::Refused(CodexError::SessionTurnInFlight { session_id });
    if begin.withdrawn.is_cancelled() {
        return CodexTurnBeginAnswer::Refused(CodexError::TurnWithdrawn {
            run_id: begin.run_id,
        });
    }
    if let Some(target) = &begin.approval
        && let Err(error) = target.check_idle_lead(record)
    {
        return CodexTurnBeginAnswer::Refused(error);
    }
    let held_target = match &begin.turn {
        CodexTurnKind::Message(turn) => turn.held_target.clone(),
        CodexTurnKind::Review { .. } => None,
    };
    if held_target
        .as_ref()
        .is_some_and(|target| !target.matches(record))
    {
        return CodexTurnBeginAnswer::Refused(no_live_session_refusal(session_id));
    }
    if dependencies
        .run_routes
        .binding_for(begin.run_id)
        .is_some_and(|binding| binding.agent_id != record.lead_agent_id)
        || task.routing.gate().is_intended_close_signaled()
    {
        return CodexTurnBeginAnswer::Refused(no_live_session_refusal(session_id));
    }
    if let Some(is_held) = record.service.dependencies().switching.held_login() {
        return CodexTurnBeginAnswer::WaitForAccountSwitch(is_held);
    }
    // The compaction's turn runs with no run, so a turn sent before its end would fold into it.
    if record.delivery.compaction.is_some() {
        return CodexTurnBeginAnswer::WaitForStoppedTurns;
    }
    // Codex would fold a turn the daemon starts into one in flight, which the queue holds it for.
    if matches!(begin.turn, CodexTurnKind::Review { .. }) && record.is_turn_in_flight(None) {
        return session_turn_in_flight();
    }
    if !record.ending_turn_ids().is_empty() || !record.delivery.unowned_turn_ids.is_empty() {
        return CodexTurnBeginAnswer::WaitForStoppedTurns;
    }
    // A turn the person's compaction let go runs in Codex while its run is owed its opening.
    let is_self_started_turn_running = record
        .delivery
        .self_started_turn_ids
        .iter()
        .any(|turn_id| record.active_turn_run(turn_id).is_some())
        || record.delivery.self_started_turn_opening.is_some();
    if is_self_started_turn_running {
        return session_turn_in_flight();
    }
    // A retry or a resume has no new opening. Require the same run's live
    // grant before changing the thread, then confirm it again at dispatch.
    let opens_turn = begin.delivery.is_some()
        && held_target.is_none()
        && !record.is_turn_in_flight(None)
        && record.owed_continuation.is_none();
    let Some(delivery) = begin.delivery.or_else(|| {
        RunDelivery::for_existing(&dependencies.execution_postures, session_id, begin.run_id)
    }) else {
        return CodexTurnBeginAnswer::Refused(CodexError::TurnWithdrawn {
            run_id: begin.run_id,
        });
    };
    let (model, larger_window, effort) = match &begin.turn {
        CodexTurnKind::Message(turn) => (&turn.model, turn.larger_window, &turn.effort),
        CodexTurnKind::Review {
            model,
            larger_window,
            effort,
            ..
        } => (model, *larger_window, effort),
    };
    record.stage_model_change(model.as_deref(), larger_window, effort.as_ref());
    let connection = match record.service.connection() {
        Ok(connection) => connection,
        Err(error) => return CodexTurnBeginAnswer::Refused(error),
    };
    let payer = match &held_target {
        Some(target) => target.hold(&connection),
        None => record
            .service
            .hold_payer(&record.provider_account_id, &connection),
    };
    // A switch may have won the race with admission. Let the session process
    // its AccountMoved message before preparing another start.
    if let Some(held) = record.service.dependencies().switching.held_login() {
        return CodexTurnBeginAnswer::WaitForAccountSwitch(held);
    }
    let payer = match payer {
        Ok(payer) => payer,
        Err(error) => return CodexTurnBeginAnswer::Refused(error),
    };
    match check_turn_authority(
        record,
        &dependencies.config_forks,
        &connection,
        model.as_deref(),
        Some((begin.run_id, &delivery)),
    )
    .await
    {
        Err(error) => return CodexTurnBeginAnswer::Refused(error),
        Ok(CodexTurnAuthority::ForkOwed) if held_target.is_some() || begin.approval.is_some() => {
            // An answer accepted for the prior thread cannot start its replacement.
            return CodexTurnBeginAnswer::Refused(no_live_session_refusal(session_id));
        }
        Ok(CodexTurnAuthority::ForkOwed) => return CodexTurnBeginAnswer::ForkOwed,
        Ok(CodexTurnAuthority::Ready) => {}
    }
    let level = record.effective_level();
    if let Err(error) = apply_turn_settings(
        record,
        &connection,
        model.as_deref(),
        effort.as_ref(),
        level,
    )
    .await
    {
        return CodexTurnBeginAnswer::Refused(error);
    }
    let mut review_speed = None;
    let run_turn = match begin.turn {
        CodexTurnKind::Message(turn) => match compose_run_turn(record, &connection, turn).await {
            Ok((params, mut accepted)) => {
                if opens_turn && params.client_user_message_id.is_some() {
                    accepted.input.opening_mode = Some(record.session_mode);
                }
                Some((params, accepted))
            }
            Err(error) => return CodexTurnBeginAnswer::Refused(error),
        },
        CodexTurnKind::Review { output_speed, .. } => {
            match apply_review_speed(record, &connection, output_speed).await {
                Ok(speed) => review_speed = Some(speed),
                Err(error) => return CodexTurnBeginAnswer::Refused(error),
            }
            None
        }
    };
    if begin.withdrawn.is_cancelled() {
        return CodexTurnBeginAnswer::Refused(CodexError::TurnWithdrawn {
            run_id: begin.run_id,
        });
    }
    if held_target.as_ref().is_some_and(|target| {
        !target.matches(record) || !target.resume_run(&dependencies.run_routes, begin.run_id)
    }) {
        return CodexTurnBeginAnswer::Refused(no_live_session_refusal(session_id));
    }
    let adoption = dependencies
        .adoptions
        .adopt(record, begin.binding_id.clone());
    if let Err(error) = bind_codex_opening(
        record,
        task.context_readings,
        dependencies.bindings.as_ref(),
        &begin.binding_id,
        adoption.previous_binding_id.as_ref(),
        begin.agent_opening.as_deref(),
    )
    .await
    {
        dependencies.adoptions.undo(record, adoption);
        return CodexTurnBeginAnswer::Refused(error);
    }
    // The account, fork, settings and binding waits have all settled. Only the
    // authority of this run can release this request, including on a retained agent.
    if !delivery.confirm(begin.run_id, &record.running_posture()) {
        dependencies.adoptions.undo(record, adoption);
        return CodexTurnBeginAnswer::Refused(CodexError::TurnWithdrawn {
            run_id: begin.run_id,
        });
    }
    // A turn can answer before Codex acknowledges the start. Even a resume with no queued
    // messages carries its run's request for structured output.
    let opening = run_turn.as_ref().and_then(|(params, accepted)| {
        let mut messages = accepted.input.client_message_ids.iter();
        let opening = messages
            .next()
            .and_then(|first| QueueItemId::new(first).ok());
        let expects_structured_output = params.output_schema.is_some();
        (opening.is_some() || expects_structured_output || params.service_tier_for_turn.is_some())
            .then(|| CodexTurnOpening {
                output_speed_for_turn: params.service_tier_for_turn.clone(),
                opening,
                expects_structured_output,
                structured_output: None,
                later: messages
                    .filter_map(|message_id| QueueItemId::new(message_id).ok())
                    .collect(),
            })
    });
    record.delivery.starting_turns.push_back(CodexStartingTurn {
        run_id: begin.run_id,
        opening,
    });
    let params = run_turn.as_ref().map(|(params, _)| params.clone());
    let excluded_turns = held_target.map_or_default(|_| {
        let mut turns = record.turn_boundaries.clone();
        turns.extend(record.active_turns.iter().map(|(id, _)| id.clone()));
        turns
    });
    CodexTurnBeginAnswer::Ready(Box::new(CodexTurnSend {
        excluded_turns,
        connection,
        thread_id: record.thread_id.clone(),
        params,
        accepted: CodexAcceptedTurn {
            _payer: payer,
            adoption,
            review_speed,
            run_turn: run_turn.map(|(_, accepted)| accepted),
        },
    }))
}

impl CodexSessionRecord {
    /// A pending configuration or browser change must settle before a new turn.
    pub(crate) fn needs_turn_repair(&self) -> bool {
        self.is_config_fork_owed || self.needs_browser_reopen()
    }
}

/// Whether the current thread can use the checked permissions.
pub(crate) enum CodexTurnAuthority {
    /// The thread runs the checked config.
    Ready,
    /// The thread needs a fresh config before a turn may start.
    ForkOwed,
}

/// A model change or an account switch can remove automatic review after admission.
/// Ask goes through the same native settings update as a deliberate level change.
/// Fails if an existing gate was withdrawn or the provider cannot run at that level.
pub(crate) async fn check_turn_authority(
    record: &mut CodexSessionRecord,
    config_forks: &Arc<CodexConfigForks>,
    connection: &CodexAppServerConnection,
    model: Option<&str>,
    gate: Option<(RunId, &RunDelivery)>,
) -> Result<CodexTurnAuthority, CodexError> {
    if record.needs_turn_repair() {
        return Ok(CodexTurnAuthority::ForkOwed);
    }
    let level = record.effective_level();
    if let Some((run_id, delivery)) = gate {
        let current = delivery
            .current(run_id)
            .ok_or(CodexError::TurnWithdrawn { run_id })?;
        let actual = record.running_posture();
        if current != actual && !RunDelivery::is_manual_fallback(&current, &actual) {
            return Err(CodexError::Driver(
                permission_level_not_offered(current.permission_level()).into(),
            ));
        }
    }
    if level != PermissionLevel::Reviewed {
        return Ok(CodexTurnAuthority::Ready);
    }
    let allowed = read_allowed_levels(
        connection,
        Some(&record.thread_settings.working_directory),
        Some(model.unwrap_or(&record.thread_settings.model)),
    )
    .await;
    if !allowed
        .as_ref()
        .is_ok_and(|levels| levels.contains(&PermissionLevel::Reviewed))
    {
        if allowed
            .as_ref()
            .is_ok_and(|levels| !levels.contains(&PermissionLevel::Ask))
        {
            return Err(CodexError::Driver(
                permission_level_not_offered(level).into(),
            ));
        }
        record.require_manual_review(config_forks).await?;
    }
    // Recheck after the provider waits. Browser settings can change during
    // the read and a new apps reviewer takes effect only on a fresh thread.
    Ok(if record.needs_turn_repair() {
        CodexTurnAuthority::ForkOwed
    } else {
        CodexTurnAuthority::Ready
    })
}

// Codex keeps a successful settings change even if the following turn fails. Update the
// requested values at that acknowledgment, leaving its reported effort to the settings notice.
async fn apply_turn_settings(
    record: &mut CodexSessionRecord,
    connection: &CodexAppServerConnection,
    model: Option<&str>,
    effort: Option<&RequestedEffort>,
    level: PermissionLevel,
) -> Result<(), CodexError> {
    let settings = &record.thread_settings;
    let effort_changed =
        RequestedEffort::changes_for_turn(effort, settings.effort.as_ref(), model.is_some());
    let model = model.filter(|model| *model != settings.model);
    if model.is_none() && !effort_changed {
        return Ok(());
    }
    // Any window change has already passed through the required configuration fork.
    let selected = SelectedModel {
        model: model.unwrap_or(&settings.model).to_owned(),
        effort: effort.cloned(),
        larger_window: settings.model_context_window.and_then(SafeInt::new),
    };
    update_codex_session_mode(
        connection,
        &record.thread_id,
        record.session_mode,
        &selected.model,
        settings.mode_effort(Some(&selected)),
        level,
    )
    .await?;
    record.accept_selection(&selected);
    Ok(())
}

/// A run's turn as `turn/start` carries it, and what the turn changes once Codex accepts it: the
/// effective permission level determines the reviewer. Resolve the requested output speed
/// against the current model catalog. Commands run on the session's own
/// environment, added first where the service has not had it since its start. Fails as the
/// catalog read or the environment's add fails.
pub(crate) async fn compose_run_turn(
    record: &mut CodexSessionRecord,
    connection: &CodexAppServerConnection,
    turn: CodexTurnRequest,
) -> Result<(CodexTurnStartParams, CodexAcceptedRunTurn), CodexError> {
    let model = record.thread_settings.model.clone();
    record.prepare_daybreak(connection).await?;
    let output_speed_for_turn = turn.output_speed_for_turn;
    let (speed, programs) = prepare_turn_speed(
        connection,
        record,
        turn.output_speed,
        output_speed_for_turn.as_deref(),
        record.daybreak.can_use(),
    )
    .await?;
    let cyber_access_program = record.daybreak.choose_program(programs, &model)?;
    let environment_id = add_codex_session_environment(
        &record.service,
        connection,
        SessionEnvironment::conversation(
            record.session_id,
            record.thread_settings.agent.as_deref(),
        ),
    )
    .await?;
    let params = CodexTurnStartParams {
        cyber_access_program,
        skill_pack: std::sync::Arc::clone(&record.thread_settings.skill_pack),
        thread_id: record.thread_id.clone(),
        input: compose_codex_message_input(&turn.messages),
        approvals_reviewer: Some(compose_codex_approvals_reviewer(record.effective_level()).into()),
        // Every turn names its mode: Codex's own plan mode in Plan, its default in Build.
        collaboration_mode: Some(compose_codex_collaboration_mode(
            record.session_mode,
            model.clone(),
            record.thread_settings.mode_effort(None),
        )),
        model: turn.model,
        client_user_message_id: turn.client_message_ids.first().cloned(),
        turn_trigger: None,
        root_turn_id: None,
        output_schema: turn.output_schema,
        // The collaboration mode carries the turn's effort.
        effort: None,
        service_tier: compose_codex_service_tier(speed.sent.as_deref()),
        // Codex applies it to this turn's copy of the settings alone, and reads `default` as
        // standard.
        service_tier_for_turn: output_speed_for_turn.clone(),
        // A resumed or forked conversation carries none until its next turn names it.
        environments: Some(compose_codex_relay_environments(
            &environment_id,
            &record.thread_settings.working_directory,
        )),
    };
    Ok((
        params,
        CodexAcceptedRunTurn {
            speed,
            input: CodexTurnInput {
                // An unanswered continuation may later adopt a turn Codex started itself.
                opening_mode: None,
                messages: turn.messages,
                client_message_ids: turn.client_message_ids,
                output_speed_for_turn,
                model,
            },
        },
    ))
}

/// Settles a turn's start on the record with Codex's outcome, on the session's task: the run
/// leaves the runs whose turn is starting; a started turn is routed to the run, unless a turn of
/// another run already took its id, which fails the start; a start that started no turn lets a
/// fork owed meanwhile go on; one whose outcome is unknown stops the run's turn where its first
/// frame named one and lets the session's conversation go. A failed start gives the session back
/// its binding. Answers the speed report a turn that already ended settled at.
pub(crate) async fn settle_codex_turn_start(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexRunCallDependencies,
    run_id: RunId,
    accepted: CodexAcceptedTurn,
    outcome: CodexTurnStartOutcome,
) -> Result<Option<CodexSettledOutputSpeed>, CodexError> {
    let record = &mut *task.record;
    // Still starting when Codex answered before the turn's first frame, which carries its opening
    // to the route below.
    let opening = record
        .delivery
        .starting_turns
        .iter()
        .position(|starting| starting.run_id == run_id)
        .and_then(|at| record.delivery.starting_turns.remove(at))
        .and_then(|starting| starting.opening);
    let turn_id = match outcome {
        CodexTurnStartOutcome::Started { turn_id } => turn_id,
        CodexTurnStartOutcome::NotStarted(error) => {
            dependencies.adoptions.undo(record, accepted.adoption);
            note_start_settled(dependencies, record);
            return Err(error);
        }
        CodexTurnStartOutcome::Unclear(error) => {
            dependencies.adoptions.undo(record, accepted.adoption);
            abandon_unclear_turn(dependencies, record, run_id).await;
            return Err(error);
        }
    };
    // Codex took the run's input into a turn it started by itself, which the run claimed as it
    // started; a turn another run holds cannot be this run's.
    if let Some(holder) = record.active_turn_run(&turn_id)
        && holder != run_id
    {
        tracing::error!(
            session_id = %record.session_id,
            run_id = %run_id,
            holder_run_id = %holder,
            turn_id = turn_id.as_str(),
            "codex answered a run's turn start with a turn another run holds"
        );
        dependencies.adoptions.undo(record, accepted.adoption);
        return Err(CodexError::Transport {
            detail: format!(
                "Codex answered the turn start of run \"{run_id}\" with turn \"{turn_id}\", which \
                 another run holds."
            ),
            cause: None,
        });
    }
    let (settled, input) = match accepted.run_turn {
        Some(run_turn) => {
            let (settled, input) = apply_run_turn_acceptance(record, run_id, &turn_id, run_turn);
            (settled, Some(input))
        }
        None => (
            accepted.review_speed.and_then(|speed| {
                arm_codex_run_output_speed(record, turn_id.clone(), run_id, speed)
            }),
            None,
        ),
    };
    if route_accepted_turn(&dependencies.run_routes, record, run_id, &turn_id, opening) {
        if let Some(mut input) = input {
            // Codex can fold turn/start into an existing turn. Only the original opening
            // of this id can attest to its mode, never a later start or an adopted turn.
            let opening = record
                .delivery
                .turn_opening_by_turn_id
                .get(&turn_id)
                .and_then(|opening| opening.opening);
            if record.turn_input_by_turn_id.contains_key(&turn_id)
                || record.delivery.self_started_turn_ids.contains(&turn_id)
                || opening.is_none_or(|id| {
                    input.client_message_ids.first().map(String::as_str) != Some(id.text().as_str())
                })
            {
                input.opening_mode = None;
            }
            record.turn_input_by_turn_id.insert(turn_id, input);
        }
    } else {
        // The turn ended before its answer, while it still counted as starting.
        note_start_settled(dependencies, record);
    }
    Ok(settled)
}

/// Applies run `run_id`'s own turn `turn_id`, which Codex accepted, to the record: the conversation
/// takes its speed request, the run is armed to report the speed it settles at,
/// and each of its messages maps to the turn. Answers the speed report of a turn already over, and
/// the turn's input, which a faster-model retry sends again.
pub(crate) fn apply_run_turn_acceptance(
    record: &mut CodexSessionRecord,
    run_id: RunId,
    turn_id: &str,
    run_turn: CodexAcceptedRunTurn,
) -> (Option<CodexSettledOutputSpeed>, CodexTurnInput) {
    record.output_speed_request = run_turn.speed.requested.clone();
    // A thread settings notice cannot attest to a temporary tier.
    let settled = if run_turn.input.output_speed_for_turn.is_some() {
        None
    } else {
        arm_codex_run_output_speed(record, turn_id.to_owned(), run_id, run_turn.speed)
    };
    for client_message_id in &run_turn.input.client_message_ids {
        record
            .turn_id_by_client_message_id
            .insert(client_message_id.clone(), turn_id.to_owned());
    }
    (settled, run_turn.input)
}

/// Records an accepted turn's boundary and routes it to its run with `opening`, the messages it
/// opened on; `false` for a turn already over, which gets no route, since nothing would ever
/// retire it.
pub(crate) fn route_accepted_turn(
    run_routes: &CodexRunRoutes,
    record: &mut CodexSessionRecord,
    run_id: RunId,
    turn_id: &str,
    opening: Option<CodexTurnOpening>,
) -> bool {
    // Appended at acceptance, not completion: a completion-time ledger would omit interrupted and
    // failed turns and misname later positions.
    if !record
        .turn_boundaries
        .iter()
        .any(|boundary| boundary == turn_id)
    {
        record.turn_boundaries.push(turn_id.to_owned());
    }
    if record.is_turn_settled(turn_id) {
        return false;
    }
    if record.active_turn_run(turn_id).is_none() {
        add_run_turn(run_routes, record, turn_id.to_owned(), run_id, opening);
    }
    true
}

/// Routes the live turn `turn_id` to `run_id` as the newest, with the messages it opened on, and
/// binds the turn and the run to the record's session.
pub(crate) fn add_run_turn(
    run_routes: &CodexRunRoutes,
    record: &mut CodexSessionRecord,
    turn_id: String,
    run_id: RunId,
    opening: Option<CodexTurnOpening>,
) {
    if let Some(opening) = opening {
        record
            .delivery
            .turn_opening_by_turn_id
            .insert(turn_id.clone(), opening);
    }
    run_routes.add_active_turn(record, turn_id, run_id);
    run_routes.bind_run(run_id, record.session_id);
}

impl CodexTurnStartOutcome {
    /// A request that did not reach the socket or received an explicit refusal did
    /// not start the turn. A malformed success could still be a running turn.
    pub(crate) fn of_request(reply: Result<Box<RawValue>, CodexError>, method: &str) -> Self {
        match reply {
            Ok(reply) => match read_turn_id(&reply, method) {
                Ok(turn_id) => Self::Started { turn_id },
                Err(_) => Self::Unclear(receipt::unconfirmed(method)),
            },
            Err(
                error @ (CodexError::ProviderRequest { .. }
                | CodexError::TurnWithdrawn { .. }
                | CodexError::RequestTooLarge { .. }
                | CodexError::Transport { .. }),
            ) => Self::NotStarted(error),
            Err(error) => Self::Unclear(error),
        }
    }
}

impl CodexBindingAdoption {
    /// Whether the session had no binding before this adoption, so its first run records the
    /// conversations it left.
    pub(crate) fn is_first_binding(&self) -> bool {
        self.previous_binding_id.is_none()
    }
}

impl CodexBindingAdoptions {
    /// Makes `binding_id` the binding of `record`'s session.
    pub(crate) fn adopt(
        &self,
        record: &mut CodexSessionRecord,
        binding_id: RuntimeBindingId,
    ) -> CodexBindingAdoption {
        let generation = {
            let mut latest = self.lock();
            let generation = latest
                .get(&record.session_id)
                .map_or(1, |latest| latest + 1);
            latest.insert(record.session_id, generation);
            generation
        };
        let previous_binding_id = record.binding_id.replace(binding_id.clone());
        CodexBindingAdoption {
            binding_id,
            previous_binding_id,
            generation,
        }
    }

    /// Restores the binding `adoption` replaced, while it is still the session's latest adoption
    /// and the session still holds its binding.
    pub(crate) fn undo(&self, record: &mut CodexSessionRecord, adoption: CodexBindingAdoption) {
        let is_latest = self.lock().get(&record.session_id) == Some(&adoption.generation);
        if is_latest && record.binding_id.as_ref() == Some(&adoption.binding_id) {
            record.binding_id = adoption.previous_binding_id;
        }
    }

    /// Forgets a closed session's adoptions.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.lock().remove(&session_id);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, u64>> {
        lock(&self.latest_by_session)
    }
}

// A start that left no turn running: a fork owed meanwhile goes on, since no turn's end will come
// to say so.
fn note_start_settled(dependencies: &CodexRunCallDependencies, record: &CodexSessionRecord) {
    dependencies.config_forks.note_turn_settled(record);
}

// After a start whose outcome is unknown: the turn Codex may have accepted, where its first frame
// named it, is stopped, then the session's conversation is let go, so nothing of it runs on
// unseen. The service stays for its other conversations.
async fn abandon_unclear_turn(
    dependencies: &CodexRunCallDependencies,
    record: &CodexSessionRecord,
    run_id: RunId,
) {
    if let Some(turn_id) = record.newest_active_turn_for_run(run_id)
        && let Ok(connection) = record.service.connection()
        && let Err(error) = interrupt_codex_turn(&connection, &record.thread_id, turn_id).await
    {
        CodexTransportDiagnostic::TeardownStepFailed {
            step: CodexTeardownStep::TurnInterrupt,
            error: Box::new(error),
        }
        .report();
    }
    dependencies.disposal.dispose(record.session_id);
}
