//! Starting a Codex turn for a run: the person's words, picked skills and staged files, the turn's
//! model, speed, mode, reviewer and output schema, or Codex's own review of a set of changes, and
//! the route that lets the run's steers, interrupts and terminal find the turn. The session's task
//! checks and records the start and reads Codex's answer; the request goes between, off the task,
//! one turn start per session at a time. Codex runs a turn the daemon stopped until its end
//! arrives and folds a turn sent onto a busy conversation into the running one, so no turn starts
//! before every stopped turn and the person's compaction ended, and every wait and the request of
//! one start share the start's own deadline. A conversation that owes a fork onto a changed config
//! forks before the turn, once its turns settle. New starts wait for a pending login. A cold
//! resume can finish its own answer delivery under the payer it already reserved.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::SessionSpawnContextResolver;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::error::{DriverError, is_session_process_unavailable};
use sidekicks_provider::driver::contract::params_and_results::{RunOpeningItem, StartRunParams};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::ports::{MessageDispatch, MessageReceipt, MessageTakenListener};
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use sidekicks_provider::driver::session_messages::{EventGrant, RequestNotSent};
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, NoteEcho, NoteReceipt, NoteSubmission, SessionMessageReadingPublisher,
};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app_server_protocol::TURN_START_METHOD;
use crate::attachments::{compose_codex_text_input, resolve_codex_turn_message};
use crate::input_limit::{message_too_large_refusal, remaining_characters};
use crate::output_speed::CodexSettledOutputSpeed;
use crate::run::control::interrupt_codex_run;
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::run::start::record::{
    CodexAcceptedTurn, CodexTurnBegin, CodexTurnBeginAnswer, CodexTurnKind, CodexTurnRequest,
    CodexTurnSend, CodexTurnStartOutcome,
};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{call_codex_session, wait_for_codex_turns};
use crate::session::errors::CodexError;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::peer_delivery::CodexPeerGuard;
use crate::session::slots::CodexSessionSlots;
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

mod approval;
pub(crate) mod record;
mod review;

/// One submission, shared between turn/start and the opening Codex actually routed.
/// The hook can arrive before the start reply. Only the same turn can release its notes.
#[derive(Clone, Default)]
pub(crate) struct CodexOpeningNotes(Arc<Mutex<OpeningEvidence>>);

#[derive(Default)]
enum OpeningEvidence {
    #[default]
    Waiting,
    Started(String, NoteEcho),
    Blocked(String),
    Closed,
}

impl CodexOpeningNotes {
    // True only for an explicit refusal that raced this turn's start reply.
    fn started(&self, turn: &str, receipt: NoteEcho) -> bool {
        let mut evidence = lock(&self.0);
        match std::mem::replace(&mut *evidence, OpeningEvidence::Closed) {
            OpeningEvidence::Waiting => {
                *evidence = OpeningEvidence::Started(turn.to_owned(), receipt);
                false
            }
            OpeningEvidence::Blocked(blocked) => blocked == turn,
            OpeningEvidence::Closed | OpeningEvidence::Started(..) => false,
        }
    }

    /// Once the opening landed, a later hook can concern only a steer.
    pub(crate) fn echoed(&self) {
        *lock(&self.0) = OpeningEvidence::Closed;
    }

    /// Refuse the exact batch if the start reply came first, otherwise leave the
    /// evidence for that sender. A different turn's reply will resolve nothing.
    pub(crate) async fn blocked(&self, turn: &str) {
        let receipt = {
            let mut evidence = lock(&self.0);
            match std::mem::replace(&mut *evidence, OpeningEvidence::Closed) {
                OpeningEvidence::Waiting => {
                    *evidence = OpeningEvidence::Blocked(turn.to_owned());
                    return;
                }
                OpeningEvidence::Started(started, receipt) if started == turn => receipt,
                previous => {
                    *evidence = previous;
                    return;
                }
            }
        };
        receipt(NoteReceipt::Refused).await;
    }
}

/// How long a turn's start may take before it counts as not started. `turn/start` answers once
/// Codex accepted the turn, so it matches the ordinary request deadline.
pub(crate) const CODEX_TURN_START_TIMEOUT: Duration = Duration::from_secs(60);

