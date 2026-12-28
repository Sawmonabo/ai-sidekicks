//! Delivering the daemon's text for another session's message, a wake-up or a reminder into a
//! Codex conversation: as the opening of a new turn of the session's own when the conversation is
//! idle; while a turn runs, held by the daemon and steered into that turn at its next tool
//! boundary, or opening the next turn once the session goes idle first; a pause gives the held
//! messages back for the paused session's queue. Each message the conversation is handed is
//! tracked until Codex settles it, so the session's task reads its echo, its prompt hook's refusal
//! or its give-back as the message's own reading.

mod receipts;

pub(crate) use receipts::CodexPeerMessages;
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    RunOpening, RunOpeningItem, StartRunParams,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::run_control::{
    DaemonTurnBindingResolver, DaemonTurnProcess, NativeHelperStart, RunToolBoundary,
    SteerTurnEndedError,
};
use sidekicks_provider::driver::session_messages::{
    EventGrant, SessionMessageDelivery, SessionMessageKind, SessionMessageSender,
    SessionMessageSent, SessionMessageTarget, message_with_files, request_update_text,
    webhook_text,
};
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::intervention::{CodexSteerAcknowledgment, CodexSteerRunRequest, CodexSteerTarget};
use crate::messages::{
    CodexArrivalMoment, compose_codex_answer_text, compose_codex_arrival_text,
    compose_codex_reminder_text, compose_codex_wake_up_text,
};
use crate::run::control::CodexRunControl;
use crate::run::routes::CodexRunRoutes;
use crate::run::start::CodexRunStart;
use crate::run::turn_end_waiters::CodexTurnWait;
use crate::session::calls::{call_codex_session, wait_for_codex_turns};
use crate::session::controls::{IdleApproval, IdleHelperInput};
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionCall;
use crate::session::slots::CodexSessionSlots;

/// The destination or grant stays with this exact input through every admission wait.
#[derive(Clone)]
pub(crate) enum CodexPeerGuard {
    /// A daemon task can answer only its original caller.
    Caller(SessionId),
    /// An external event requires its original grant.
    Event {
        /// The grant owner.
        readings: Arc<dyn SessionMessageReadingPublisher>,
        /// The original opt-in.
        grant: EventGrant,
        /// The particular event.
        message_id: QueueItemId,
    },
}

/// Only this pre-dispatch failure returns a task to its original queue.
#[derive(Debug, thiserror::Error)]
#[error("the task's original conversation is no longer active")]
pub(crate) struct CallerChanged;

impl CallerChanged {
    fn caused(error: &(dyn Error + 'static)) -> bool {
        std::iter::successors(Some(error), |&cause| cause.source()).any(<dyn Error>::is::<Self>)
    }

    /// Compare the actual connection's home, execution place and selected thread.
    pub(crate) fn check(
        expected: SessionId,
        service: &crate::service::supervisor::CodexService,
        thread: &str,
    ) -> Result<(), DriverError> {
        if service.conversation_reference(thread) == expected {
            Ok(())
        } else {
            Err(DriverError::Internal(Box::new(Self)))
        }
    }
}

impl CodexPeerGuard {
    /// Recheck the final thread and payer after any account switch or configuration fork.
    pub(crate) fn verify(
        &self,
        record: &crate::session::state::CodexSessionRecord,
        run_id: RunId,
    ) -> futures::future::BoxFuture<'_, Result<(), CodexError>> {
        let (readings, grant, message_id) = match self {
            Self::Caller(expected) => {
                let checked = CallerChanged::check(*expected, &record.service, &record.thread_id);
                return futures::future::ready(checked.map_err(CodexError::Driver)).boxed();
            }
            Self::Event {
                readings,
                grant,
                message_id,
            } => (readings, *grant, *message_id),
        };
        let allowed = readings.verify_event(
            sidekicks_provider::port::session_message_reading_publisher::EventHandoff {
                grant,
                message_id,
                session_id: record.session_id,
                account_id: record.provider_account_id.clone(),
                native: record.thread_id.clone(),
            },
        );
        async move {
            if allowed.await.map_err(CodexError::Driver)? {
                Ok(())
            } else {
                Err(CodexError::TurnWithdrawn { run_id })
            }
        }
        .boxed()
    }
}

