//! A send stays open until its provider reports the outcome. Messages merged into one
//! receiving turn share one answer per sender.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::orchestration::session_directory::SessionDirectoryEntry;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_contracts::session::peer::stop::PeerTurn;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::ProcessRecord;
use sidekicks_provider::driver::callback_tool::TerminalCaller;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionWaitEnd,
};
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;
use sidekicks_session::messaging::paused_queue::{MessageSource, TerminalReceiver};
use sidekicks_session::messaging::peers::Delivery;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

/// The parties to a send, and the original tool row where later readings belong.
#[derive(Clone, Debug)]
pub(crate) struct SendContext {
    /// Origin of the delivery and destination of any answer.
    pub(crate) source: MessageSource,
    /// Session that receives the message.
    pub(crate) target_session_id: SessionId,
    /// Sender label shown with the incoming message.
    pub(crate) sender_name: String,
    /// Receiver label kept for the sender's progress and answer.
    pub(crate) target_name: String,
    /// A selected conversation stays fixed while staging files or waiting for admission.
    pub(crate) selected_conversation: Option<SessionId>,
    /// Whether delivery goes to a terminal session outside the hosted queue.
    pub(crate) is_terminal_target: bool,
    /// A local terminal destination stays readable after it leaves the directory.
    pub(crate) terminal_receiver: Option<TerminalReceiver>,
    /// The sending run, when a run initiated the message.
    pub(crate) run_id: Option<RunId>,
    /// The original tool call to update as the delivery advances.
    pub(crate) tool_call_id: Option<ToolCallId>,
    /// Whether the caller asked to follow the receiving turn to its outcome.
    pub(crate) waiting: bool,
    /// The sending draft's staged files, before copying them to the receiver.
    pub(crate) composer_attachments: Vec<sidekicks_contracts::artifacts::id::ArtifactId>,
    /// Mentions in a person's message. An empty list still identifies a composer send.
    pub(crate) composer_mentions: Option<Vec<SessionId>>,
}

impl SessionDirectoryEntry {
    /// Keep a terminal's private provider identity alongside the original qualified reference.
    pub(crate) fn terminal_receiver(&self) -> Option<TerminalReceiver> {
        if !self.origin.is_typed_in_terminal() {
            return None;
        }
        Some(TerminalReceiver {
            provider: self.provider.clone(),
            conversation: self.native_id()?.to_owned(),
        })
    }
}

impl SendContext {
    /// A terminal's receipt is on the receiver's log. Its run is never the sender's.
    pub(super) fn restored(source: MessageSource, send: &SessionMessageUpdatedPayload) -> Self {
        Self {
            source,
            target_session_id: send.target_session_id,
            sender_name: send.source_name.clone(),
            target_name: send.target_name.clone(),
            selected_conversation: send.receiver_conversation,
            is_terminal_target: send.is_terminal_target,
            terminal_receiver: None,
            run_id: send
                .run_id
                .filter(|_| matches!(source, MessageSource::Hosted(_))),
            tool_call_id: send.tool_call_id.clone(),
            waiting: send.waiting,
            composer_mentions: send.by_person.then(Vec::new),
            composer_attachments: Vec::new(),
        }
    }

    /// A person and a provider peer have distinct send authority. A webhook has neither.
    pub(super) fn peer_sender(&self) -> Option<SessionMessageSender> {
        let id = self.source.peer_id()?;
        Some(if self.composer_mentions.is_some() {
            SessionMessageSender::Person(id)
        } else {
            SessionMessageSender::Session(id)
        })
    }
}

#[derive(PartialEq, Eq)]
struct TerminalOrigin {
    process: ProcessRecord,
    provider: ProviderId,
    place: Option<WslPlace>,
}

