//! Restores sessions when their shared service comes back or moves to a new build. The running
//! turns end with the old process, and each resumed session reports the restart or its failure.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::bound_provider_words;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::ports::{ProcessGoneListener, SessionRelaunchListener};
use sidekicks_provider::driver::session_control::{DriverResumeResult, ProviderBuildChange};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::run::state_entry::ProviderProcessExit;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{oneshot, watch};
use tokio_util::task::TaskTracker;

use self::build_move::ServiceRestart;
use self::in_place_resume::{CodexInPlaceResumeCall, CodexReleasedConversations};
use crate::DESCRIPTOR;
use crate::rate_limits::CodexRateLimitFiling;
use crate::run::turn_end_waiters::CodexRecordExit;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::events::CodexServiceRecoveryCause;
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::call_codex_session;
use crate::session::conversation_release::CodexConversationRelease;
use crate::session::errors::CodexError;
use crate::session::establishment::answer_steer::CodexAnswerSteers;
use crate::session::establishment::continuation::CodexHeldLeadContinue;
use crate::session::establishment::{
    CodexInPlaceOutcome, CodexSessionEstablishment, compose_failed_resume,
};
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::lifecycle_call::let_go_codex_session_record;
use crate::session::slots::{CodexRecoveryGeneration, CodexSessionClaim, CodexSessionSlots};
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

pub(crate) mod build_move;
pub(crate) mod dropped_turns;
pub(crate) mod in_place_resume;
mod restart;

/// Answers whether the runtime that still wrote a conversation let it go, so a refused resume is
/// tried again; `false` ends the tries.
pub(crate) type CodexWriterLeft = Box<dyn FnMut() -> BoxFuture<'static, bool> + Send>;

/// What recovery acts through.
pub(crate) struct CodexServiceRecoveryDependencies {
    /// The sessions' slots, each resume claimed in its session's.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The establishment, which resumes a conversation in place.
    pub(crate) establishment: Arc<CodexSessionEstablishment>,
    /// The services, which a build move replaces and retires.
    pub(crate) services: Arc<CodexServiceRegistry>,
    /// The conversations sessions moved off, held while their commands run.
    pub(crate) release: Arc<CodexConversationRelease>,
    /// The run engine's end of the turns a process left.
    pub(crate) run_ends: Arc<dyn RunHost>,
    /// The run engine's dispatch, which takes the sessions' notices and a lost run's end.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// Sends the person's answers to a held lead whose continuation Codex still runs.
    pub(crate) answer_steers: Arc<CodexAnswerSteers>,
    /// Lets a block's `Allow once` be pressed again once its process ended.
    pub(crate) reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
    /// The queue's intake of a session whose process ended.
    pub(crate) process_gone: Arc<PortRegistration<Arc<dyn ProcessGoneListener>>>,
    /// The session directory's intake of a resume recovery started.
    pub(crate) session_relaunched: Arc<PortRegistration<Arc<dyn SessionRelaunchListener>>>,
    /// The account's rate-limit readings, read again after each restart and reconnect.
    pub(crate) rate_limits: CodexRateLimitFiling,
    /// The driver's tracked tasks: the moves to a new build and a replaced service's retirement.
    pub(crate) tasks: TaskTracker,
}