/// What the delivery acts through, all shared by every session of the driver.
pub(crate) struct CodexPeerDeliveryDependencies {
    /// The sessions' slots, which hold each live session's queue.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The run engine, which starts the session's own run for an idle conversation's turn.
    pub(crate) engine: Arc<dyn RunHost>,
    /// Opens the binding that run's turn runs on.
    pub(crate) daemon_turn_bindings: Arc<dyn DaemonTurnBindingResolver>,
    /// Starts the run's turn.
    pub(crate) run_start: Arc<CodexRunStart>,
    /// Steers a running turn and interrupts one.
    pub(crate) run_control: Arc<CodexRunControl>,
    /// The session each run's live turns are on.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The messages each session was handed, which the sessions' tasks settle.
    pub(crate) sent: Arc<CodexPeerMessages>,
    /// Where what became of a held message that could not be handed goes.
    pub(crate) readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    /// Runs each hand-off of the held messages off the session's task.
    pub(crate) tasks: TaskTracker,
}

/// Hands the daemon's texts to Codex conversations and holds those for a busy one.
pub(crate) struct CodexPeerDelivery {
    dependencies: CodexPeerDeliveryDependencies,
    // Each busy session's messages, until its turn's next tool boundary or its next idle moment.
    held: Mutex<HashMap<SessionId, CodexHeldMessages>>,
}

// The messages held for one busy session, in send order, whether a wait for its next idle moment
// is under way, and whether a pause gave back what it held, so a message a steer under way hands
// back is given back too and no idle moment opens a turn until the next delivery.
#[derive(Default)]
struct CodexHeldMessages {
    messages: VecDeque<CodexHeldMessage>,
    is_awaiting_idle: bool,
    is_paused: bool,
}

// Where messages held again go among those a session holds.
#[derive(Clone, Copy)]
enum HeldPlace {
    // Ahead of the rest: messages taken to be handed and given back unsent.
    First,
    // Behind the rest: a message newly held.
    Last,
}

// A held reminder can be arbitrarily long. The daemon has already committed
// its complete text under this id, including both original times.
enum CodexHeldMessage {
    Reminder(QueueItemId),
    Delivery(Arc<SessionMessageDelivery>),
}

impl CodexHeldMessage {
    fn new(message: Arc<SessionMessageDelivery>) -> Self {
        if matches!(message.kind, SessionMessageKind::Reminder { .. }) {
            Self::Reminder(message.message_id)
        } else {
            Self::Delivery(message)
        }
    }

    fn id(&self) -> QueueItemId {
        match self {
            Self::Reminder(id) => *id,
            Self::Delivery(message) => message.message_id,
        }
    }
}

#[derive(Clone)]
enum IdleTurn {
    Message(Arc<SessionMessageDelivery>),
    Approval(Arc<IdleApproval>),
}

impl CodexPeerDelivery {
    /// The delivery acting through `dependencies`, holding nothing yet.
    pub(crate) fn new(dependencies: CodexPeerDeliveryDependencies) -> Self {
        Self {
            dependencies,
            held: Mutex::new(HashMap::new()),
        }
    }

