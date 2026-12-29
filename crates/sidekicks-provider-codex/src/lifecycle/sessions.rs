//! A Codex session's life: its create, resume and restart, a fork of its conversation,
//! a move to a new build, its close and the daemon's stop, the purge of its conversations, whether
//! its run starts a process, its process state, the run a tool call came from, and the messages a
//! continue sent that Codex took.

use std::error::Error;
use std::sync::Arc;

use futures::future::join_all;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_tools::{AgentToolCaller, AgentToolRoute, AgentToolTarget};
use sidekicks_provider::driver::callback_tool::CallbackToolStanding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::contract::{ServiceWake, SessionLaunch};
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::native_helpers::{AGENT_LIST, AGENT_MESSAGE, AGENT_RUN};
use sidekicks_provider::driver::prior_usage::read_prior_emitted;
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading, WrittenItems};
use sidekicks_provider::driver::run_control::{
    FindTakenMessagesParams, ReceiptTarget, TakenMessages,
};
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, CreateSessionParams, DriverResumeResult, MoveSessionToForkParams,
    MoveSessionToForkResult, ProviderBuildTarget, ProviderSessionHandle, PurgeSessionParams,
    ResumeSessionParams, ResumedBinding, ResumedRequests, ResumedRunHalt, SessionCloseCause,
};
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use tokio::time::{Instant, timeout_at};

use super::{CODEX_SERVICE_STARTUP_TIMEOUT, CodexDriver, CodexDriverParts};
use crate::DESCRIPTOR;
use crate::run::turn_end_waiters::{CodexRecordExit, CodexTurnWait};
use crate::run::turn_interrupt::interrupt_codex_turn;
use crate::service::home::CodexConversationHome;
use crate::service::supervisor::CodexService;
use crate::session::calls::{call_codex_session, wait_for_codex_turns};
use crate::session::errors::{CodexError, CodexSessionSlotState};
use crate::session::history::find_codex_receipts;
use crate::session::history::record::read_codex_record_after;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::lifecycle_call::{
    CodexLifecycleCall, call_codex_lifecycle, let_go_codex_session_record,
};
use crate::session::purge::purge_codex_conversations;
use crate::session::slots::{CODEX_LET_GO_TIMEOUT, CodexSessionClaim, no_live_session_refusal};

/// The members of a tool call's `_meta` that name the conversation that made it and the call.
#[derive(Deserialize)]
struct CodexToolCallMeta {
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
    #[serde(rename = "turnId")]
    turn_id: Option<String>,
    #[serde(rename = "callId")]
    call_id: Option<String>,
    #[serde(rename = "x-codex-turn-metadata")]
    turn: Option<CodexTurnMeta>,
}

#[derive(Deserialize)]
struct CodexTurnMeta {
    thread_id: String,
    turn_id: String,
}

impl CodexDriverParts {
    /// Work attached to the session can outlive its current lead record.
    pub(super) fn holds_session(&self, id: SessionId) -> bool {
        self.side_questions.holds_session(id)
            || self.release.holds_session(id)
            || self.hand_off.has_requests(id)
    }

    fn forget_closed_record(&self, session_id: SessionId) {
        self.adoptions.forget_session(session_id);
        self.stopped_helpers.forget_session(session_id);
        self.call_checks.forget_session(session_id);
        self.views.forget_thread_paths(session_id);
    }
}

impl CodexDriver {
    /// Opens a session on a fresh conversation on its account's service. Fails with
    /// `CodexError::SessionAlreadyLive` while the session holds a live record or a transition,
    /// and as the establishment fails, nothing left behind.
    pub(crate) async fn create_session(
        &self,
        params: CreateSessionParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        self.create_conversation(self.parts()?, &params).await
    }