/// What recovery remembers between a service's events, by service.
#[derive(Default)]
struct RecoveryState {
    // How each service's process last ended since it last ran again, which its crash loop's
    // notice names.
    last_exit: HashMap<CodexServiceId, ProcessExit>,
    // The sessions each service's crash loop told it stays down, owed the restart notice.
    held_by_crash_loop: HashMap<CodexServiceId, HashSet<SessionId>>,
    // The sessions owed the restart notice once a restart brings them back: each whose running
    // turn the service's exit ended, and each its crash loop held that a restart did not bring
    // back.
    owed_restart_notices: HashMap<CodexServiceId, HashSet<SessionId>>,
    // A restart waits for every outstanding exit so its notice sees all marked sessions.
    turn_ends: HashMap<CodexServiceId, watch::Sender<usize>>,
    // The sessions whose restart waits for the resume the restart's recovery makes.
    restart_waits: HashMap<CodexServiceId, Vec<restart::RestartWait>>,
    // The services a build move left, from the wait for their held conversations to be let go
    // until they retired.
    retiring: HashSet<CodexServiceId>,
    // How many moves toward each service are under way, which keep it from retiring.
    moving_toward: HashMap<CodexServiceId, usize>,
    // The build change each service a build move started beside another was started for, which a
    // session reaching it from an older service is told of.
    replacement_changes: HashMap<CodexServiceId, Option<ProviderBuildChange>>,
    // The services whose requested restart has not ended, so a second request joins it.
    restarting: HashMap<CodexServiceId, ServiceRestart>,
    // The terminal services whose replacement a restart asked for has not taken their place, each
    // with the latest build change a request brought, which the moved sessions are told of.
    replacing: HashMap<CodexServiceId, Option<ProviderBuildChange>>,
    // The sessions each service that came back owes a resume, by recovery, until that recovery
    // resumed them.
    owed_resumes:
        HashMap<CodexServiceId, HashMap<CodexRecoveryGeneration, Vec<CodexSessionInboundSender>>>,
    // The last recovery minted.
    last_generation: u64,
}

/// Keeps each service's conversations through its exits, restarts, reconnects and build moves.
pub(crate) struct CodexServiceRecovery {
    dependencies: CodexServiceRecoveryDependencies,
    state: Mutex<RecoveryState>,
}

impl CodexServiceRecovery {
    /// Recovery acting through `dependencies`.
    pub(crate) fn new(dependencies: CodexServiceRecoveryDependencies) -> Self {
        Self {
            dependencies,
            state: Mutex::new(RecoveryState::default()),
        }
    }

    /// Remembers `exit` as the service's last, for a crash loop's notice to name; called in the
    /// service's own event order, ahead of the exit's other work.
    pub(crate) fn remember_exit(&self, service: &CodexService, exit: ProcessExit) {
        self.lock().last_exit.insert(service.id(), exit);
    }

    /// Takes the service's remembered exit once it runs again, so a later crash loop names only
    /// its own, answering it for the restart's record; called in the service's own event order.
    pub(crate) fn take_exit(&self, service: &CodexService) -> Option<ProcessExit> {
        self.lock().last_exit.remove(&service.id())
    }

    /// Drops what is kept for `service`, which was stopped for good and forgotten, so no session
    /// is on it and nothing restarts it: its last exit, the sessions its crash loop held, the
    /// restarts waiting on it, which then answer none, the build change it was started
    /// for and its retiring mark, since a move begun later finds it off its home and goes on.
    pub(crate) fn forget_retired(&self, service: &CodexService) {
        let id = service.id();
        let mut state = self.lock();
        state.last_exit.remove(&id);
        state.held_by_crash_loop.remove(&id);
        state.owed_restart_notices.remove(&id);
        state.turn_ends.remove(&id);
        state.restart_waits.remove(&id);
        state.replacement_changes.remove(&id);
        state.retiring.remove(&id);
    }

    /// Whether a service's crash loop holds the session down, the session loaded or not.
    pub(crate) fn is_held_by_crash_loop(&self, session_id: SessionId) -> bool {
        self.lock()
            .held_by_crash_loop
            .values()
            .any(|held| held.contains(&session_id))
    }

    /// Drops the session's crash-loop hold and the restart notice it is owed on any service, once a
    /// resume other than a restart's recovery brings it up or it closes, so a later restart posts
    /// none it does not owe; a service's crash loop stays marked while it lasts.
    pub(crate) fn forget_session_marks(&self, session_id: SessionId) {
        let mut state = self.lock();
        for held in state.held_by_crash_loop.values_mut() {
            held.remove(&session_id);
        }
        for owed in state.owed_restart_notices.values_mut() {
            owed.remove(&session_id);
        }
    }