impl From<&TerminalCaller> for TerminalOrigin {
    fn from(caller: &TerminalCaller) -> Self {
        Self {
            process: caller.process.clone(),
            provider: caller.provider.clone(),
            place: caller.place.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Opening {
    session: SessionId,
    run: RunId,
    turn: SafeInt<1>,
}

struct OpenSend {
    context: SendContext,
    event_authorized: bool,
    terminal: Option<Box<TerminalOrigin>>,
    message: bool,
    run_id: Option<RunId>,
    peer_turn_number: Option<SafeInt<1>>,
    turn_record: Option<String>,
    state: Option<SessionMessageState>,
    previous: Option<oneshot::Receiver<()>>,
}

impl OpenSend {
    fn starts(&self) -> Option<Opening> {
        (self.message
            && !self.context.is_terminal_target
            && self.context.composer_mentions.is_none()
            && self.state == Some(SessionMessageState::Delivered))
        .then_some(Opening {
            session: self.context.target_session_id,
            run: self.run_id?,
            turn: self.peer_turn_number?,
        })
    }

    fn sent_by(&self, caller: MessageSource, terminal: Option<&TerminalOrigin>) -> bool {
        self.context.source == caller && self.terminal.as_deref() == terminal
    }
}

// Only a live owner receipt can identify another computer's opening. A
// terminal caller must still be the process which made the original send.
struct RemoteOrigin {
    owner: SessionId,
    caller: MessageSource,
    terminal: Option<TerminalOrigin>,
    target: SessionId,
    turn: Option<PeerTurn>,
}

/// The caller's open starting messages before the first wait for a stop.
pub(crate) struct StopOrigins {
    caller: MessageSource,
    terminal: Option<TerminalOrigin>,
    messages: HashMap<String, Opening>,
    remote: HashMap<SessionId, Option<PeerTurn>>,
}

impl StopOrigins {
    /// Conflicting observations do not select whichever reply came last.
    pub(crate) fn remote_turn(&self, target: SessionId) -> Option<PeerTurn> {
        self.remote.get(&target).copied().flatten()
    }

    /// The authenticated owner matched this opening to its original receipt.
    pub(super) fn from_peer(source: SessionId, target: SessionId, turn: Option<PeerTurn>) -> Self {
        let messages = turn
            .into_iter()
            .map(|turn| {
                (
                    turn.message_id.to_string(),
                    Opening {
                        session: target,
                        run: turn.run_id,
                        turn: turn.turn_number,
                    },
                )
            })
            .collect();
        Self {
            caller: MessageSource::Remote(source),
            terminal: None,
            messages,
            remote: HashMap::new(),
        }
    }
}

/// Who opened the selected turn, relative to the caller's original messages.
#[derive(PartialEq, Eq)]
pub(super) enum StopOrigin {
    /// An original message is still open on this exact turn.
    Original,
    /// This caller started a different turn during the lookup.
    Changed,
    /// Only messages from another session opened the turn.
    OtherSession,
    /// No session message opened the turn.
    Person,
}

/// One move and its ordering fence, so a slow record of delivery cannot overwrite a reply.
pub(super) struct SendMove {
    pub(super) message_id: String,
    pub(super) context: SendContext,
    pub(super) state: SessionMessageState,
    pub(super) starts_turn: bool,
    pub(super) peer_turn_number: Option<SafeInt<1>>,
    pub(super) reason: Option<String>,
    pub(super) turn_record: Option<String>,
    pub(super) end: Option<SessionWaitEnd>,
    pub(super) previous: Option<oneshot::Receiver<()>>,
    _finished: oneshot::Sender<()>,
}

/// Open sends indexed by the stable id handed to the provider.
#[derive(Default)]
pub(crate) struct SendStates {
    open: Mutex<HashMap<String, OpenSend>>,
    remote: Mutex<HashMap<QueueItemId, RemoteOrigin>>,
    inbox: Mutex<HashMap<String, InboxReceipt>>,
    chains: Mutex<HashMap<(SessionId, RunId), Vec<String>>>,
}

struct InboxReceipt {
    target: SessionId,
    outcome: oneshot::Sender<SessionMessageState>,
}

// Each listener keeps at most one frame per connection until acknowledgment. Closing that
// listener cancels its connections and releases the entries even during a driver handoff.
struct InboxWait<'a> {
    states: &'a SendStates,
    id: String,
}

impl Drop for InboxWait<'_> {
    fn drop(&mut self) {
        lock(&self.states.inbox).remove(&self.id);
    }
}

impl SendStates {
    /// Start listening before the handoff so an immediate echo or pause cannot be missed.
    pub(super) fn watch_inbox(
        &self,
        target: SessionId,
        id: String,
    ) -> impl Future<Output = Result<SessionMessageState, oneshot::error::RecvError>> + '_ {
        let (outcome, receipt) = oneshot::channel();
        lock(&self.inbox).insert(id.clone(), InboxReceipt { target, outcome });
        let wait = InboxWait { states: self, id };
        async move {
            let _wait = wait;
            receipt.await
        }
    }