    /// Creates one conversation in its own set of session slots.
    pub(super) async fn create_conversation(
        &self,
        parts: &Arc<CodexDriverParts>,
        params: &CreateSessionParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        let session_id = params.session_id;
        parts.slots.check_free(session_id)?;
        let claim = parts.slots.claim_establishing(session_id).await?;
        // A create that claimed the slot behind another create finds its record.
        if claim.live().is_some() {
            return Err(CodexError::SessionAlreadyLive {
                session_id,
                holder_state: CodexSessionSlotState::Live,
            }
            .into());
        }
        let (handle, established) = parts.establishment.create(params).await?;
        let opened = parts
            .establishment
            .open(established, UsageAxisCounts::default(), false)
            .await;
        claim.install(opened.record.inbound.clone());
        self.spawn_session_task(parts, opened);
        Ok(handle)
    }

    /// Rejoins the original live actor or opens the stored conversation with its saved settings.
    /// Local refusals keep their actions. The held lead's continue the params
    /// carry reaches its lead in the turn the adoption starts, or is steered into the
    /// continuation Codex runs for it once the session's task runs. Fails with
    /// `CodexError::SessionClosed` when the session closed while the resume waited behind the
    /// close.
    pub(crate) async fn resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<DriverResumeResult, DriverError> {
        let parts = self.parts()?;
        let session_id = params.session_id;
        let claim = parts.slots.claim_establishing(session_id).await?;
        if let Some(inbound) = claim.live() {
            return Ok(parts
                .recovery
                .resume_live(claim, &inbound, &params, None)
                .await?);
        }
        self.resume_claimed(parts, claim, &params).await
    }

    /// Reopen only the recorded conversation while its slot is held vacant.
    /// A refusal leaves the slot empty and preserves the driver's action.
    pub(super) async fn resume_claimed(
        &self,
        parts: &Arc<CodexDriverParts>,
        claim: CodexSessionClaim<'_>,
        params: &ResumeSessionParams,
    ) -> Result<DriverResumeResult, DriverError> {
        let session_id = params.session_id;
        let resumed = parts.establishment.resume_by_handle(params).await?;
        let mut result = resumed.result;
        let Some(mut established) = resumed.established else {
            return Ok(result);
        };
        parts.recovery.forget_session_marks(session_id);
        let prior_emitted = read_prior_emitted(
            &self.ports.usage,
            DESCRIPTOR.provider_id(),
            session_id,
            &params.resume_handle,
        )
        .await;
        for helper in established.restored_helpers_mut() {
            helper.prior_emitted = read_prior_emitted(
                &self.ports.usage,
                DESCRIPTOR.provider_id(),
                session_id,
                &helper.thread_id,
            )
            .await;
        }
        let answer_steer = established.take_answer_steer();
        let inbound = {
            let opened = parts
                .establishment
                .open(established, prior_emitted, true)
                .await;
            let inbound = opened.record.inbound.clone();
            claim.install(inbound.clone());
            self.spawn_session_task(parts, opened);
            inbound
        };
        if let Some(answer_steer) = answer_steer {
            parts
                .answer_steers
                .send(answer_steer, &inbound, &mut result)
                .await;
        }
        Ok(result)
    }

    /// The restart of a session whose service stayed down, by the person or a send: the service of
    /// the home that holds its conversation starts again and its recovery resumes the session with
    /// the rest; a session the service holds no record of is resumed as a resume is. Either resume
    /// carries the person's answers the session's held lead is owed. Fails as the service's start
    /// fails.
    pub(crate) async fn restart_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<DriverResumeResult, DriverError> {
        let parts = self.parts()?;
        let service = parts
            .registry
            .session_service(
                params.session_id,
                &params.provider_account_id,
                CodexConversationHome::checked(&params.runtime_metadata)?,
            )
            .await?;
        if let Some(result) = parts.recovery.restart_for_person(&service, &params).await? {
            return Ok(result);
        }
        // A restart that lost its original receiver cannot replace a new owner.
        let claim = parts.slots.claim_establishing(params.session_id).await?;
        if claim.live().is_some() {
            return Err(no_live_session_refusal(params.session_id).into());
        }
        self.resume_claimed(parts, claim, &params).await
    }