    /// Delivers `delivery` into the session `session_id` hosts: a new turn of the session's own
    /// when its conversation is idle and nothing is held for it, else held behind what is held
    /// for the running turn's next tool boundary, or for the session to go idle, when it opens
    /// the next turn. Answers `Sent` either way. Fails as the session's slot and reading fail and
    /// as the turn's start fails.
    pub(crate) async fn deliver(
        self: &Arc<Self>,
        session_id: SessionId,
        delivery: SessionMessageDelivery,
    ) -> Result<SessionMessageSent, DriverError> {
        let message = Arc::new(delivery);
        let external = matches!(message.sender, SessionMessageSender::Event(_));
        let is_behind_held = {
            let mut held = lock(&self.held);
            // A delivery comes only once the session's pause is over.
            if !external && let Some(session) = held.get_mut(&session_id) {
                session.is_paused = false;
            }
            held.get(&session_id)
                .is_some_and(|session| !session.messages.is_empty() || session.is_awaiting_idle)
        };
        // Kept in send order: a message never overtakes one held before it.
        if is_behind_held && external {
            return Ok(SessionMessageSent::Queued);
        }
        if is_behind_held {
            self.hold(
                session_id,
                VecDeque::from([CodexHeldMessage::new(message)]),
                HeldPlace::Last,
            );
            return Ok(SessionMessageSent::Sent);
        }
        match self
            .open_turn(session_id, IdleTurn::Message(Arc::clone(&message)))
            .await
        {
            Ok(_run_id) => Ok(SessionMessageSent::Sent),
            Err(error) if CallerChanged::caused(&error) => Ok(SessionMessageSent::Queued),
            Err(CodexError::SessionTurnInFlight { .. }) if external => {
                Ok(SessionMessageSent::Queued)
            }
            Err(CodexError::SessionTurnInFlight { .. }) => {
                self.hold(
                    session_id,
                    VecDeque::from([CodexHeldMessage::new(message)]),
                    HeldPlace::Last,
                );
                Ok(SessionMessageSent::Sent)
            }
            Err(error) => Err(error.into()),
        }
    }

    // A disappeared claim cannot be delivered. A failed read leaves the reminder
    // unhanded, so it can return to its original queue.
    async fn resolve_held(
        &self,
        session: SessionId,
        held: CodexHeldMessage,
    ) -> Option<Arc<SessionMessageDelivery>> {
        match held {
            CodexHeldMessage::Delivery(message) => Some(message),
            CodexHeldMessage::Reminder(id) => {
                let readings = self.dependencies.readings.port()?;
                match readings.held_reminder(session, id).await {
                    Ok(message) => message.map(Arc::new),
                    Err(error) => {
                        tracing::warn!(
                            %session, %id,
                            error = &RedactedError::new(&error) as &(dyn Error + 'static),
                            "could not read a held reminder"
                        );
                        self.publish(SessionMessageReading::GivenBack {
                            message_id: id.to_string(),
                        });
                        None
                    }
                }
            }
        }
    }

    /// Steers every message held for the boundary's session into the boundary's run, in send
    /// order, off the caller's task; a steer whose turn ended holds the rest again, first.
    pub(crate) fn steer_held_at(self: &Arc<Self>, boundary: &RunToolBoundary) {
        let RunToolBoundary { session_id, run_id } = *boundary;
        let mut held = self.take_held(session_id);
        if held.is_empty() {
            return;
        }
        let delivery = Arc::clone(self);
        self.dependencies.tasks.spawn(async move {
            while let Some(item) = held.pop_front() {
                let Some(message) = delivery.resolve_held(session_id, item).await else {
                    continue;
                };
                let sent = &delivery.dependencies.sent;
                sent.track(session_id, run_id, Arc::clone(&message), false);
                let steered = delivery.deliver_to_run(run_id, &message).await;
                let Err(error) = steered else {
                    sent.acknowledged(session_id, message.message_id);
                    continue;
                };
                if matches!(error, DriverError::Unanswered(_))
                    || !sent.settle(session_id, message.message_id)
                {
                    continue;
                }
                if matches!(error, DriverError::SteerTurnEnded(_)) {
                    held.push_front(CodexHeldMessage::new(message));
                    delivery.hold(session_id, held, HeldPlace::First);
                    return;
                }
                delivery.publish_unhanded(message.message_id, error);
            }
        });
    }

    /// Gives back every message held for `session_id`, whose turn a pause stopped, for the paused
    /// session's queue, and every one a steer under way hands back until its next delivery.
    pub(crate) fn give_back_held(&self, session_id: SessionId) {
        let taken = {
            let mut held = lock(&self.held);
            let session = held.entry(session_id).or_default();
            session.is_paused = true;
            std::mem::take(&mut session.messages)
        };
        self.give_back(taken);
    }

    /// Retire the closed process and return unsent tasks and reminders to their queue.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.dependencies.sent.forget_session(session_id);
        let held = lock(&self.held)
            .remove(&session_id)
            .map_or_default(|session| session.messages);
        self.release_unhanded(held);
    }