    /// Register before handing over to the provider, which can echo synchronously.
    pub(crate) fn open(
        &self,
        delivery: &SessionMessageDelivery,
        context: SendContext,
        terminal: Option<&TerminalCaller>,
    ) -> bool {
        self.register(
            delivery.message_id.to_string(),
            OpenSend {
                context,
                event_authorized: false,
                terminal: terminal.map(|caller| Box::new(caller.into())),
                message: matches!(&delivery.kind, SessionMessageKind::Message { .. }),
                run_id: None,
                peer_turn_number: None,
                turn_record: None,
                state: None,
                previous: None,
            },
        )
    }

    fn register(&self, id: String, send: OpenSend) -> bool {
        let mut open = self.lock();
        let std::collections::hash_map::Entry::Vacant(entry) = open.entry(id) else {
            return false;
        };
        entry.insert(send);
        true
    }

    /// Only a still-running terminal carries process authority across a queue hold.
    pub(super) fn queued(&self, id: &str) {
        let mut open = self.lock();
        if let Some(entry) = open.get_mut(id)
            && entry.terminal.is_some()
        {
            entry.state = Some(SessionMessageState::Queued);
            entry.run_id = None;
            entry.peer_turn_number = None;
            entry.turn_record = None;
        } else {
            open.remove(id);
        }
    }

    /// A queue row can reuse the live terminal proof only for its original exchange.
    pub(super) fn resume(&self, delivery: &SessionMessageDelivery, context: SendContext) -> bool {
        {
            let mut open = self.lock();
            if let Some(entry) = open.get_mut(&delivery.message_id.to_string())
                && entry.state == Some(SessionMessageState::Queued)
                && entry.context.source == context.source
                && entry.context.target_session_id == context.target_session_id
                && entry.context.selected_conversation == context.selected_conversation
            {
                entry.state = None;
                return true;
            }
        }
        self.open(delivery, context, None)
    }

    /// A reservation alone cannot release a long call. Keep any reading the
    /// driver published before it returned its acceptance.
    pub(super) fn accepted(&self, message_id: &str) {
        if let Some(entry) = self.lock().get_mut(message_id) {
            entry.state.get_or_insert(SessionMessageState::Sent);
        }
    }

    /// A peer prompt already in transit should also release a long call.
    pub(super) fn has_incoming(&self, session: SessionId) -> bool {
        self.lock().values().any(|entry| {
            entry.context.target_session_id == session
                && entry
                    .context
                    .source
                    .peer_id()
                    .is_some_and(|sender| sender != session)
                && matches!(
                    entry.state,
                    Some(SessionMessageState::Sent | SessionMessageState::Held)
                )
        })
    }

    /// Both drivers check this event after reopening and before their first input write.
    pub(super) fn authorize_event(&self, id: QueueItemId) -> bool {
        let mut open = self.lock();
        let Some(entry) = open.get_mut(&id.to_string()) else {
            return false;
        };
        if !matches!(entry.context.source, MessageSource::Event(_)) {
            return false;
        }
        entry.event_authorized = true;
        true
    }

    /// Uncertainty or recovery keeps the durable attempt. Only a live attempt that
    /// never passed the driver's last check can be released for another try.
    pub(super) fn event_unattempted(&self, message_id: &str) -> bool {
        self.lock().get(message_id).is_some_and(|entry| {
            matches!(entry.context.source, MessageSource::Event(_)) && !entry.event_authorized
        })
    }