    /// Moves the live session onto a fork of its conversation after a recorded boundary. Fails
    /// with `CodexError::Transport` with no live record, and as the fork fails.
    pub(crate) async fn move_session_to_fork(
        &self,
        params: MoveSessionToForkParams,
    ) -> Result<MoveSessionToForkResult, DriverError> {
        let parts = self.parts()?;
        let claim = parts.slots.claim_establishing(params.session_id).await?;
        let Some(inbound) = claim.live() else {
            return Err(no_live_session_refusal(params.session_id).into());
        };
        let moved = call_codex_session(&inbound, |reply| CodexSessionCall::MoveToFork {
            params,
            reply,
        })
        .await??;
        Ok(moved)
    }

    /// Moves the sessions of each of the driver's services not serving the installed build onto
    /// it; run at every check, so a service a failed move left behind moves at the next. None is
    /// live before the session pieces are composed.
    pub(crate) fn reconcile_build(&self, target: &ProviderBuildTarget) {
        if let Some(parts) = self.parts.get() {
            parts.recovery.move_to_provider_build(target);
        }
    }

    /// Deletes every conversation the session opened from its account's home, and its helpers'
    /// role files, and drops the instruction files and folder kept for it; a service that leaves a
    /// delete unanswered is restarted through the recovery, its other sessions' conversations
    /// resumed on the new process. Fails with every step that failed, after the rest were tried,
    /// and as the session pieces cannot be composed.
    pub(crate) async fn purge_session(
        &self,
        params: PurgeSessionParams,
    ) -> Result<(), DriverError> {
        self.sessions.views.forget_thread_paths(params.session_id);
        purge_codex_conversations(
            &self.registry,
            &self.parts()?.recovery,
            &self.helper_roles_folder,
            CODEX_SERVICE_STARTUP_TIMEOUT,
            &params,
        )
        .await?;
        Ok(())
    }

    /// Closes the session: its command list, side questions and asks go, and a live record's close
    /// is marked, so a turn that ends now ends as closed and no turn starts, and its turns are
    /// stopped; then, after any transition in flight settles, each run the record held ends as the
    /// daemon's intended close, and the record is let go; the conversations it moved off are
    /// released last, and the instruction files and folder kept for it go once the record is. A
    /// session with no record needs nothing more.
    pub(crate) async fn close_session(
        &self,
        params: CloseSessionParams,
    ) -> Result<(), DriverError> {
        let Some(parts) = self.parts.get() else {
            return Ok(());
        };
        if params.cause == SessionCloseCause::Transfer {
            return self.release_for_transfer(parts, params.session_id).await;
        }
        self.close_conversation(parts, params.session_id).await;
        Ok(())
    }