/// What starting turns acts through.
pub(crate) struct CodexRunStartDependencies {
    /// Tracks settlement through shutdown when the caller leaves a start in flight.
    pub(crate) tasks: TaskTracker,
    /// The sessions' slots, through which a start reaches a session's queue.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The queue records the membership of each physical input before dispatch.
    pub(crate) message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    /// Only the session lead takes delivery notes.
    pub(crate) readings: Option<Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>>,
    /// The config forks a turn waits for and runs first.
    pub(crate) config_forks: Arc<CodexConfigForks>,
    /// The driver's run routes.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The run engine, which takes each run's settled output speed.
    pub(crate) engine: Arc<dyn RunHost>,
    /// Binds a message's staged files.
    pub(crate) attachments: Arc<dyn AttachmentResolver>,
    /// Resolves a review's base in the run's checkout.
    pub(crate) spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    /// The run engine's dispatch, which records a review's start.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
}

/// Starts turns for runs and routes each accepted turn to its run.
pub(crate) struct CodexRunStart {
    dependencies: CodexRunStartDependencies,
    /// Each session's turn starts and the requests sent apart from them, one at a time.
    turn_sends: KeyedLock<SessionId>,
    /// The withdrawal of each run's turn start in flight; never held across an await.
    withdrawals_by_run: Mutex<HashMap<RunId, CancellationToken>>,
}

// Keep polling the same request and reply after cancellation. Only the writer knows
// whether the request was already queued when its caller left.
struct PendingStart<'a> {
    tasks: &'a TaskTracker,
    withdrawn: CancellationToken,
    settlement: Option<BoxFuture<'static, Result<(), CodexError>>>,
}

impl Drop for PendingStart<'_> {
    fn drop(&mut self) {
        if let Some(settlement) = self.settlement.take() {
            self.withdrawn.cancel();
            self.tasks.spawn(async move {
                if let Err(error) = settlement.await
                    && !matches!(error, CodexError::TurnWithdrawn { .. })
                {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not finish a withdrawn Codex turn start"
                    );
                }
            });
        }
    }
}

/// The exact grants returned with the reservation of a turn or steer.
pub(crate) struct CodexInput<T> {
    /// Provider input.
    pub(crate) payload: T,
    /// Scoped messages included in this input.
    pub(crate) grants: Vec<BridgeGrant>,
}

impl<T> From<T> for CodexInput<T> {
    fn from(payload: T) -> Self {
        Self {
            payload,
            grants: Vec::new(),
        }
    }
}

impl CodexPeerGuard {
    /// Identify only a session's automatic follow-up through reopens and admission waits.
    pub(crate) fn watched_request(&self) -> Option<QueueItemId> {
        let Self::Event {
            grant, message_id, ..
        } = self
        else {
            return None;
        };
        matches!(grant, EventGrant::RequestWatch(_)).then_some(*message_id)
    }
}

impl CodexRunStart {
    /// Turn starts acting through `dependencies`.
    pub(crate) fn new(dependencies: CodexRunStartDependencies) -> Self {
        Self {
            dependencies,
            turn_sends: KeyedLock::new(),
            withdrawals_by_run: Mutex::new(HashMap::new()),
        }
    }