    /// Read the parties while the message is in flight.
    pub(crate) fn context(&self, message_id: &str) -> Option<SendContext> {
        self.lock()
            .get(message_id)
            .map(|entry| entry.context.clone())
    }

    /// Keep the local process identity off the wire and out of durable storage.
    pub(super) fn remember_terminal(&self, row: &Delivery, terminal: &TerminalCaller) {
        lock(&self.remote).insert(
            row.binding.route.message_id,
            RemoteOrigin {
                owner: row.owner,
                caller: MessageSource::Terminal(row.local),
                terminal: Some(terminal.into()),
                target: row.binding.peer,
                turn: None,
            },
        );
    }

    /// Only the original sender can authorize a stop. A restarted terminal
    /// bridge cannot establish that it has the same calling process.
    pub(super) fn remote_turn(&self, row: &Delivery, turn: PeerTurn) {
        if turn.message_id != row.binding.route.message_id {
            return;
        }
        let mut remote = lock(&self.remote);
        if row.binding.terminal {
            if let Some(entry) = remote.get_mut(&turn.message_id) {
                entry.turn = Some(turn);
            }
        } else {
            remote.insert(
                turn.message_id,
                RemoteOrigin {
                    owner: row.owner,
                    caller: MessageSource::Hosted(row.local),
                    terminal: None,
                    target: row.binding.peer,
                    turn: Some(turn),
                },
            );
        }
    }

    pub(super) fn close_remote(&self, id: QueueItemId) {
        lock(&self.remote).remove(&id);
    }

    pub(super) fn forget_remote_owner(&self, session: SessionId) {
        lock(&self.remote).retain(|_, origin| origin.owner != session);
    }

    pub(super) fn clear_remote(&self) {
        lock(&self.remote).clear();
    }

    /// Retain the original message ids. A late send must not become a new stop target.
    pub(crate) fn stop_origins(
        &self,
        caller: SessionId,
        terminal: Option<&TerminalCaller>,
    ) -> StopOrigins {
        let terminal = terminal.map(TerminalOrigin::from);
        let caller = MessageSource::peer(caller, terminal.is_some());
        let mut remote = HashMap::<SessionId, Option<PeerTurn>>::new();
        for origin in lock(&self.remote).values() {
            let Some(turn) = origin.turn else { continue };
            if origin.caller != caller || origin.terminal != terminal {
                continue;
            }
            remote
                .entry(origin.target)
                .and_modify(|known| {
                    if known.is_some_and(|prior| {
                        prior.run_id != turn.run_id || prior.turn_number != turn.turn_number
                    }) {
                        *known = None;
                    }
                })
                .or_insert(Some(turn));
        }
        let messages = self
            .lock()
            .iter()
            .filter(|(_, entry)| entry.sent_by(caller, terminal.as_ref()))
            .filter_map(|(id, entry)| entry.starts().map(|start| (id.clone(), start)))
            .collect();
        StopOrigins {
            caller,
            terminal,
            messages,
            remote,
        }
    }

    /// Several messages can open one turn together. Only the original sender's
    /// still-open members of that turn can authorize the stop.
    pub(super) fn stop_origin(
        &self,
        origins: &StopOrigins,
        target: SessionId,
        run: RunId,
        turn: Option<SafeInt<1>>,
    ) -> StopOrigin {
        let Some(turn) = turn else {
            return StopOrigin::Changed;
        };
        let opening = Opening {
            session: target,
            run,
            turn,
        };
        let mut origin = StopOrigin::Person;
        for (message, entry) in self.lock().iter() {
            if entry.starts() != Some(opening) {
                continue;
            }
            if entry.context.source.peer_id() == origins.caller.peer_id() {
                if entry.sent_by(origins.caller, origins.terminal.as_ref())
                    && origins.messages.get(message) == Some(&opening)
                {
                    return StopOrigin::Original;
                }
                origin = StopOrigin::Changed;
            } else if origin == StopOrigin::Person {
                origin = StopOrigin::OtherSession;
            }
        }
        origin
    }