    // Claim exactly one session. Never interrupt turns, stop a service or run close hooks.
    async fn release_for_transfer(
        &self,
        parts: &CodexDriverParts,
        session_id: SessionId,
    ) -> Result<(), DriverError> {
        let claim = parts.slots.claim_establishing(session_id).await?;
        if parts.holds_session(session_id) {
            return Err(DriverError::SessionTurnInFlight { session_id });
        }
        if let Some(inbound) = claim.live() {
            let (service, threads) =
                call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::ReleaseIdle { reply })
                    .await?
                    .ok_or(DriverError::SessionTurnInFlight { session_id })?;
            // Unsubscribe can return before the provider releases its file. Capture
            // still has to acquire each native writer lock after this bounded wait.
            let deadline = Instant::now() + crate::service::supervisor::CODEX_UNLOAD_TIMEOUT;
            for thread in threads {
                if !service.await_unloaded(&thread, deadline).await {
                    break;
                }
            }
        }
        claim.close();
        self.forget_session_readings(parts, session_id);
        parts.forget_closed_record(session_id);
        Ok(())
    }

    fn forget_session_readings(&self, parts: &CodexDriverParts, session_id: SessionId) {
        parts.provider_commands.forget_session(session_id);
        if parts.independent_agent.is_none() {
            for service in self.registry.services() {
                service.forget_session_reading(&session_id);
            }
        }
        parts.hand_off.forget_session(session_id);
        parts.peer_delivery.forget_session(session_id);
        parts.recovery.forget_session_marks(session_id);
    }

    /// Retires one inbound queue, its commands, requests, routes and native helpers.
    pub(super) async fn close_conversation(
        &self,
        parts: &Arc<CodexDriverParts>,
        session_id: SessionId,
    ) {
        self.forget_session_readings(parts, session_id);
        // Before the claim, which refuses run control while it holds the slot; a transition in
        // flight runs no turn. The side questions' copies are let go beside the session's own
        // interrupts, so a wedged service holds neither behind the other.
        let (mut runs, ()) = futures::join!(
            async {
                match parts.slots.require_live(session_id) {
                    Ok(inbound) => stop_closing_turns(parts, &inbound).await,
                    Err(_no_record) => Vec::new(),
                }
            },
            parts.side_questions.forget_session(session_id),
        );
        let claim = parts.slots.claim_closing(session_id).await;
        if let Some(inbound) = claim.live() {
            // A task that let its record go first holds no run. A run whose interrupted turn
            // already ended is held no more, and its end is the close's all the same.
            let held =
                call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::BeginClose { reply })
                    .await
                    .unwrap_or_default();
            for run_id in held {
                if !runs.contains(&run_id) {
                    runs.push(run_id);
                }
            }
            for run_id in runs {
                if let Err(error) = parts.engine.end_turn_on_close(run_id).await {
                    tracing::warn!(
                        error = &*error as &(dyn std::error::Error + 'static),
                        %session_id,
                        %run_id,
                        "the run of a closed codex session could not be ended"
                    );
                }
            }
            if let Ok(hooks) = call_codex_session(&inbound, |reply| {
                CodexSessionCall::ReadClosingHooks { reply }
            })
            .await
            {
                futures::future::join_all(
                    hooks
                        .into_iter()
                        .map(|hook| hook.send("SessionEnd", serde_json::json!({"reason":"other"}))),
                )
                .await;
            }
            let_go_codex_session_record(&inbound, CodexRecordExit::SessionClosed).await;
        }
        parts
            .release
            .forget_session(&session_id, parts.independent_agent)
            .await;
        claim.close();
        // Clean up all state keyed solely by session while the close still owns it.
        parts.forget_closed_record(session_id);
        let cleanup = if parts.independent_agent.is_none() {
            let cleanup = self.forget_relayed_commands(session_id);
            if let Err(error) = crate::session::helper_roles::remove_codex_helper_roles(
                &self.helper_roles_folder,
                session_id,
            )
            .await
            {
                tracing::warn!(error = &error as &(dyn std::error::Error + 'static), %session_id, "could not remove private helper files");
            }
            Some(cleanup)
        } else {
            None
        };
        drop(claim);
        if let Some(cleanup) = cleanup {
            cleanup.await;
        }
    }

    /// Shuts the driver down as the daemon stops, every step ended by `deadline` and the first one
    /// it cuts logged. A record let go here sends nothing, so a later daemon resumes its
    /// conversation by its handle.
    pub(crate) async fn shutdown(&self, intent: DaemonStopIntent, deadline: Instant) {
        // No establishment starts from here, and the export drain ends at once, refusing what its
        // hand-off still holds.
        self.tasks.close();
        self.exports.stop();
        self.export_tasks.close();
        self.sessions.slots.refuse_establishing();
        let mut cut_step = None;
        // Every side question's copy stops first, since its service may outlive the daemon: a live
        // session's copy whose turn started is let go here, a resting session's by its own task,
        // and one still starting its turn by its ask. A copy whose let-go the deadline cuts runs
        // its turn on until its service's next start.
        let copies_stopped = async {
            if let Some(parts) = self.parts.get() {
                parts.side_questions.stop_every_copy().await;
            }
        };
        if timeout_at(deadline, copies_stopped).await.is_err() {
            cut_step = Some("stopping the side questions' copies");
        }
        // A service the daemon does not own runs on, so its open turns are interrupted.
        if intent == DaemonStopIntent::Stop {
            self.interrupt_joined_turns(deadline).await;
        }
        // Every service the driver dials stops before the records go, so no record let go sends
        // anything, no interrupt among it.
        self.registry.shutdown(intent, deadline).await;
        // Each transition in flight is waited out and each live record let go, so its session's
        // task ends; a record claimed past the deadline is dropped with the driver.
        let records_let_go = async {
            for run_id in self.agents.bound_runs() {
                self.release_agent_on_stop(run_id).await;
            }
            for session_id in self.sessions.slots.held_sessions() {
                let claim = self.sessions.slots.claim_closing(session_id).await;
                if let Some(inbound) = claim.live() {
                    let_go_codex_session_record(&inbound, CodexRecordExit::SessionContinues).await;
                    claim.vacate();
                }
            }
        };
        if timeout_at(deadline, records_let_go).await.is_err() {
            cut_step = cut_step.or(Some("letting each live record go"));
        }
        // The sessions' tasks first: a session still draining its queue charges what it cannot
        // file on the export tasks, so each such write is spawned before their wait begins.
        let tasks_ended = async {
            self.tasks.wait().await;
            self.export_tasks.wait().await;
        };
        if timeout_at(deadline, tasks_ended).await.is_err() {
            cut_step = cut_step.or(Some("waiting for the driver's tasks"));
        }
        if let Some(step) = cut_step {
            tracing::warn!(
                step,
                "the Codex driver's shutdown was cut at the stop's deadline"
            );
        }
    }

    /// The run behind a call of the daemon's tools: `_meta.threadId` names the conversation that
    /// made it, the session's own giving its running run and a helper's giving that helper's child
    /// run; `_meta.callId` is the call's own id, the one its `mcpToolCall` item carries, while
    /// `_meta.itemId` names the model item that started it, shared by every call of one code-mode
    /// cell. A `_meta` naming no conversation, or naming it with something other than text, gives
    /// no run.
    pub(crate) fn calling_run(
        &self,
        session_id: SessionId,
        route: AgentToolRoute,
        call_meta: Map<String, Value>,
    ) -> Option<AgentToolCaller> {
        let owner = route.listener?;
        let meta: CodexToolCallMeta = serde_json::from_value(Value::Object(call_meta)).ok()?;
        let thread_id = filter_non_empty(meta.thread_id)?;
        // Codex puts its native turn in the nested MCP metadata. Never
        // choose between two conflicting accounts of the requesting turn.
        let turn_id = match meta.turn {
            Some(turn) => {
                if turn.thread_id != thread_id || meta.turn_id.is_some_and(|id| id != turn.turn_id)
                {
                    return None;
                }
                Some(turn.turn_id)
            }
            None => meta.turn_id,
        };
        let independent = self.agents.live(owner.agent_id);
        let (views, routes) = match &independent {
            Some((session, parts)) if *session == session_id => (&parts.views, &parts.run_routes),
            Some(_) => return None,
            None => (&self.sessions.views, &self.sessions.run_routes),
        };
        // A retained listener must still name the same live payer, turn and caller
        // after a tool waits. Never resolve a replacement by agent id alone.
        let mut view = views.watch_tools(session_id, &owner)?;
        let authority = view.clone();
        let proxy = routes.proxy(session_id, &thread_id)?;
        let (retired, disconnected) = proxy.callback_lifetime()?;
        let delegates = matches!(&route.target, AgentToolTarget::Callback(name)
            if matches!(name.as_str(), AGENT_RUN | AGENT_MESSAGE | AGENT_LIST));
        let changed = routes.hook_ready.clone();
        let routes = Arc::downgrade(routes);
        let identify = move || {
            let routes = routes.upgrade()?;
            let proxy = routes.proxy(session_id, &thread_id)?;
            if !matches!(authority.has_changed(), Ok(false))
                || proxy.generation() != owner.generation
                || !proxy.is_live()
            {
                return None;
            }
            let turn = routes.callback_turn(session_id, &thread_id, turn_id.as_deref())?;
            let allowed = match (&turn.tools, &route.target) {
                (Some(grant), target) => grant.permits(target, &proxy),
                (None, AgentToolTarget::Server(binding)) => proxy.admits(binding),
                (None, _) => true,
            };
            allowed.then_some(turn)
        };
        let turn = identify()?;
        let run_id = turn.run_id;
        let scope = turn
            .tools
            .as_ref()
            .filter(|_| delegates)
            .map(|tools| Arc::new(tools.bridge_scope(&proxy)));
        let mut standing =
            CallbackToolStanding::new(None, move || identify().as_ref() == Some(&turn))
                .on_service(disconnected);
        standing.bridge_scope = scope;
        let original = standing.clone();
        let standing = standing.until(async move {
            loop {
                // Arm before rechecking the exact caller. An unrelated turn
                // may also have changed on the same driver's routes.
                let notified = changed.notified();
                if !original.is_current() {
                    return;
                }
                tokio::select! {
                    _ = view.changed() => return,
                    () = notified => {}
                    () = retired.cancelled() => return,
                }
            }
        });
        Some(AgentToolCaller {
            run_id,
            standing,
            opening_tool_name: None,
            tool_call_id: filter_non_empty(meta.call_id)
                .and_then(|call_id| ToolCallId::new(call_id).ok()),
        })
    }

    /// Where the session's process stands: a live record on a service that is up is `Live`; one
    /// being established again, or whose service is on its way back, is `Restarting`; one whose
    /// service its crash loop left down, or that the loop held down since it unloaded, is
    /// `StoppedAfterCrashLoop`; anything else, a closing session included, is `Down`. A read of the
    /// driver's own tables.
    pub(crate) fn session_process_state(&self, session_id: SessionId) -> SessionProcessState {
        match self.sessions.slots.describe_holder(session_id) {
            Some(CodexSessionSlotState::Establishing) => SessionProcessState::Restarting,
            None if self
                .parts
                .get()
                .is_some_and(|parts| parts.recovery.is_held_by_crash_loop(session_id)) =>
            {
                SessionProcessState::StoppedAfterCrashLoop
            }
            Some(CodexSessionSlotState::Closing) | None => SessionProcessState::Down,
            Some(CodexSessionSlotState::Live) => match self.sessions.views.service(session_id) {
                Some(service) if service.is_coming_back() => SessionProcessState::Restarting,
                Some(service) if service.is_serving() => SessionProcessState::Live,
                Some(service) if service.is_crash_looped() => {
                    SessionProcessState::StoppedAfterCrashLoop
                }
                Some(_) | None => SessionProcessState::Down,
            },
        }
    }

    /// A loaded session stays with its service across a service replacement.
    pub(crate) async fn check_session_start(
        &self,
        launch: SessionLaunch,
    ) -> Result<Option<ServiceWake>, DriverError> {
        let loaded = self.sessions.views.service(launch.session_id);
        self.registry
            .check_session_start(launch, loaded, &self.home_folder, &self.base_environment)
            .await
    }

    /// Charge a process start unless this exact home already has a connection.
    /// Estimates never register a service or prepare a guest.
    pub(crate) async fn starts_process(&self, launch: SessionLaunch) -> bool {
        let loaded = if launch.is_fresh {
            None
        } else {
            self.sessions
                .views
                .command_source(launch.session_id)
                .filter(|source| source.provider_account_id == launch.provider_account_id)
                .map(|source| source.service)
        };
        match self.registry.session_service_read(&launch, loaded).await {
            Ok((Some(service), _)) => {
                service.personal_home_changed() || service.connection().is_err()
            }
            Ok((None, _)) | Err(_) => true,
        }
    }

    /// The same session actor that holds the notifications owns the interrupt.
    pub(crate) async fn halt_resumed_run(
        &self,
        halt: ResumedRunHalt,
    ) -> Result<ResumedRequests, DriverError> {
        let session_id = halt.binding.session_id;
        let run_id = halt.run_id;
        let parts = self.parts()?;
        let inbound = parts.slots.require_live(session_id)?;
        let (connection, interrupted) = call_codex_session(&inbound, |reply| {
            CodexSessionCall::HaltResumed { halt, reply }
        })
        .await??;
        Ok(ResumedRequests {
            interrupted,
            ..parts
                .hand_off
                .retained_requests(session_id, run_id, &connection)
        })
    }

    /// Releases the session's pending notifications after every resumed run has been compared.
    pub(crate) async fn release_resumed_deliveries(
        &self,
        binding: ResumedBinding,
        written_items: WrittenItems,
    ) -> Result<(), DriverError> {
        let inbound = self.sessions.slots.require_live(binding.session_id)?;
        call_codex_session(&inbound, |reply| CodexSessionCall::ReleaseResumed {
            binding_id: binding.binding_id,
            written_items,
            reply,
        })
        .await?
        .map_err(DriverError::from)
    }

    /// Compares this run against its own thread on the resumed service.
    pub(crate) async fn read_record_after(
        &self,
        params: ReadRecordParams,
    ) -> Result<RecordReading, DriverError> {
        let session_id = params.session_id;
        let (service, connection, thread_id) = if params.subagent_id.is_none()
            && self.sessions.slots.describe_holder(session_id).is_none()
        {
            // A failed hand-over has already closed the interrupted lead. Recheck
            // that exact conversation without adopting a turn or waking its helpers.
            let leg = self
                .read_session_leg(session_id)
                .await?
                .filter(|leg| leg.id == params.binding_id && leg.run_id == params.run_id)
                .ok_or_else(|| no_live_session_refusal(session_id))?;
            let (service, id) = self
                .stored_conversation(session_id, leg)
                .await?
                .ok_or_else(|| no_live_session_refusal(session_id))?;
            self.sessions.slots.check_free(session_id)?;
            let connection = service.connection()?;
            (service, connection, id)
        } else {
            let inbound = self.sessions.slots.require_live(session_id)?;
            let helper = params.subagent_id.as_ref().map(|id| id.as_str().to_owned());
            let reading = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id: helper.clone(),
                reply,
            })
            .await?;
            if helper.as_ref() == Some(&reading.thread_id) {
                return Err(no_live_session_refusal(session_id).into());
            }
            (
                reading.service,
                reading.connection?,
                helper.unwrap_or(reading.thread_id),
            )
        };
        read_codex_record_after(
            &connection,
            &thread_id,
            service.conversation_reference(&thread_id),
            params,
            &self.shell_lines,
            &self.shells.snapshot().line_shells,
        )
        .await
    }

    /// Open the service of a live or stored conversation without starting another turn.
    /// A session that has never run has no thread to query.
    pub(super) async fn session_conversation(
        &self,
        session_id: SessionId,
    ) -> Result<Option<(Arc<CodexService>, String)>, DriverError> {
        if let Some(view) = self.sessions.views.conversation(session_id) {
            return Ok(Some((view.service, view.thread_id)));
        }
        let Some(leg) = self.read_session_leg(session_id).await? else {
            return Ok(None);
        };
        self.stored_conversation(session_id, leg).await
    }

    async fn stored_conversation(
        &self,
        session_id: SessionId,
        leg: RuntimeBinding,
    ) -> Result<Option<(Arc<CodexService>, String)>, DriverError> {
        let Some(thread_id) = leg.resume_handle else {
            return Ok(None);
        };
        let service = self
            .registry
            .session_service(
                session_id,
                &leg.spawn_config.provider_account_id,
                CodexConversationHome::checked(&leg.runtime_metadata)?,
            )
            .await?;
        service
            .ensure_started(service.dependencies().startup_timeout)
            .await?;
        Ok(Some((service, thread_id)))
    }

    /// Only a recorded client id can settle its input. A missing conversation
    /// cannot distinguish an unsent message from one not yet projected.
    pub(crate) async fn find_taken_messages(
        &self,
        params: FindTakenMessagesParams,
    ) -> Result<TakenMessages, DriverError> {
        let writes = self
            .ports
            .message_taken
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .written_messages(params.session_id, params.message_ids)
            .await?;
        if writes.is_empty() {
            return Ok(TakenMessages::default());
        }
        let session = params.session_id;
        let (conversation, helper) = match params.target {
            None => (self.session_conversation(session).await?, None),
            Some(ReceiptTarget::Helper {
                binding,
                subagent_id,
            }) if binding.provider_name == DESCRIPTOR.provider_id() => (
                self.stored_conversation(session, *binding).await?,
                Some(subagent_id),
            ),
            Some(ReceiptTarget::Helper { .. } | ReceiptTarget::Relay { .. }) => {
                return Ok(TakenMessages::from_record(&writes, |_| false, false));
            }
        };
        let Some((service, thread_id)) = conversation else {
            return Err(DriverError::Internal(
                "Codex has no conversation to check for this message.".into(),
            ));
        };
        let connection = service.connection()?;
        Ok(find_codex_receipts(&connection, &thread_id, helper.as_ref(), &writes).await?)
    }

    // Sends `turn/interrupt` for every open turn of each live session on a service the daemon does
    // not own, all at once, and waits for the answers until `deadline`. One refused, failed or
    // still unanswered then is logged and never sent again; the next start tries again.
    async fn interrupt_joined_turns(&self, deadline: Instant) {
        let mut interrupts = Vec::new();
        for session_id in self.sessions.slots.held_sessions() {
            let Some(conversation) = self.sessions.views.conversation(session_id) else {
                continue;
            };
            if conversation.service.kind().is_daemons_own() {
                continue;
            }
            let turn_ids = self.sessions.views.open_turn_ids(session_id);
            if turn_ids.is_empty() {
                continue;
            }
            let connection = match conversation.service.connection() {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        error = &error as &(dyn Error + 'static),
                        "the Codex service a stopped session runs on could not be reached, so its \
                         open turns are not interrupted"
                    );
                    continue;
                }
            };
            for turn_id in turn_ids {
                let connection = Arc::clone(&connection);
                let thread_id = conversation.thread_id.clone();
                interrupts.push(async move {
                    if let Err(error) =
                        interrupt_codex_turn(&connection, &thread_id, &turn_id).await
                    {
                        tracing::warn!(
                            %session_id,
                            %turn_id,
                            error = &error as &(dyn Error + 'static),
                            "Codex did not take the interrupt of a stopped session's open turn"
                        );
                    }
                });
            }
        }
        if timeout_at(deadline, join_all(interrupts)).await.is_err() {
            tracing::warn!(
                "Codex had not answered every interrupt of the stopped sessions' open turns by the \
                 stop's deadline, so the ones still waiting are withdrawn"
            );
        }
    }
}