    /// Reserve one client id for this input. Fails before sending if a queue item changed.
    pub(super) async fn reserve_input(
        &self,
        session_id: SessionId,
        items: Vec<QueueItemId>,
    ) -> Result<Vec<BridgeGrant>, CodexError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        self.dependencies
            .message_taken
            .require_port()
            .map_err(|cause| CodexError::PortFailed {
                port: "message_taken",
                cause: Box::new(cause),
            })?
            .prepare_input(session_id, items)
            .await
            .map_err(CodexError::Driver)
    }

    /// Preserve this steer's own pending hand if a later one in the same resume fails.
    pub(super) fn keep_routed_steer(&self, session_id: SessionId, id: QueueItemId) {
        if let Some(queue) = self.dependencies.message_taken.port() {
            queue.message_receipt(
                session_id,
                MessageDispatch {
                    item_id: id,
                    provider_id: id,
                },
                MessageReceipt::Unanswered { priority: false },
            );
        }
    }

    /// Requests withdrawal of a start in flight, returning false when there is none.
    /// A turn already accepted stays routed if Codex cannot confirm its interrupt.
    pub(crate) fn withdraw_turn_start(&self, run_id: RunId) -> bool {
        // A successful start removes its token under this lock before reporting success.
        let starts = lock(&self.withdrawals_by_run);
        let Some(withdrawn) = starts.get(&run_id) else {
            return false;
        };
        withdrawn.cancel();
        true
    }

    /// Starts one run's turn on the binding the daemon opened for it, with its opening message or
    /// as Codex's own review of the changes it names, after a config fork in flight on the
    /// session, once every turn the daemon is stopping ended, every wait within one turn-start
    /// deadline. A run whose turn did not start keeps no route, and the session keeps the binding
    /// it had. Fails with `CodexError::SessionTurnInFlight` when a stopping turn outlived the
    /// deadline or a turn Codex started runs, with `CodexError::PortFailed` when the message's
    /// files cannot be read, and as the config fork and the request fail.
    pub(crate) async fn start_run(
        self: &Arc<Self>,
        params: StartRunParams,
        agent_opening: Option<Arc<ProviderSessionHandle>>,
        peer_guard: Option<CodexPeerGuard>,
    ) -> Result<(), CodexError> {
        let (content, attachments, skills) = match &params.opening.item {
            RunOpeningItem::Message {
                content,
                attachments,
                skills,
            } => (content, attachments, skills),
            RunOpeningItem::Review { target } => {
                return self
                    .start_queued_review(&params, *target, agent_opening)
                    .await;
            }
        };
        let opening = &params.opening;
        let session_id = opening.session_id;
        let run_id = params.run_id;
        // A run arriving while the conversation forks onto its new config runs on the fork.
        self.dependencies.config_forks.join(session_id).await;
        let inbound = self.dependencies.slots.require_live(session_id)?;
        let message = resolve_codex_turn_message(
            &*self.dependencies.attachments,
            &session_id,
            content,
            attachments,
            skills,
        )
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: "attachments",
            cause,
        })?;
        let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
        // Before the run's route is recorded: the end of its own interrupted turn forgets it.
        wait_out_stopped_turns(&inbound, &deadline).await?;
        let grants = self
            .reserve_input(session_id, vec![opening.message_id])
            .await?;
        let binding = CodexRunBinding {
            session_id,
            binding_id: opening.binding_id.clone(),
            agent_id: opening.agent_id,
            step_bound: params.step_bound,
        };
        let turn = CodexTurnRequest {
            held_target: None,
            messages: vec![message],
            client_message_ids: vec![opening.message_id.to_string()],
            model: params.model.map(|model| model.as_str().to_owned()),
            larger_window: params.larger_window,
            effort: params.effort,
            output_speed: params.output_speed.map(|level| level.as_str().to_owned()),
            output_speed_for_turn: params
                .output_speed_for_turn
                .map(|level| level.as_str().to_owned()),
            output_schema: params.output_schema.map(serde_json::Value::Object),
        };
        let begin = CodexTurnBegin {
            approval: None,
            peer_guard,
            agent_opening,
            delivery: params.delivery,
            grants,
            run_id,
            binding_id: opening.binding_id.clone(),
            turn: CodexTurnKind::Message(turn),
            withdrawn: CancellationToken::new(),
        };
        self.withdrawable(inbound, begin, deadline, Some(binding))
            .await
    }

    /// Starts one turn of `run_id` on the session `inbound` reaches and routes it to the run, on
    /// `binding_id`, after the fork onto any config the conversation still owes, waiting out every
    /// turn the daemon is stopping, every wait and the request within `deadline`. An unsent or
    /// refused start leaves the session usable. If a failure can hide an accepted turn, the daemon
    /// interrupts it and releases the conversation before reporting that failure.
    /// Fails as [`Self::start_run`] does, with `session.message.tooLarge` when the input passes
    /// Codex's limit, and with `CodexError::TurnWithdrawn` once `withdrawn`, or the run's
    /// interrupt through [`Self::withdraw_turn_start`], prevented or stopped the turn. A failed
    /// interrupt leaves an accepted turn running with its route.
    pub(crate) async fn start_turn(
        self: &Arc<Self>,
        inbound: &CodexSessionInboundSender,
        run_id: RunId,
        binding_id: RuntimeBindingId,
        turn: impl Into<CodexInput<CodexTurnRequest>>,
        withdrawn: Option<CancellationToken>,
        deadline: &CodexTurnEndDeadline,
    ) -> Result<(), CodexError> {
        let CodexInput {
            payload: turn,
            grants,
        } = turn.into();
        let begin = CodexTurnBegin {
            grants,
            approval: None,
            peer_guard: None,
            agent_opening: None,
            delivery: None,
            run_id,
            turn: CodexTurnKind::Message(turn),
            binding_id,
            withdrawn: withdrawn.unwrap_or_default(),
        };
        self.withdrawable(inbound.clone(), begin, deadline.clone(), None)
            .await
    }

    /// Runs `send` while no turn of `session_id` is being sent or awaits Codex's answer, holding
    /// the session's turn starts until it settles: for a goal, which changes what Codex starts
    /// next, and for the rewind, which stops the running turns and cuts the conversation back
    /// with no turn starting meanwhile.
    pub(crate) async fn send_apart_from_turn_starts<Answer>(
        &self,
        session_id: SessionId,
        send: impl Future<Output = Answer>,
    ) -> Answer {
        let _hold = self.turn_sends.acquire(session_id).await;
        send.await
    }

    /// Records the speed a run settled at; a failed write is reported.
    pub(crate) async fn record_settled_output_speed(&self, settled: CodexSettledOutputSpeed) {
        if let Err(error) = self
            .dependencies
            .engine
            .record_settled_output_speed(settled.session_id, settled.run_id, settled.state)
            .await
        {
            CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: Some(settled.provider_account_id),
                port: CodexDeliveryPort::OutputSpeed,
                session_id: Some(settled.session_id),
                error,
            }
            .report();
        }
    }

    // Poll inline until the start settles or its caller leaves. The same future owns the
    // session's send lock through any late answer and interrupt.
    async fn withdrawable(
        self: &Arc<Self>,
        inbound: CodexSessionInboundSender,
        begin: CodexTurnBegin,
        deadline: CodexTurnEndDeadline,
        opening: Option<CodexRunBinding>,
    ) -> Result<(), CodexError> {
        let run_id = begin.run_id;
        let withdrawn = begin.withdrawn.clone();
        let is_opening = opening.is_some();
        // Publish the route with this start so a previous failure cannot retire its replacement.
        let previous = {
            let mut starts = lock(&self.withdrawals_by_run);
            if let Some(binding) = opening {
                let routes = &self.dependencies.run_routes;
                routes.bind_run_delivery(run_id, binding);
                if let CodexTurnKind::Message(turn) = &begin.turn
                    && let Some(schema) = &turn.output_schema
                {
                    routes.keep_output_schema(run_id, schema.clone());
                }
            }
            starts.insert(run_id, withdrawn.clone())
        };
        if let Some(previous) = previous {
            previous.cancel();
        }
        let owner = Arc::clone(self);
        let mut pending = PendingStart {
            tasks: &self.dependencies.tasks,
            withdrawn,
            settlement: Some(Box::pin(async move {
                owner
                    .start_held(&inbound, begin, &deadline, is_opening)
                    .await
            })),
        };
        let result = pending
            .settlement
            .as_mut()
            .expect("the start is pending")
            .await;
        pending.settlement = None;
        result
    }

    async fn start_held(
        &self,
        inbound: &CodexSessionInboundSender,
        begin: CodexTurnBegin,
        deadline: &CodexTurnEndDeadline,
        is_opening: bool,
    ) -> Result<(), CodexError> {
        let run_id = begin.run_id;
        let withdrawn = begin.withdrawn.clone();
        let start = async {
            let hold = self.wait_to_send(inbound, run_id, &withdrawn).await?;
            self.send_turn(&hold, inbound, begin, deadline).await?;
            Ok::<_, CodexError>(hold)
        };
        let _hold = match start.await {
            Ok(hold) => hold,
            Err(error) => {
                self.release_start(run_id, &withdrawn, is_opening);
                return Err(error);
            }
        };
        {
            let mut starts = lock(&self.withdrawals_by_run);
            if starts.get(&run_id) == Some(&withdrawn) && !withdrawn.is_cancelled() {
                starts.remove(&run_id);
                return Ok(());
            }
        }
        // Once Codex accepted the turn, its final frame owns the binding even if the
        // interrupt fails or the turn ends before the interrupt's answer.
        let interrupted = interrupt_codex_run(inbound, run_id).await;
        self.release_start(run_id, &withdrawn, false);
        match interrupted {
            Ok(_) => Err(CodexError::TurnWithdrawn { run_id }),
            Err(error) => {
                CodexTransportDiagnostic::ProviderTurnInterruptFailed {
                    session_id: inbound.session_id(),
                    error: Box::new(error),
                }
                .report();
                Ok(())
            }
        }
    }

    fn release_start(&self, run_id: RunId, withdrawn: &CancellationToken, forget_opening: bool) {
        let mut starts = lock(&self.withdrawals_by_run);
        if starts.get(&run_id) == Some(withdrawn) {
            starts.remove(&run_id);
            if forget_opening {
                self.dependencies.run_routes.forget_run(run_id);
            }
        }
    }

    async fn send_turn(
        &self,
        hold: &KeyHold<'_, SessionId>,
        inbound: &CodexSessionInboundSender,
        begin: CodexTurnBegin,
        deadline: &CodexTurnEndDeadline,
    ) -> Result<(), CodexError> {
        let answer = match &begin.turn {
            CodexTurnKind::Review { target, .. } => {
                let target = *target;
                return self
                    .send_review_turn(hold, inbound, begin, target, deadline)
                    .await;
            }
            CodexTurnKind::Message(turn) => turn.held_target.clone(),
        };
        let approval = begin.approval.clone();
        let run_id = begin.run_id;
        let withdrawn = begin.withdrawn.clone();
        let session_id = inbound.session_id();
        let readings = self
            .dependencies
            .readings
            .as_ref()
            .and_then(|port| port.port());
        let watch = begin
            .peer_guard
            .as_ref()
            .and_then(CodexPeerGuard::watched_request);
        let authority = watch.and_then(|_| begin.delivery.clone());
        let unsent = |error: CodexError, retry: bool| {
            let Some(message_id) = watch else {
                return error;
            };
            let retry = retry
                && !withdrawn.is_cancelled()
                && !self.dependencies.engine.has_reached_token_limit(run_id)
                && !self.dependencies.engine.has_reached_turn_cap(run_id)
                && authority
                    .as_ref()
                    .is_some_and(|gate| gate.current(run_id).is_some());
            CodexError::Driver(DriverError::Internal(Box::new(RequestNotSent {
                message_id,
                retry,
                cause: Box::new(error),
            })))
        };
        // A refused opening has no send. The same errors after acceptance can mask a write.
        let mut send = self
            .begin_turn(hold, inbound, begin, deadline)
            .await
            .map_err(|error| {
                let lost = match &error {
                    CodexError::TurnWithdrawn { .. } | CodexError::SessionClosed { .. } => true,
                    CodexError::Driver(cause) => is_session_process_unavailable(cause),
                    _ => false,
                };
                if lost { unsent(error, true) } else { error }
            })?;
        let params = send
            .params
            .as_mut()
            .expect("a run's own turn carries its params");
        if let Some(held) = &answer {
            params.client_user_message_id = Some(held.answer.message_id.to_string());
        }
        // Only a named lead input can carry results. Wait until the thread and actual frame
        // are known. Keep the original opening unchanged for a faster-model retry.
        let receipt = if let Some(port) =
            readings.filter(|port| port.has_notes(session_id, DeliveryBoundary::Prompt))
            && let Some(input) = params.client_user_message_id.clone()
            && !withdrawn.is_cancelled()
        {
            params
                .input
                .insert(0, compose_codex_text_input(String::new()));
            // Escaped JSON takes at least one byte per scalar. Limit the note to both
            // the transport room and the remaining characters of the composed prompt.
            let available_bytes = send
                .connection
                .request_room(TURN_START_METHOD, params)
                .min(remaining_characters(&params.input));
            params.input.remove(0);
            let submission = NoteSubmission {
                boundary: DeliveryBoundary::Prompt,
                provider: crate::DESCRIPTOR.provider_id(),
                conversation: send.thread_id.clone(),
                input,
                available_bytes,
                receipts: Some(send.connection.clone()),
            };
            match port.take_notes(session_id, submission).await {
                Ok(Some(notes)) => {
                    params.input.insert(0, compose_codex_text_input(notes.text));
                    Some((notes.settle, notes.echo))
                }
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        %session_id,
                        "could not reserve delivery notes for the next prompt"
                    );
                    None
                }
            }
        } else {
            None
        };
        // Plugin exclusions are read at serialization and can grow while the note
        // reservation is on disk. Keep the prompt when the notes no longer fit.
        let omitted =
            receipt.is_some() && send.connection.request_room(TURN_START_METHOD, params) == 0;
        if omitted {
            params.input.remove(0);
        }
        let mut confirmed = false;
        let outcome = if let Some(held) = &answer {
            let key = held.answer.message_id;
            let pending = inbound
                .answer_echo
                .expect(&send.thread_id, None, key, run_id, &held.answer.hand)
                .excluding(send.excluded_turns)
                .within(deadline.remaining());
            let replied = send
                .connection
                .request_held_input(
                    TURN_START_METHOD,
                    params,
                    pending.remaining(),
                    &held.guards(Some(&withdrawn)),
                    held.dispatch.as_ref(),
                )
                .await;
            let (outcome, received) = pending
                .started(&send.connection, &send.thread_id, replied)
                .await;
            if received {
                confirmed = true;
                held.answer.confirm();
            }
            outcome
        } else if let Some(target) = approval {
            if !Arc::ptr_eq(&send.connection, &target.connection)
                || send.thread_id != target.thread_id
            {
                CodexTurnStartOutcome::NotStarted(crate::session::slots::no_live_session_refusal(
                    session_id,
                ))
            } else {
                let mut guards = target.hook_admission.guards();
                guards.push(&withdrawn);
                let replied = send
                    .connection
                    .request_guarded_start_within(
                        TURN_START_METHOD,
                        params,
                        deadline.remaining(),
                        &guards,
                        None,
                    )
                    .await;
                CodexTurnStartOutcome::of_request(replied, TURN_START_METHOD)
            }
        } else {
            let replied = send
                .connection
                .request_turn_start(
                    TURN_START_METHOD,
                    params,
                    deadline.remaining(),
                    run_id,
                    &withdrawn,
                    send.bridge.as_deref(),
                )
                .await;
            CodexTurnStartOutcome::of_request(replied, TURN_START_METHOD)
        };
        let refused = match &outcome {
            CodexTurnStartOutcome::NotStarted(error) if watch.is_some() => Some(
                matches!(error, CodexError::Transport { .. })
                    || error.is_service_overloaded()
                    || error.is_service_draining(),
            ),
            _ => None,
        };
        let received = match &outcome {
            CodexTurnStartOutcome::Started { .. } if confirmed => NoteReceipt::Accepted,
            CodexTurnStartOutcome::NotStarted(_) => NoteReceipt::Refused,
            // Codex can return a turn before the prompt hook runs. Only a confirmed
            // input settles its notes. Other starts wait for the next history check.
            CodexTurnStartOutcome::Started { .. } | CodexTurnStartOutcome::Unclear(_) => {
                NoteReceipt::Unconfirmed
            }
        };
        if received != NoteReceipt::Refused
            && let Some(held) = answer
        {
            held.answer.mark_fallback_sent();
        }
        // A hook can race the start reply in either direction. Release the claim's
        // write guard before another session task call can wait behind that hook.
        if let Some((settle, echo)) = receipt {
            let blocked = match (&outcome, echo) {
                (CodexTurnStartOutcome::Started { turn_id }, Some(echo))
                    if !omitted && received == NoteReceipt::Unconfirmed =>
                {
                    send.notes.started(turn_id, echo)
                }
                _ => false,
            };
            if let Err(error) = settle(if omitted || blocked {
                NoteReceipt::Refused
            } else {
                received
            })
            .await
            {
                tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    "could not record the delivery notes sent to Codex"
                );
            }
        }
        let settled = self
            .settle_turn(inbound, run_id, send.accepted, outcome)
            .await;
        settled.map_err(|error| {
            let error = message_too_large_refusal(&error)
                .map_or(error, |refusal| CodexError::Driver(refusal.into()));
            match refused {
                Some(retry) => unsent(error, retry),
                None => error,
            }
        })
    }

    // Takes the turn's start on the session's task once nothing holds it back: a turn the daemon
    // is stopping and the person's compaction are waited out, and a config fork the conversation
    // owes runs once the session is idle, each within `deadline`, and an account switch held on
    // the service lands with no bound, since it waits only for the turns running there; the start
    // is taken again after each.
    async fn begin_turn(
        &self,
        _hold: &KeyHold<'_, SessionId>,
        inbound: &CodexSessionInboundSender,
        begin: CodexTurnBegin,
        deadline: &CodexTurnEndDeadline,
    ) -> Result<CodexTurnSend, CodexError> {
        loop {
            let answer = call_codex_session(inbound, |reply| CodexSessionCall::BeginTurnStart {
                begin: Box::new(begin.clone()),
                reply,
            })
            .await
            .map_err(|error| {
                // Losing the task here means the caller never received a send.
                let guard = begin.peer_guard.as_ref();
                if guard.and_then(CodexPeerGuard::watched_request).is_none() {
                    return error;
                }
                let gone = session_process_unavailable(inbound.session_id());
                CodexError::Driver(gone.with_source(error).into())
            })?;
            match answer {
                CodexTurnBeginAnswer::Ready(send) => return Ok(*send),
                CodexTurnBeginAnswer::WaitForStoppedTurns => {
                    wait_out_stopped_turns(inbound, deadline).await?;
                }
                CodexTurnBeginAnswer::WaitForAccountSwitch(mut is_held) => {
                    tokio::select! {
                        biased;
                        () = begin.withdrawn.cancelled() => {
                            return Err(CodexError::TurnWithdrawn { run_id: begin.run_id });
                        }
                        () = inbound.closed() => {
                            return Err(CodexError::SessionClosed {
                                session_id: inbound.session_id(),
                            });
                        }
                        // Re-resolve the service on release or retirement.
                        _ = is_held.wait_for(|count| *count == 0) => {}
                    }
                }
                CodexTurnBeginAnswer::ForkOwed => self.fork_before_turn(inbound, deadline).await?,
                CodexTurnBeginAnswer::Refused(error) => return Err(error),
            }
        }
    }

    // Settles the turn's start on the session's task with Codex's outcome, then hands the run
    // engine the speed a turn that already ended settled at.
    async fn settle_turn(
        &self,
        inbound: &CodexSessionInboundSender,
        run_id: RunId,
        accepted: CodexAcceptedTurn,
        outcome: CodexTurnStartOutcome,
    ) -> Result<(), CodexError> {
        let settled = call_codex_session(inbound, |reply| CodexSessionCall::SettleTurnStart {
            run_id,
            accepted: Box::new(accepted),
            outcome,
            reply,
        })
        .await??;
        if let Some(settled) = settled {
            self.record_settled_output_speed(settled).await;
        }
        Ok(())
    }

    /// Run the fork the conversation owes once no turn runs, starts or ends on it.
    /// Fails if the deadline passes before idle or the fork cannot be completed.
    pub(crate) async fn fork_before_turn(
        &self,
        inbound: &CodexSessionInboundSender,
        deadline: &CodexTurnEndDeadline,
    ) -> Result<(), CodexError> {
        if !wait_for_codex_turns(inbound, CodexTurnWait::Idle, Some(deadline)).await? {
            return Err(CodexError::SessionTurnInFlight {
                session_id: inbound.session_id(),
            });
        }
        self.dependencies
            .config_forks
            .fork(inbound.session_id(), inbound)
            .await
            .map(drop)
            .map_err(|error| CodexError::Transport {
                detail: error.to_string(),
                cause: Some(Box::new(error)),
            })
    }

    // A preceding start may itself be parked on a login. Later starts can
    // leave the queue independently without disturbing that request.
    async fn wait_to_send(
        &self,
        inbound: &CodexSessionInboundSender,
        run_id: RunId,
        withdrawn: &CancellationToken,
    ) -> Result<KeyHold<'_, SessionId>, CodexError> {
        let session_id = inbound.session_id();
        tokio::select! {
            biased;
            () = withdrawn.cancelled() => Err(CodexError::TurnWithdrawn { run_id }),
            () = inbound.closed() => Err(CodexError::SessionClosed { session_id }),
            hold = self.turn_sends.acquire(session_id) => Ok(hold),
        }
    }
}

// Waits for every turn the daemon is stopping, and the person's compaction, to end within
// `deadline`, or refuses the turn.
async fn wait_out_stopped_turns(
    inbound: &CodexSessionInboundSender,
    deadline: &CodexTurnEndDeadline,
) -> Result<(), CodexError> {
    if wait_for_codex_turns(inbound, CodexTurnWait::StoppedTurns, Some(deadline)).await? {
        Ok(())
    } else {
        Err(CodexError::SessionTurnInFlight {
            session_id: inbound.session_id(),
        })
    }
}

#[cfg(test)]
mod tests;