    /// Marks every session on a service that came back as owed its resume by a new recovery, in
    /// the service's own event order before the service reads as up, so none reads live and no
    /// move or run reaches its conversation until [`Self::recover`] of the answered recovery
    /// claimed its slot.
    pub(crate) fn owe_resumes(&self, service: &CodexService) -> CodexRecoveryGeneration {
        let owed = service.attached_sessions();
        let mut state = self.lock();
        state.last_generation += 1;
        let generation = CodexRecoveryGeneration(state.last_generation);
        // Close registration before the first await. A caller that arrives
        // later takes its own session claim and its own receipt.
        if let Some(sessions) = state.held_by_crash_loop.remove(&service.id()) {
            state
                .owed_restart_notices
                .entry(service.id())
                .or_default()
                .extend(sessions);
            if let Some(waits) = state.restart_waits.get_mut(&service.id()) {
                for wait in waits {
                    wait.generation.get_or_insert(generation);
                }
            }
        }
        for sender in &owed {
            self.dependencies
                .slots
                .owe_resume(sender.session_id(), generation);
        }
        state
            .owed_resumes
            .entry(service.id())
            .or_default()
            .insert(generation, owed);
        generation
    }

    /// Capture the queues and subscriptions in service event order. A later launch
    /// can open conversations before the task runs or while a queue answers.
    pub(crate) fn end_turns_on_exit(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        exit: Option<ProcessExit>,
    ) -> impl Future<Output = ()> + use<> {
        self.lock()
            .turn_ends
            .entry(service.id())
            .or_insert_with(|| watch::channel(0).0)
            .send_modify(|pending| *pending += 1);
        let cleanup = self.dependencies.release.forget_service(service.id());
        if exit.is_none() {
            tracing::warn!(
                provider_account_id = service
                    .provider_account_id()
                    .as_ref()
                    .map(ProviderAccountId::as_str),
                "a codex service ended, and how it ended could not be read"
            );
        }
        self.dependencies
            .establishment
            .forget_service_process(service);
        let leads = service
            .attached_sessions()
            .into_iter()
            .map(|inbound| (inbound, true));
        let agents = service
            .attached_agents()
            .into_iter()
            .map(|inbound| (inbound, false));
        // Enqueue before returning to the supervisor. Neither a delayed unsubscribe nor
        // another session's teardown can order this after the next launch's resume.
        let drops: Vec<_> = leads
            .chain(agents)
            .map(|(inbound, is_lead)| {
                let (reply, dropped) = oneshot::channel();
                let _closed =
                    inbound.push(CodexSessionInbound::Call(CodexSessionCall::DropTurns {
                        service: service.id(),
                        reply,
                    }));
                (inbound.session_id(), is_lead, dropped)
            })
            .collect();
        let recovery = Arc::clone(self);
        let service = Arc::clone(service);
        async move {
            cleanup.await;
            for (session, is_lead, dropped) in drops {
                if let Ok(dropped) = dropped.await {
                    recovery
                        .end_conversation_turns(&service, session, is_lead, dropped, exit.as_ref())
                        .await;
                }
            }
            if let Some(turn_ends) = recovery.lock().turn_ends.get(&service.id()) {
                turn_ends.send_modify(|pending| *pending -= 1);
            }
        }
    }