// Marks the close on the live record `inbound` reaches, so a turn that ends now ends as closed and
// a turn start is refused, then interrupts each run it holds through run control, since Codex keeps
// a turn running once no client is subscribed: a live turn is interrupted, and a start in flight is
// withdrawn, its turn interrupted once Codex names it. Codex answers an interrupt once the turn
// stopped, so the close waits for each answer and for the session to go idle within the let-go's
// bound, and past it goes on, logged. Answers the runs it interrupted.
async fn stop_closing_turns(
    parts: &CodexDriverParts,
    inbound: &CodexSessionInboundSender,
) -> Vec<RunId> {
    let session_id = inbound.session_id();
    // A task that let its record go first holds no run.
    let Ok(runs) =
        call_codex_lifecycle(inbound, |reply| CodexLifecycleCall::BeginClose { reply }).await
    else {
        return Vec::new();
    };
    let stopped = tokio::time::timeout(CODEX_LET_GO_TIMEOUT, async {
        futures::future::join_all(runs.iter().map(|run_id| async move {
            if let Err(error) = parts.run_control.interrupt_run(*run_id).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    %run_id,
                    "the turn of a closing codex session's run could not be interrupted"
                );
            }
        }))
        .await;
        // A record let go meanwhile has no turn left to wait for.
        let _idle = wait_for_codex_turns(inbound, CodexTurnWait::Idle, None).await;
    })
    .await;
    if stopped.is_err() {
        tracing::warn!(
            %session_id,
            "a closing codex session's turns did not stop within the close's bound"
        );
    }
    runs
}
