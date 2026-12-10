//! What happens to a service's conversations when the service ends, comes back, is restarted or
//! moves to a new provider build: running turns end with the process, every conversation resumes
//! once it runs again, and the sessions hear what the person needs to: the crash loop that keeps
//! the service down, each restart that brought back a session whose turn the crash ended, and the
//! build a move left them on. The moves to a new build are in `build_move`,
//! what an exit drops from a session is in `dropped_turns`, and the resume in place a session's
//! task runs is in `in_place_resume`.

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
use sidekicks_provider::driver::contract::error::bound_failure_detail;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::UNSPECIFIED_PROVIDER_FAILURE_DETAIL;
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
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::lifecycle_call::let_go_codex_session_record;
use crate::session::slots::{CodexRecoveryGeneration, CodexSessionClaim, CodexSessionSlots};
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

pub(crate) mod build_move;
pub(crate) mod dropped_turns;
pub(crate) mod in_place_resume;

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
    // Whether each service's last exit has ended its sessions' turns, which a restart's notice
    // waits for so it reads every session that exit marked.
    turn_ends: HashMap<CodexServiceId, watch::Sender<bool>>,
    // The sessions whose restart waits for the resume the restart's recovery makes.
    restart_waits: HashMap<CodexServiceId, Vec<(SessionId, oneshot::Sender<DriverResumeResult>)>>,
    // The answers each restart carries to its session's held lead, until its resume.
    restart_continues: HashMap<SessionId, CodexHeldLeadContinue>,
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
    owed_resumes: HashMap<CodexServiceId, HashMap<CodexRecoveryGeneration, Vec<SessionId>>>,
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

    /// Marks the service's exit's turn ends as begun, in the service's own event order, so a
    /// restart's recovery spawned after it waits for [`Self::end_turns_on_exit`] to end them; a
    /// recovery already waiting on an earlier exit waits for this one's too.
    pub(crate) fn begin_turn_ends(&self, service: &CodexService) {
        self.lock()
            .turn_ends
            .entry(service.id())
            .or_insert_with(|| watch::channel(false).0)
            .send_replace(false);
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
        let owed: Vec<SessionId> = service
            .attached_sessions()
            .iter()
            .map(CodexSessionInboundSender::session_id)
            .collect();
        let mut state = self.lock();
        state.last_generation += 1;
        let generation = CodexRecoveryGeneration(state.last_generation);
        for session_id in &owed {
            self.dependencies.slots.owe_resume(*session_id, generation);
        }
        state
            .owed_resumes
            .entry(service.id())
            .or_default()
            .insert(generation, owed);
        generation
    }

    /// Ends every turn the service's sessions held with its process, in the order a kept message
    /// needs: the sessions taken out of the daemon's provider processes, each run's turns ended,
    /// then the turns' safety holds, then the held presses of `Allow once` released, and only then
    /// the queue told the process is gone, which settles the messages the process kept. The
    /// conversations stay to be resumed. With no `exit` read, a lasting service a former daemon
    /// started, each run ends as one with an exit does, naming its provider with no exit, and the
    /// daemon's log says how it ended could not be read.
    pub(crate) async fn end_turns_on_exit(
        &self,
        service: &Arc<CodexService>,
        exit: Option<ProcessExit>,
    ) {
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
        for inbound in service.attached_sessions() {
            let session_id = inbound.session_id();
            let Ok(dropped) =
                call_codex_session(&inbound, |reply| CodexSessionCall::DropTurns { reply }).await
            else {
                // The session closed meanwhile; its close ended what it held.
                continue;
            };
            if !dropped.run_ids.is_empty() {
                self.lock()
                    .owed_restart_notices
                    .entry(service.id())
                    .or_default()
                    .insert(session_id);
            }
            for run_id in dropped.run_ids.iter().chain(&dropped.helper_run_ids) {
                self.end_run_on_exit(service, session_id, *run_id, exit.as_ref())
                    .await;
            }
            // A session whose task ended has no hold left to end.
            let _ended =
                call_codex_session(&inbound, |reply| CodexSessionCall::EndSafetyHolds { reply })
                    .await;
            if let (Some(binding_id), Some(denials)) = (
                &dropped.binding_id,
                self.dependencies.reviewer_denials.port(),
            ) {
                denials.release_held_presses(binding_id);
            }
            if let Some(listener) = self.dependencies.process_gone.port() {
                listener.process_gone(session_id);
            }
        }
        self.dependencies.release.forget_service(service.id());
        if let Some(turn_ends) = self.lock().turn_ends.get(&service.id()) {
            turn_ends.send_replace(true);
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
            self.dependencies.release.resubscribe_service(service).await;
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

    /// Tells every session on a service that stays down after its crash window filled, naming how
    /// its process last ended, the newest end recovery read, else, for a loop of failed restarts
    /// after an end the daemon could not read, `start_failure`, the failure of the restart that
    /// filled the window. A loop with neither, whose ends no wait read, posts nothing. The queue
    /// hears each session's process gone first, so its next run opens it again.
    pub(crate) async fn crash_loop(
        &self,
        service: &Arc<CodexService>,
        start_failure: Option<&CodexError>,
    ) {
        let sessions = self.report_sessions_gone(service);
        let exit = {
            let mut state = self.lock();
            state
                .held_by_crash_loop
                .insert(service.id(), sessions.clone());
            state.last_exit.get(&service.id()).cloned()
        };
        let (exit_code, signal, silent_seconds, start_failure) = match (exit, start_failure) {
            (Some(ProcessExit::Code(ended)), _) => (Some(ended.exit_code), None, None, None),
            (Some(ProcessExit::Signal(ended)), _) => (None, Some(ended.signal), None, None),
            (Some(ProcessExit::Silent(ended)), _) => (None, None, Some(ended.silent_seconds), None),
            (None, Some(failure)) => (
                None,
                None,
                None,
                Some(bound_failure_detail(
                    &failure.to_string(),
                    UNSPECIFIED_PROVIDER_FAILURE_DETAIL.clone(),
                )),
            ),
            (None, None) => {
                tracing::warn!(
                    provider_account_id = service
                        .provider_account_id()
                        .as_ref()
                        .map(ProviderAccountId::as_str),
                    "a codex service stays down after a crash loop whose ends no wait read"
                );
                return;
            }
        };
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
                },
            )
            .await;
        }
    }

    /// Tells the queue each session on a service that stays down, its start having failed, that
    /// its process is gone, so its next run opens it again.
    pub(crate) fn start_failed(&self, service: &CodexService) {
        self.report_sessions_gone(service);
    }

    /// The restart of `session_id`'s service by the person or a send: one its crash loop left down
    /// starts again and its recovery resumes every conversation on it, this session's among them,
    /// whose result it answers; on a service that runs, the session's conversation is resumed in
    /// place. Either resume carries `held_lead_continue` to the session's held lead. `None` when
    /// the session holds no live record on the service. Fails as the start fails.
    pub(crate) async fn restart_for_person(
        &self,
        service: &Arc<CodexService>,
        session_id: SessionId,
        held_lead_continue: Option<CodexHeldLeadContinue>,
    ) -> Result<Option<DriverResumeResult>, CodexError> {
        let (answer, answered) = oneshot::channel();
        let is_crash_looped = {
            let mut state = self.lock();
            if let Some(held) = held_lead_continue {
                state.restart_continues.insert(session_id, held);
            }
            let is_crash_looped = state.held_by_crash_loop.contains_key(&service.id());
            if is_crash_looped {
                state
                    .restart_waits
                    .entry(service.id())
                    .or_default()
                    .push((session_id, answer));
            }
            is_crash_looped
        };
        if let Err(error) = service
            .restart_after_crash_loop(service.dependencies().startup_timeout)
            .await
        {
            let mut state = self.lock();
            state.restart_continues.remove(&session_id);
            if let Some(waits) = state.restart_waits.get_mut(&service.id()) {
                waits.retain(|(waiting, _)| *waiting != session_id);
            }
            return Err(error);
        }
        if is_crash_looped {
            // Dropped unanswered when the recovery found no record of the session.
            let answered = answered.await.ok();
            self.lock().restart_continues.remove(&session_id);
            return Ok(answered);
        }
        let Some(inbound) = service
            .attached_sessions()
            .into_iter()
            .find(|inbound| inbound.session_id() == session_id)
        else {
            self.lock().restart_continues.remove(&session_id);
            return Ok(None);
        };
        Ok(self
            .resume_session(service, &inbound, never_left(), None)
            .await)
    }

    // Tells the queue the process of every session on `service`, which stays down, is gone, and
    // answers those sessions. Every resume the service's recoveries owed them is let go first, so
    // each reads down by the notice and the queue forgets it.
    fn report_sessions_gone(&self, service: &CodexService) -> HashSet<SessionId> {
        let sessions: HashSet<SessionId> = service
            .attached_sessions()
            .iter()
            .map(CodexSessionInboundSender::session_id)
            .collect();
        let owed = self.lock().owed_resumes.remove(&service.id());
        for (generation, session_id) in owed
            .into_iter()
            .flatten()
            .flat_map(|(generation, owed)| owed.into_iter().map(move |id| (generation, id)))
        {
            self.dependencies
                .slots
                .settle_resume(session_id, generation);
        }
        if let Some(listener) = self.dependencies.process_gone.port() {
            for session_id in &sessions {
                listener.process_gone(*session_id);
            }
        }
        sessions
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
        for inbound in service.attached_sessions() {
            let session_id = inbound.session_id();
            let Some(result) = self
                .resume_session(service, &inbound, never_left(), Some(generation))
                .await
            else {
                continue;
            };
            let waits = self
                .lock()
                .restart_waits
                .get_mut(&service.id())
                .map_or_default(|waits| {
                    let (answered, waiting) = waits
                        .drain(..)
                        .partition(|(waiting, _)| *waiting == session_id);
                    *waits = waiting;
                    answered
                });
            for (_, answer) in waits {
                let _unheard = answer.send(result.clone());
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
        // A restart waiting on a session with no record here answers `None`, and a
        // session owed a resume that moved off the service meanwhile owes it no longer.
        let owed = {
            let mut state = self.lock();
            state.restart_waits.remove(&service.id());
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
        for session_id in owed.into_iter().flatten() {
            self.dependencies
                .slots
                .settle_resume(session_id, generation);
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
        let held_lead_continue = self.lock().restart_continues.remove(&session_id);
        let outcome = self
            .resume_claimed(service, inbound, writer_left, held_lead_continue, None)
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

    // The resume itself, the session's slot already claimed, under a binding whose cursor the
    // session directory opened first, so what the resumed conversation delivers at once is taken;
    // a binding that cannot be opened, the directory unregistered among the causes, fails the
    // relaunch with no resume, as the live service's refusal. The resume carries
    // `held_lead_continue` to the session's held lead, and answers once the lead is back, each
    // helper `released` names reopened after its unload on the service a move left. A session that
    // closed or was established anew meanwhile answers `None`, its opened binding forgotten
    // through a failed relaunch.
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
                    .open_relaunch_binding(session_id, binding_id.clone())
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
                provider_failure_detail: bound_failure_detail(
                    "The session closed or opened anew while its conversation resumed.",
                    UNSPECIFIED_PROVIDER_FAILURE_DETAIL.clone(),
                ),
            };
            self.record_relaunch(service, session_id, gone).await;
        }
        resumed
    }

    // Hands the relaunch to the session directory, which records its binding; a failed resume is
    // logged, as the person sees it on the session's next request. A resumed conversation whose
    // binding was not recorded is let go, so none delivers under a binding with no row. Run under
    // the `claim` the resume ran under, so no other relaunch of the session opens before this one
    // is recorded.
    async fn report_relaunch(
        &self,
        service: &CodexService,
        claim: &CodexSessionClaim<'_>,
        session_id: SessionId,
        result: DriverResumeResult,
    ) {
        let is_resumed = matches!(result, DriverResumeResult::Resumed { .. });
        if let DriverResumeResult::Failed {
            provider_failure_detail,
            ..
        } = &result
        {
            tracing::warn!(
                %session_id,
                detail = provider_failure_detail.as_str(),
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
            Ok(listener) => listener.session_relaunched(session_id, result).await,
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
            let _ended = turn_ends.wait_for(|is_done| *is_done).await;
        }
        // The crash loop is over once the service runs again; a session it held that this restart
        // did not bring back stays owed, beside each whose turn an exit ended, for the next restart
        // that brings it back.
        let owed: HashSet<SessionId> = {
            let mut state = self.lock();
            let held = state.held_by_crash_loop.remove(&service.id());
            let marks = state.owed_restart_notices.entry(service.id()).or_default();
            marks.extend(held.into_iter().flatten());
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