    // Only leads schedule session restart notices and tell the queue the process ended.
    async fn end_conversation_turns(
        &self,
        service: &Arc<CodexService>,
        session_id: SessionId,
        is_lead: bool,
        dropped: dropped_turns::CodexDroppedTurns,
        exit: Option<&ProcessExit>,
    ) {
        if is_lead && !dropped.run_ids.is_empty() {
            let mut state = self.lock();
            if state.turn_ends.contains_key(&service.id()) {
                state
                    .owed_restart_notices
                    .entry(service.id())
                    .or_default()
                    .insert(session_id);
            }
        }
        for run_id in dropped.run_ids.iter().chain(&dropped.helper_run_ids) {
            self.end_run_on_exit(service, session_id, *run_id, exit)
                .await;
        }
        if let (Some(binding_id), Some(denials)) = (
            &dropped.binding_id,
            self.dependencies.reviewer_denials.port(),
        ) {
            denials.release_held_presses(binding_id);
        }
        if is_lead && let Some(listener) = self.dependencies.process_gone.port() {
            listener.process_gone(session_id);
        }
    }

    /// Resumes every conversation of a service that runs again: after a crash, a reconnect or a
    /// restart of a crash loop by the person or a send, settling the resumes `generation` owed.
    /// After a reconnect the conversations held for their running commands are subscribed to again
    /// first. A restart is recorded with `ended`, how the process it replaced ended, where that was
    /// read. A restart, the daemon's own after a crash or one of a crash loop by the person or a
    /// send, writes one `ProviderRestarted` on each session it brought back whose running turn the
    /// crash ended or whose crash loop held it; a reconnect writes none.
    pub(crate) async fn recover(
        &self,
        service: &Arc<CodexService>,
        cause: CodexServiceRecoveryCause,
        generation: CodexRecoveryGeneration,
        ended: Option<ProcessExit>,
    ) {
        if cause == CodexServiceRecoveryCause::Reconnect {
            self.dependencies
                .release
                .resubscribe_service(service, &self.dependencies.services)
                .await;
        }
        let resumed = self.resume_all(service, generation).await;
        if cause == CodexServiceRecoveryCause::Reconnect {
            CodexTransportDiagnostic::ServiceReconnected {
                provider_account_id: service.provider_account_id(),
                conversations: resumed
                    .iter()
                    .map(|(_, thread_id, _)| thread_id.clone())
                    .collect(),
            }
            .report();
        } else {
            report_restarted(service, cause, ended.as_ref(), &resumed);
            self.announce_restart(service, &resumed).await;
        }
        if let Err(error) = self.dependencies.rate_limits.read(service).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the codex account's rate limits could not be read after its service came back"
            );
        }
    }

    /// Publish the sessions and exit captured in the service's event order.
    pub(crate) async fn crash_loop(
        &self,
        service: &Arc<CodexService>,
        (sessions, exit): (HashSet<SessionId>, Option<ProcessExit>),
        start_failure: Option<&CodexError>,
    ) {
        let (exit_code, signal, silent_seconds, start_failure) = match (exit, start_failure) {
            (Some(ProcessExit::Code(ended)), _) => (Some(ended.exit_code), None, None, None),
            (Some(ProcessExit::Signal(ended)), _) => (None, Some(ended.signal), None, None),
            (Some(ProcessExit::Silent(ended)), _) => (None, None, Some(ended.silent_seconds), None),
            (None, Some(failure)) => (None, None, None, bound_provider_words(&failure.to_string())),
            (None, None) => (None, None, None, None),
        };
        // Read after the bound, so a restart failure with no words also names no cause.
        let is_end_unread = (exit_code.is_none()
            && signal.is_none()
            && silent_seconds.is_none()
            && start_failure.is_none())
        .then_some(true);
        for session_id in sessions {
            self.post_notice(
                service,
                session_id,
                SessionNotice::ProviderCrashLoop {
                    session_id,
                    provider: DESCRIPTOR.provider_id(),
                    exit_code,
                    signal: signal.clone(),
                    silent_seconds,
                    start_failure: start_failure.clone(),
                    is_end_unread,
                },
            )
            .await;
        }
    }

    /// Settle the pending starts and publish loss of the service in event order.
    /// A crash loop holds these sessions until the service recovers.
    pub(crate) fn report_sessions_gone(
        &self,
        service: &CodexService,
        crash_loop: bool,
    ) -> (HashSet<SessionId>, Option<ProcessExit>) {
        let sessions: HashSet<SessionId> = service
            .attached_sessions()
            .iter()
            .map(CodexSessionInboundSender::session_id)
            .collect();
        let (owed, exit) = {
            let mut state = self.lock();
            state.restart_waits.remove(&service.id());
            if crash_loop {
                state
                    .held_by_crash_loop
                    .insert(service.id(), sessions.clone());
            }
            (
                state.owed_resumes.remove(&service.id()),
                state.last_exit.get(&service.id()).cloned(),
            )
        };
        for (generation, sender) in owed
            .into_iter()
            .flatten()
            .flat_map(|(generation, owed)| owed.into_iter().map(move |id| (generation, id)))
        {
            self.dependencies
                .slots
                .settle_resume(sender.session_id(), generation);
        }
        if let Some(listener) = self.dependencies.process_gone.port() {
            for session_id in &sessions {
                listener.process_gone(*session_id);
            }
        }
        (sessions, exit)
    }

    /// Resumes every conversation the service holds, each inside its session's slot, reports each
    /// relaunch and answers each resumed session with its conversation and result; settles the
    /// resumes `generation` owed, a later recovery's left owed.
    async fn resume_all(
        &self,
        service: &Arc<CodexService>,
        generation: CodexRecoveryGeneration,
    ) -> Vec<(SessionId, String, DriverResumeResult)> {
        let mut resumed = Vec::new();
        let owed = self
            .lock()
            .owed_resumes
            .get(&service.id())
            .and_then(|by_generation| by_generation.get(&generation))
            .cloned()
            .unwrap_or_default();
        for inbound in owed {
            let session_id = inbound.session_id();
            let mut wait = self.take_restart_wait(service, generation, &inbound);
            let held = wait.as_mut().and_then(|wait| wait.held.take());
            let Some(result) = self
                .resume_session(service, &inbound, never_left(), Some(generation), held)
                .await
            else {
                continue;
            };
            if let Some(wait) = wait {
                let _unheard = wait.answer.send(result.clone());
            }
            let thread_id = match &result {
                DriverResumeResult::Resumed { resume_handle, .. } => {
                    resume_handle.as_str().to_owned()
                }
                DriverResumeResult::Failed { .. } | DriverResumeResult::Deferred { .. } => {
                    String::new()
                }
            };
            resumed.push((session_id, thread_id, result));
        }
        // Release this generation's unmatched waiters. A displaced session
        // must not receive the result of another service's resume.
        let owed = {
            let mut state = self.lock();
            if let Some(waits) = state.restart_waits.get_mut(&service.id()) {
                waits.retain(|wait| wait.generation != Some(generation));
                if waits.is_empty() {
                    state.restart_waits.remove(&service.id());
                }
            }
            let owed_by_service = state.owed_resumes.get_mut(&service.id());
            let owed = owed_by_service.and_then(|owed| owed.remove(&generation));
            if state
                .owed_resumes
                .get(&service.id())
                .is_some_and(HashMap::is_empty)
            {
                state.owed_resumes.remove(&service.id());
            }
            owed
        };
        for sender in owed.into_iter().flatten() {
            self.dependencies
                .slots
                .settle_resume(sender.session_id(), generation);
        }
        resumed
    }

    // Resumes one session's conversation in place on `service` inside its slot, settling the resume
    // `generation` owed it, and reports the relaunch; `None` when the session closed or was
    // established anew meanwhile. A conversation the live service refused to resume, or whose
    // binding could not be opened, lets the session's record go, so it reads down; one the service
    // went down under keeps its record for the service's next recovery or a restart of it.
    // Either way the queue, told once the session's process is gone, opens it again on its next
    // run.
    async fn resume_session(
        &self,
        service: &Arc<CodexService>,
        inbound: &CodexSessionInboundSender,
        writer_left: CodexWriterLeft,
        generation: Option<CodexRecoveryGeneration>,
        held: Option<CodexHeldLeadContinue>,
    ) -> Option<DriverResumeResult> {
        let session_id = inbound.session_id();
        let claimed = self.dependencies.slots.claim_establishing(session_id).await;
        // From here its claim reads it re-established, or it closed meanwhile.
        if let Some(generation) = generation {
            self.dependencies
                .slots
                .settle_resume(session_id, generation);
        }
        let claim = claimed.ok()?;
        if !claim.live().is_some_and(|live| live.same_receiver(inbound)) {
            return None;
        }
        // A build move can keep the same receiver while changing services.
        // The slot excludes another move through relaunch and settlement.
        let reading = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
            thread_id: None,
            reply,
        })
        .await
        .ok()?;
        if !Arc::ptr_eq(&reading.service, service) {
            return None;
        }
        let outcome = self
            .resume_claimed(service, inbound, writer_left, held, None)
            .await?;
        Some(self.settle_resumed(service, inbound, claim, outcome).await)
    }

    // What follows a resume run under `claim` on `service`, one rule for a recovery's resume and a
    // build move's: a conversation the live service refused, or whose binding could not be
    // opened, lets the session's record go, so it reads down, while one the service went down
    // under keeps it for that service's next recovery; the relaunch is reported under the claim;
    // and once the claim is let go, a failed resume tells the queue once that the session's
    // process is gone, so its next run opens it again. Answers the resume's result.
    async fn settle_resumed(
        &self,
        service: &CodexService,
        inbound: &CodexSessionInboundSender,
        claim: CodexSessionClaim<'_>,
        outcome: CodexInPlaceOutcome,
    ) -> DriverResumeResult {
        let session_id = inbound.session_id();
        let CodexInPlaceOutcome {
            result,
            is_service_lost,
        } = outcome;
        let is_failed = matches!(result, DriverResumeResult::Failed { .. });
        if is_failed && !is_service_lost {
            let_go_codex_session_record(inbound, CodexRecordExit::SessionContinues).await;
            claim.vacate();
        }
        self.report_relaunch(service, &claim, session_id, result.clone())
            .await;
        drop(claim);
        if is_failed && let Some(listener) = self.dependencies.process_gone.port() {
            listener.process_gone(session_id);
        }
        result
    }

    // Open this provider's cursor first so even immediate deliveries reach the right run.
    // A session closed or replaced while resuming answers `None` and forgets the cursor.
    async fn resume_claimed(
        &self,
        service: &Arc<CodexService>,
        inbound: &CodexSessionInboundSender,
        writer_left: CodexWriterLeft,
        held_lead_continue: Option<CodexHeldLeadContinue>,
        released: Option<CodexReleasedConversations>,
    ) -> Option<CodexInPlaceOutcome> {
        let session_id = inbound.session_id();
        let binding_id = mint_runtime_binding_id();
        let session_relaunched = &self.dependencies.session_relaunched;
        let function_legs = match session_relaunched.require_port() {
            Ok(listener) => {
                listener
                    .open_relaunch_binding(session_id, DESCRIPTOR.provider_id(), binding_id.clone())
                    .await
            }
            Err(unregistered) => Err(unregistered.into()),
        };
        let function_legs = match function_legs {
            Ok(function_legs) => function_legs,
            Err(cause) => {
                let error = CodexError::PortFailed {
                    port: session_relaunched.port_name(),
                    cause,
                };
                return Some(CodexInPlaceOutcome {
                    result: compose_failed_resume(None, &error).await,
                    is_service_lost: false,
                });
            }
        };
        let resume = CodexInPlaceResumeCall {
            establishment: Arc::clone(&self.dependencies.establishment),
            service: Arc::clone(service),
            binding_id,
            function_legs,
            writer_left,
            held_lead_continue,
            answer_steers: Arc::clone(&self.dependencies.answer_steers),
            released,
        };
        let resumed = call_codex_session(inbound, |reply| CodexSessionCall::ResumeInPlace {
            resume: Box::new(resume),
            reply,
        })
        .await
        .ok();
        if resumed.is_none() {
            let gone = DriverResumeResult::Failed {
                recovery_condition: RecoveryCondition::RecoveryNeeded,
                failure: "The session closed or opened anew while its conversation resumed."
                    .to_owned(),
                provider_failure_detail: None,
            };
            self.record_relaunch(service, session_id, gone).await;
        }
        resumed
    }

    // Hold the session's claim through the write. Release a conversation whose binding
    // could not be recorded so no delivery runs under a missing row.
    async fn report_relaunch(
        &self,
        service: &CodexService,
        claim: &CodexSessionClaim<'_>,
        session_id: SessionId,
        result: DriverResumeResult,
    ) {
        let is_resumed = matches!(result, DriverResumeResult::Resumed { .. });
        if let DriverResumeResult::Failed {
            failure,
            provider_failure_detail,
            ..
        } = &result
        {
            tracing::warn!(
                %session_id,
                failure,
                provider_words = provider_failure_detail.as_ref().map(FreeFormText::as_str),
                "a codex conversation could not be resumed after its service came back"
            );
        }
        if !self.record_relaunch(service, session_id, result).await && is_resumed {
            self.let_go_unrecorded(claim, session_id).await;
        }
    }

    // Whether the session directory recorded the relaunch; a failure, an unregistered directory
    // among the causes, is reported.
    async fn record_relaunch(
        &self,
        service: &CodexService,
        session_id: SessionId,
        result: DriverResumeResult,
    ) -> bool {
        let recorded = match self.dependencies.session_relaunched.require_port() {
            Ok(listener) => {
                super::slots::RECONCILING_SESSION
                    .scope(
                        session_id,
                        listener.session_relaunched(session_id, DESCRIPTOR.provider_id(), result),
                    )
                    .await
            }
            Err(unregistered) => Err(unregistered.into()),
        };
        let Err(error) = recorded else {
            return true;
        };
        CodexTransportDiagnostic::PortDeliveryFailed {
            provider_account_id: service.provider_account_id(),
            port: CodexDeliveryPort::SessionRelaunched,
            session_id: Some(session_id),
            error,
        }
        .report();
        false
    }

    // Lets a resumed conversation whose binding has no row go under the `claim` it resumed under,
    // as a resume lets a live record go, and tells the queue its process is gone, so the next
    // admission resumes it again.
    async fn let_go_unrecorded(&self, claim: &CodexSessionClaim<'_>, session_id: SessionId) {
        if let Some(inbound) = claim.live() {
            let_go_codex_session_record(&inbound, CodexRecordExit::SessionContinues).await;
            claim.vacate();
        }
        if let Some(listener) = self.dependencies.process_gone.port() {
            listener.process_gone(session_id);
        }
    }

    // `ProviderRestarted` on each session the restart resumed whose running turn the crash ended or
    // whose crash loop held it, each once.
    async fn announce_restart(
        &self,
        service: &Arc<CodexService>,
        resumed: &[(SessionId, String, DriverResumeResult)],
    ) {
        let turn_ends = self
            .lock()
            .turn_ends
            .get(&service.id())
            .map(watch::Sender::subscribe);
        if let Some(mut turn_ends) = turn_ends {
            // A sender dropped unsent went with a retired service, whose sessions owe nothing.
            let _ended = turn_ends.wait_for(|pending| *pending == 0).await;
        }
        // The crash loop is over once the service runs again; a session it held that this restart
        // did not bring back stays owed, beside each whose turn an exit ended, for the next restart
        // that brings it back.
        let owed: HashSet<SessionId> = {
            let mut state = self.lock();
            let marks = state.owed_restart_notices.entry(service.id()).or_default();
            resumed
                .iter()
                .filter(|(_, _, result)| matches!(result, DriverResumeResult::Resumed { .. }))
                .filter(|(session_id, _, _)| marks.remove(session_id))
                .map(|(session_id, _, _)| *session_id)
                .collect()
        };
        for (session_id, _, _) in resumed {
            if owed.contains(session_id) {
                self.post_notice(
                    service,
                    *session_id,
                    SessionNotice::ProviderRestarted {
                        session_id: *session_id,
                        provider: DESCRIPTOR.provider_id(),
                    },
                )
                .await;
            }
        }
    }

    // Ends one run whose turns the exit took through the run engine, which tells a helper's child
    // run by its own record: a lead's end names its provider, with the exit where it was read.
    async fn end_run_on_exit(
        &self,
        service: &CodexService,
        session_id: SessionId,
        run_id: RunId,
        exit: Option<&ProcessExit>,
    ) {
        let process_exit = ProviderProcessExit {
            provider: DESCRIPTOR.provider_id(),
            exit: exit.cloned(),
        };
        if let Err(error) = self
            .dependencies
            .run_ends
            .end_turn_on_process_exit(run_id, process_exit)
            .await
        {
            CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: service.provider_account_id(),
                port: CodexDeliveryPort::RunEnd,
                session_id: Some(session_id),
                error,
            }
            .report();
        }
    }

    // Posts `notice` on the session; the process that would order it among its rows is gone.
    async fn post_notice(
        &self,
        service: &CodexService,
        session_id: SessionId,
        notice: SessionNotice,
    ) {
        Box::pin(dispatch_delivery(
            &*self.dependencies.dispatch,
            DeliveryOrigin {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: service.provider_account_id(),
                raw_wire_type: None,
            },
            InboundDelivery::SessionNotice {
                session_id,
                notice: SessionNoticePostedPayload::Notice(notice),
            },
        ))
        .await;
    }

    fn lock(&self) -> MutexGuard<'_, RecoveryState> {
        lock(&self.state)
    }
}