    /// Hold only the chain delivered into this run. Returns true for a run's first chain.
    pub(super) fn remember_chain(
        &self,
        session: SessionId,
        run: RunId,
        chain: Vec<String>,
    ) -> bool {
        !chain.is_empty() && lock(&self.chains).insert((session, run), chain).is_none()
    }

    /// The end of a run releases its incoming chain, including any absorbed message.
    pub(super) fn release_chain(&self, session: SessionId, run: RunId) {
        lock(&self.chains).remove(&(session, run));
    }

    /// Carry the provider's original chain, including across providers that store none.
    pub(super) fn hop_chain(&self, session: SessionId, run: Option<RunId>) -> Vec<String> {
        run.and_then(|run| lock(&self.chains).get(&(session, run)).cloned())
            .unwrap_or_default()
    }

    /// A recovered send resumes at the state the log last committed.
    pub(super) fn restore(
        &self,
        send: &SessionMessageUpdatedPayload,
        context: SendContext,
        run_id: Option<RunId>,
        turn_record: Option<String>,
    ) -> bool {
        self.register(
            send.message_id.clone(),
            OpenSend {
                context,
                event_authorized: true,
                terminal: None,
                message: matches!(send.content, Some(SessionMessageKind::Message { .. })),
                run_id,
                peer_turn_number: send.receiver_turn_number,
                turn_record,
                state: Some(send.state),
                previous: None,
            },
        )
    }

    /// A private peer receipt has no message event. Keep the original sender,
    /// target and any observed turn while the driver verifies the opening.
    pub(super) fn restore_peer_terminal(&self, row: &Delivery, context: SendContext) -> bool {
        self.register(
            row.binding.route.message_id.to_string(),
            OpenSend {
                context,
                event_authorized: true,
                terminal: None,
                message: true,
                run_id: None,
                peer_turn_number: None,
                turn_record: row.terminal_turn.clone(),
                state: row.terminal_state,
                previous: None,
            },
        )
    }

    /// Close a failed handoff.
    pub(crate) fn close(&self, message_id: &str) {
        self.lock().remove(message_id);
    }