    // A replacement process can take ordinary messages but never another caller's
    // result. The daemon can resume that result when the original route returns.
    fn release_unhanded(&self, held: VecDeque<CodexHeldMessage>) {
        for message in held {
            let message_id = message.id().to_string();
            let return_to_queue = match message {
                CodexHeldMessage::Reminder(_) => true,
                CodexHeldMessage::Delivery(message) => {
                    matches!(message.target, SessionMessageTarget::Caller { .. })
                }
            };
            self.publish(if return_to_queue {
                SessionMessageReading::GivenBack { message_id }
            } else {
                SessionMessageReading::NotDelivered { message_id }
            });
        }
    }

    // Reads each of `messages` given back for the paused session's queue.
    fn give_back(&self, messages: VecDeque<CodexHeldMessage>) {
        for message in messages {
            self.publish(SessionMessageReading::GivenBack {
                message_id: message.id().to_string(),
            });
        }
    }

    // Holds `messages` for the session, at `place` among those it holds, and has the session's
    // next idle moment open a turn with the first, unless a wait for it is already under way; a
    // paused session's are given back instead.
    fn hold(
        self: &Arc<Self>,
        session_id: SessionId,
        mut messages: VecDeque<CodexHeldMessage>,
        place: HeldPlace,
    ) {
        let is_wait_owed = {
            let mut held = lock(&self.held);
            let session = held.entry(session_id).or_default();
            if session.is_paused {
                drop(held);
                self.give_back(messages);
                return;
            }
            match place {
                HeldPlace::First => {
                    messages.append(&mut session.messages);
                    session.messages = messages;
                }
                HeldPlace::Last => session.messages.append(&mut messages),
            }
            !std::mem::replace(&mut session.is_awaiting_idle, true)
        };
        if is_wait_owed {
            let delivery = Arc::clone(self);
            self.dependencies
                .tasks
                .spawn(async move { delivery.open_turn_when_idle(session_id).await });
        }
    }