// A resume that never waits for another writer: after a crash or a reconnect, nothing else holds
// the conversation.
fn never_left() -> CodexWriterLeft {
    Box::new(|| async { false }.boxed())
}

// Records that the service runs again in place of a process that ended, with how it ended where
// that was read, counted per account so a service that keeps ending shows.
fn report_restarted(
    service: &CodexService,
    cause: CodexServiceRecoveryCause,
    ended: Option<&ProcessExit>,
    resumed: &[(SessionId, String, DriverResumeResult)],
) {
    let mut details = serde_json::Map::from_iter([
        ("cause".to_owned(), json!(format!("{cause:?}"))),
        (
            "conversations".to_owned(),
            json!(
                resumed
                    .iter()
                    .map(|(_, thread_id, _)| thread_id.as_str())
                    .collect::<Vec<_>>()
            ),
        ),
    ]);
    let disposition_reason = match ended {
        Some(ProcessExit::Code(ended)) => {
            details.insert("exitCode".to_owned(), json!(ended.exit_code));
            "the Codex service ended and was started again"
        }
        Some(ProcessExit::Signal(ended)) => {
            details.insert("signal".to_owned(), json!(ended.signal));
            "the Codex service ended and was started again"
        }
        Some(ProcessExit::Silent(ended)) => {
            details.insert("silentSeconds".to_owned(), json!(ended.silent_seconds));
            "the Codex service answered nothing, so the daemon ended it and started it again"
        }
        None => "the Codex service ended unread and was started again",
    };
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: service.provider_account_id(),
        kind: DriverDiagnosticKind::ProviderRestarted,
        raw_wire_type: None,
        disposition_reason: disposition_reason.to_owned(),
        details,
    });
}

#[cfg(test)]
mod tests;