    /// Advance once per change, retaining only messages that can still have an outcome.
    pub(super) fn read(
        &self,
        reading: &SessionMessageReading,
        recovered: Option<&SessionMessageUpdatedPayload>,
    ) -> Option<SendMove> {
        use SessionMessageReading as Reading;
        use SessionMessageState as State;
        let mut reason = None;
        let mut end = None;
        let mut turn = None;
        let (message_id, mut state) = match reading {
            Reading::OpeningUnconfirmed {
                message_id,
                turn_record,
            } => {
                turn = Some(turn_record.clone());
                (message_id, State::Sent)
            }
            Reading::Held { message_id } => (message_id, State::Held),
            Reading::GivenBack { message_id } => (message_id, State::Queued),
            Reading::Delivered {
                message_id,
                turn_record,
            } => {
                turn.clone_from(turn_record);
                (message_id, State::Delivered)
            }
            Reading::Arrived(arrival) => {
                turn = arrival.run_id.map(|run| run.to_string());
                (&arrival.message_id, State::Delivered)
            }
            Reading::Refused {
                message_id,
                reason: words,
                drop_reason,
            } => {
                reason = words.clone().or_else(|| drop_reason.clone());
                (message_id, State::Refused)
            }
            Reading::NotDelivered { message_id } => (message_id, State::NotDelivered),
            Reading::NotReachable { message_id, reopen } => {
                reason = Some(reopen.clone());
                (message_id, State::NotDelivered)
            }
            Reading::Answered {
                message_id,
                turn_record,
                answer,
            } => {
                turn = Some(turn_record.clone());
                end = Some(SessionWaitEnd::Finished {
                    answer: answer.clone().unwrap_or_default(),
                });
                (message_id, State::Replied)
            }
            Reading::Failed {
                message_id,
                turn_record,
                notice,
            } => {
                turn = Some(turn_record.clone());
                reason = Some(notice.clone());
                end = Some(SessionWaitEnd::Failed {
                    notice: notice.clone(),
                });
                (message_id, State::NotDelivered)
            }
            Reading::FarReply(_) => return None,
        };
        let mut open = self.lock();
        let Some(entry) = open.get_mut(message_id) else {
            drop(open);
            if recovered.is_none() && state != State::Held {
                let mut inbox = lock(&self.inbox);
                if let Reading::Arrived(arrival) = reading
                    && inbox.get(message_id)?.target != arrival.session_id
                {
                    return None;
                }
                if let Some(receipt) = inbox.remove(message_id) {
                    let _connection = receipt.outcome.send(state);
                }
            }
            return None;
        };
        if let Some(expected) = recovered
            && (expected.message_id != *message_id
                || entry.state != Some(expected.state)
                || expected.target_session_id != entry.context.target_session_id
                || expected.source_session_id != entry.context.source.address()
                || expected.receiver_conversation != entry.context.selected_conversation
                || expected.sender_origin != entry.context.source.origin()
                || expected.is_terminal_target != entry.context.is_terminal_target
                || expected.by_person != entry.context.composer_mentions.is_some())
        {
            return None;
        }
        if let Reading::Arrived(arrival) = reading
            && arrival.session_id != entry.context.target_session_id
        {
            return None;
        }
        if end.is_some() {
            if entry.state != Some(State::Delivered) || entry.turn_record != turn {
                return None;
            }
            state = State::Replied;
        } else if entry.state == Some(State::Delivered)
            && !matches!(reading, Reading::NotReachable { .. })
        {
            // A late echo, idle notification or refusal cannot undo a receipt.
            return None;
        }
        let pending_opening = matches!(reading, Reading::OpeningUnconfirmed { .. });
        if entry.context.is_terminal_target
            && entry.state == Some(State::Sent)
            && entry.turn_record.is_some()
        {
            // A subsequent incomplete listing or missing item cannot undo
            // a confirmed client id or transfer its answer to another turn.
            if state != State::Delivered || (turn.is_some() && turn != entry.turn_record) {
                return None;
            }
        } else if entry.state == Some(state) && !pending_opening {
            return None;
        }
        entry.state = Some(state);
        let mut joins_turn = false;
        if let Reading::Arrived(arrival) = reading {
            if arrival.is_turn_start {
                entry.run_id = arrival.run_id;
                entry.peer_turn_number = arrival.peer_turn_number;
            } else {
                joins_turn = true;
            }
        }
        if !entry.context.is_terminal_target && matches!(reading, Reading::Delivered { .. }) {
            entry.run_id = turn.as_deref().and_then(|id| RunId::new(id).ok());
        }
        let starts_turn = if entry.context.is_terminal_target {
            turn.is_some() && !pending_opening
        } else {
            entry.run_id.is_some()
        };
        if state == State::Delivered || pending_opening {
            entry.turn_record.clone_from(&turn);
        } else if entry.run_id.is_some() {
            turn.clone_from(&entry.turn_record);
        }
        let (finished, after) = oneshot::channel();
        let previous = entry.previous.replace(after);
        let peer_turn_number = entry.peer_turn_number;
        let context = entry.context.clone();
        if !entry.message {
            end = None;
            // A coalesced reply belongs to a single receipt per sender. Keep
            // the other receipts final without offering the same turn again.
            if state == State::Replied && matches!(context.source, MessageSource::Remote(_)) {
                turn = None;
            }
        }
        let closed = matches!(state, State::Replied | State::Refused | State::NotDelivered)
            || (state == State::Delivered && (!entry.message || joins_turn || turn.is_none()));
        if closed {
            open.remove(message_id);
        }
        if end.is_some() {
            for other in open.values_mut().filter(|other| {
                other.state == Some(State::Delivered)
                    && other.turn_record == turn
                    && other.peer_turn_number == peer_turn_number
                    && other.context.source == context.source
                    && other.context.target_session_id == context.target_session_id
            }) {
                // Each send gets its own terminal state, only one gets the shared answer.
                other.message = false;
            }
        }
        Some(SendMove {
            message_id: message_id.clone(),
            context,
            state,
            starts_turn,
            peer_turn_number,
            reason,
            turn_record: turn,
            end,
            previous,
            _finished: finished,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, OpenSend>> {
        lock(&self.open)
    }
}