    // Waits for the session to go idle, then opens a turn of its own with the first message it
    // holds, the message held again, first, should another turn be in flight by then; one that
    // fails otherwise reads as its failure says. The messages left wait for the idle moment after
    // that turn. A session gone meanwhile leaves its messages to its close; a wait that failed
    // while the session lives reads each not delivered.
    async fn open_turn_when_idle(self: &Arc<Self>, session_id: SessionId) {
        let waited = match self.dependencies.slots.require_live(session_id) {
            Ok(inbound) => Some(wait_for_codex_turns(&inbound, CodexTurnWait::Idle, None).await),
            Err(_gone) => None,
        };
        let is_idle = match waited {
            Some(Ok(is_idle)) => is_idle,
            Some(Err(error)) if self.dependencies.slots.require_live(session_id).is_ok() => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    %session_id,
                    "a codex session holding messages could not be waited on"
                );
                self.release_unhanded(self.take_held_after_wait(session_id));
                return;
            }
            Some(Err(_)) | None => false,
        };
        let (first, is_more_held) = {
            let mut held = lock(&self.held);
            let Some(session) = held.get_mut(&session_id) else {
                return;
            };
            session.is_awaiting_idle = false;
            let first = if is_idle && !session.is_paused {
                session.messages.pop_front()
            } else {
                None
            };
            let is_more_held = first.is_some() && !session.messages.is_empty();
            if session.messages.is_empty() && !session.is_paused {
                held.remove(&session_id);
            }
            (first, is_more_held)
        };
        let Some(first) = first else {
            return;
        };
        let Some(message) = self.resolve_held(session_id, first).await else {
            if is_more_held {
                self.hold(session_id, VecDeque::new(), HeldPlace::Last);
            }
            return;
        };
        match self
            .open_turn(session_id, IdleTurn::Message(Arc::clone(&message)))
            .await
        {
            Ok(_run_id) if is_more_held => self.hold(session_id, VecDeque::new(), HeldPlace::Last),
            Ok(_run_id) => {}
            Err(CodexError::SessionTurnInFlight { .. }) => {
                self.hold(
                    session_id,
                    VecDeque::from([CodexHeldMessage::new(message)]),
                    HeldPlace::First,
                );
            }
            Err(error) => {
                self.publish_unhanded(message.message_id, error.into());
                if is_more_held {
                    self.hold(session_id, VecDeque::new(), HeldPlace::Last);
                }
            }
        }
    }

    // Takes every message held for the session once its idle wait ended, the wait no longer
    // under way.
    fn take_held_after_wait(&self, session_id: SessionId) -> VecDeque<CodexHeldMessage> {
        let mut held = lock(&self.held);
        let Some(session) = held.get_mut(&session_id) else {
            return VecDeque::new();
        };
        session.is_awaiting_idle = false;
        let taken = std::mem::take(&mut session.messages);
        if !session.is_paused {
            held.remove(&session_id);
        }
        taken
    }

    // Takes every message held for the session, keeping its entry while a wait for its idle
    // moment is under way.
    fn take_held(&self, session_id: SessionId) -> VecDeque<CodexHeldMessage> {
        let mut held = lock(&self.held);
        let Some(session) = held.get_mut(&session_id) else {
            return VecDeque::new();
        };
        let taken = std::mem::take(&mut session.messages);
        if !session.is_awaiting_idle && !session.is_paused {
            held.remove(&session_id);
        }
        taken
    }

    // Reads a held message the conversation could not be handed: refused with the provider's
    // words where it refused it, else not delivered.
    fn publish_unhanded(&self, message_id: QueueItemId, error: DriverError) {
        if matches!(error, DriverError::Unanswered(_)) {
            return;
        }
        if CallerChanged::caused(&error) {
            self.publish(SessionMessageReading::GivenBack {
                message_id: message_id.to_string(),
            });
            return;
        }
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            %message_id,
            "a message the daemon held for a codex session could not be handed"
        );
        let message_id = message_id.to_string();
        self.publish(if let DriverError::Refused(refusal) = error {
            SessionMessageReading::Refused {
                message_id,
                reason: Some(refusal.to_string()),
                drop_reason: None,
            }
        } else {
            SessionMessageReading::NotDelivered { message_id }
        });
    }

    // Publishes `reading`; one made before the readings are registered is dropped.
    fn publish(&self, reading: SessionMessageReading) {
        if let Some(publisher) = self.dependencies.readings.port() {
            publisher.publish(reading);
        }
    }

    /// Send a helper's approval inside its admission or wake the approved lead.
    pub(crate) async fn continue_after_approval(
        &self,
        mut target: IdleApproval,
    ) -> Result<(), CodexError> {
        if let Some(pending) = target.pending.take() {
            let words = target.words()?;
            let _place = self
                .dependencies
                .daemon_turn_bindings
                .reserve_approved_helper(NativeHelperStart {
                    session_id: target.conversation.session_id,
                    parent: target.conversation.parent_run_id,
                    call_id: pending.denied.text().as_str().to_owned(),
                    recipient: Some((
                        DESCRIPTOR.provider_id(),
                        target.conversation.thread_id.clone(),
                    )),
                    exempt_from_parallel_limit: false,
                })
                .await
                .map_err(|reason| CodexError::Driver(reason.into()))?;
            return target
                .conversation
                .start_helper(IdleHelperInput::Approved(words, pending, target.event))
                .await;
        }
        self.open_turn(
            target.conversation.session_id,
            IdleTurn::Approval(Arc::new(target)),
        )
        .await
        .map(drop)
    }

    /// Opens a new turn of the session's own as a run the engine starts at the
    /// session's posture on the account its process was admitted against, and answers the run's
    /// id. Fails with `CodexError::SessionTurnInFlight`, before any run exists, while a turn of
    /// the session runs, starts or still ends, or the engine holds the session's turn for another
    /// run, and once the run's start was refused for a turn a newer lead run took, the run then
    /// ended `stopped`; as the session's slot and reading fail; and as the engine's start fails
    /// otherwise, the run then ended `failed` by the engine.
    async fn open_turn(&self, session_id: SessionId, input: IdleTurn) -> Result<RunId, CodexError> {
        let (admitted_provider_account_id, execution_posture) =
            if let Ok(inbound) = self.dependencies.slots.require_live(session_id) {
                let reading = call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                    thread_id: None,
                    reply,
                })
                .await
                .map_err(|error| {
                    // This task only reads the slot. Its disappearance cannot have sent input.
                    if let IdleTurn::Message(message) = &input
                        && matches!(
                            message.sender,
                            SessionMessageSender::Event(EventGrant::RequestWatch(_))
                        )
                    {
                        let gone = session_process_unavailable(session_id).with_source(error);
                        return CodexError::Driver(gone.into());
                    }
                    error
                })?;
                if let IdleTurn::Message(message) = &input
                    && let SessionMessageTarget::Caller { conversation, .. } = message.target
                {
                    CallerChanged::check(conversation, &reading.service, &reading.thread_id)
                        .map_err(CodexError::Driver)?;
                }
                if let IdleTurn::Approval(target) = &input {
                    target.conversation.verify(
                        &inbound,
                        &reading.service,
                        &reading.thread_id,
                        &reading.provider_account_id,
                    )?;
                }
                if reading.is_turn_in_flight {
                    return Err(CodexError::SessionTurnInFlight { session_id });
                }
                (reading.provider_account_id, reading.execution_posture)
            } else {
                if matches!(&input, IdleTurn::Approval(_)) {
                    return Err(CodexError::SessionClosed { session_id });
                }
                let admission = self
                    .dependencies
                    .daemon_turn_bindings
                    .admit_daemon_turn(session_id, DESCRIPTOR.provider_id())
                    .await
                    .map_err(CodexError::from_daemon_turn_binding)?;
                (
                    admission.admitted_provider_account_id,
                    admission.execution_posture,
                )
            };
        let readings = Arc::clone(&self.dependencies.readings);
        let sent = Arc::clone(&self.dependencies.sent);
        let bindings = Arc::clone(&self.dependencies.daemon_turn_bindings);
        let run_start = Arc::clone(&self.dependencies.run_start);
        let run_control = Arc::clone(&self.dependencies.run_control);
        let request = DaemonTurnStartRequest {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            admitted_provider_account_id,
            execution_posture,
            is_provider_started: false,
            start_turn: Box::new(move |run_id, provider| {
                let bindings = Arc::clone(&bindings);
                let run_start = Arc::clone(&run_start);
                let sent = Arc::clone(&sent);
                let input = input.clone();
                let readings = Arc::clone(&readings);
                async move {
                    let process = match &input {
                        IdleTurn::Message(_) => DaemonTurnProcess::OpenWhenAbsent,
                        IdleTurn::Approval(_) => DaemonTurnProcess::LiveOnly,
                    };
                    let binding = bindings
                        .open_daemon_turn_binding(run_id, session_id, provider, process)
                        .await?;
                    match input {
                        IdleTurn::Approval(target) => {
                            run_start
                                .start_approved_turn(run_id, &binding, target, None)
                                .await
                                .map_err(DriverError::from)?;
                        }
                        IdleTurn::Message(message) => {
                            let guard = if let SessionMessageSender::Event(grant) = &message.sender
                            {
                                Some(CodexPeerGuard::Event {
                                    readings: Arc::clone(readings.require_port()?),
                                    grant: *grant,
                                    message_id: message.message_id,
                                })
                            } else if let SessionMessageTarget::Caller { conversation, .. } =
                                message.target
                            {
                                Some(CodexPeerGuard::Caller(conversation))
                            } else {
                                None
                            };
                            sent.track(session_id, run_id, Arc::clone(&message), true);
                            run_start
                                .start_run(
                                    StartRunParams {
                                        run_id,
                                        opening: RunOpening {
                                            session_id,
                                            binding_id: binding.binding_id,
                                            agent_id: binding.agent_id,
                                            message_id: message.message_id,
                                            item: RunOpeningItem::Message {
                                                content: compose_codex_message(
                                                    &message,
                                                    CodexArrivalMoment::Idle,
                                                )
                                                .into(),
                                                attachments: Vec::new(),
                                                skills: Vec::new(),
                                            },
                                        },
                                        origin: if matches!(
                                            &guard,
                                            Some(CodexPeerGuard::Event { .. })
                                        ) {
                                            OutboundTextOrigin::SystemNarration
                                        } else {
                                            OutboundTextOrigin::HumanText
                                        },
                                        model: None,
                                        larger_window: None,
                                        effort: None,
                                        conversation_history: None,
                                        output_speed: None,
                                        options: Vec::new(),
                                        output_speed_for_turn: None,
                                        delivery: Some(binding.delivery.clone()),
                                        output_schema: None,
                                        step_bound: binding.step_bound,
                                    },
                                    None,
                                    guard,
                                )
                                .await
                                .map_err(DriverError::from)
                                .inspect_err(|error| {
                                    if !matches!(error, DriverError::Unanswered(_)) {
                                        sent.settle(session_id, message.message_id);
                                    }
                                })?;
                        }
                    }
                    Ok(binding
                        .delivery
                        .sent()
                        .ok_or(CodexError::TurnWithdrawn { run_id })?)
                }
                .boxed()
            }),
            interrupt_turn: Box::new(move |run_id| {
                let run_control = Arc::clone(&run_control);
                async move {
                    // A turn this start opened carries no steers, so none is answered.
                    run_control.interrupt_run(run_id).await?;
                    Ok(())
                }
                .boxed()
            }),
        };
        self.dependencies
            .engine
            .start_daemon_turn(request)
            .await
            .map_err(|error| CodexError::from_daemon_turn_start(session_id, error))
    }

    // The turn may already have ended while the previous steer was in flight.
    async fn deliver_to_run(
        &self,
        run_id: RunId,
        message: &SessionMessageDelivery,
    ) -> Result<CodexSteerAcknowledgment, DriverError> {
        if self
            .dependencies
            .run_routes
            .session_id_for(run_id)
            .is_none()
        {
            return Err(SteerTurnEndedError { run_id }.into());
        }
        self.dependencies
            .run_control
            .steer_run(CodexSteerRunRequest {
                origin: OutboundTextOrigin::SystemNarration,
                run_id,
                requires_build: false,
                content: compose_codex_message(message, CodexArrivalMoment::MidTurn).into(),
                skills: Vec::new(),
                attachments: Vec::new(),
                target: match message.target {
                    SessionMessageTarget::Caller { conversation, .. } => {
                        Some(CodexSteerTarget::Caller(conversation))
                    }
                    SessionMessageTarget::Hosted(_) | SessionMessageTarget::Terminal(_) => None,
                },
                client_idempotency_key: message.message_id,
            })
            .await
    }
}

/// Frames a terminal or hosted delivery at the moment it is written.
pub(crate) fn compose_codex_message(
    message: &SessionMessageDelivery,
    moment: CodexArrivalMoment,
) -> MessageContent {
    let name = &message.sender_name;
    let sender = message.sender.session_id();
    let text = match &message.kind {
        SessionMessageKind::Message { body, .. } => compose_codex_arrival_text(
            name,
            sender,
            &message_with_files(body, &message.attachments),
            moment,
        ),
        SessionMessageKind::Answer { body } => {
            compose_codex_answer_text(name, sender.expect("an answer names its session"), body)
        }
        SessionMessageKind::TaskResult { body } => body.clone(),
        SessionMessageKind::Webhook(event) => webhook_text(name, event),
        SessionMessageKind::RequestUpdate { request, body, .. } => {
            request_update_text(request, body)
        }
        SessionMessageKind::WakeUp(end) => {
            compose_codex_wake_up_text(name, sender.expect("a wait names its session"), end)
        }
        SessionMessageKind::Reminder {
            set_at,
            due_at,
            note,
        } => compose_codex_reminder_text(set_at, due_at, note, moment),
    };
    MessageContent::new(text).expect("a framed text is never blank")
}
