//! The client's calls: each one's id and encoded request, the calls held behind the call cap or
//! while no link is open, the keyed calls a dropped link left to send again, and how each settles.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use serde_json::Value;
use serde_json::value::to_raw_value;
use sidekicks_contracts::device::ControlPlaneCall;
use sidekicks_contracts::jsonrpc::framing::MessageBody;
use sidekicks_contracts::jsonrpc::message::{
    CANCEL_REQUEST_METHOD, CancelRequestParams, ENVELOPE_PROTOCOL_VERSION_EXEMPT_METHODS,
    JsonRpcId, JsonRpcMessage, MAX_CALLS_IN_FLIGHT, MAX_CONTROL_PLANE_CALLS, MachineRoute,
};
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::jsonrpc::streaming::{
    SubscriptionCancel, SubscriptionCancelRequest, SubscriptionId,
};
use sidekicks_contracts::method::{KEYED_CALL_RESEND_WINDOW, Method as _};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::attachment::AttachmentError;
use sidekicks_std::mutex_lock::{get_mut, lock};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{Destination, RawReply, RawRequest, typed_request};
use crate::error::{ClientError, LinkFault, RemoteError, ReplyError, RequestError};
use crate::terminal_write::ShellQueues;
use crate::transport::daemon_requests::DaemonRequestAnswers;
use crate::transport::link::LinkShared;
use crate::transport::subscription::{
    OpenedSubscription, SubscriptionHandle, SubscriptionShared, probe_subscription_id,
};

/// A call's key in the client's table: the id it first took, kept when a resend takes another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CallKey(u64);

/// Where a call stands: held in the client, or in flight on one link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Held,
    InFlight { generation: u64 },
}

/// Which limits apply when this call enters flight.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallSlot {
    Ordinary,
    ControlPlane,
}

/// What to do if a caller withdraws after its request has left.
#[derive(Clone, Copy)]
pub(super) enum Withdrawal {
    /// Request cancellation and leave the reply available to the caller.
    Cancel,
    /// The caller dropped its future. Forget the resend without sending a cancel.
    Drop,
}

/// Who a call's answer goes to.
pub(crate) enum Answer {
    /// A caller waiting for the reply.
    Call(oneshot::Sender<Result<RawReply, ClientError>>),
    /// A call for this link's responder. It still waits for a slot, but never for another link.
    Current(oneshot::Sender<Result<RawReply, ClientError>>),
    /// A caller waiting for a subscription's acknowledgment and stream.
    Subscribe(oneshot::Sender<Result<OpenedSubscription, ClientError>>),
    /// Open the stream only on the caller's exact link, including after waiting for a slot.
    CurrentSubscribe(oneshot::Sender<Result<OpenedSubscription, ClientError>>),
    /// Nobody: the cancel a stream sends as it is dropped, for the subscription it names; a
    /// failure is logged.
    Detached(SubscriptionId),
}

/// One call the client holds or has in flight.
struct Call {
    method: &'static str,
    /// Calls exempt from the cap take no slot.
    slot: Option<CallSlot>,
    /// A keyed call's request, kept so a dropped link's call can be sent again under a new id;
    /// dropped once the caller went away.
    resend: Option<RawRequest>,
    /// The first loss, retained so an expired replay fails as that loss. No second replay.
    first_loss: Option<LinkFault>,
    /// A channel can stay live at the relay without proving that the machine can answer.
    /// Bound only a resend, never the wait for an answer on a live link.
    replay_until: Option<Instant>,
    /// The encoded message, until it is sent.
    message: Option<Bytes>,
    /// The id it is sent under.
    id: u64,
    phase: Phase,
    /// Whether its `$/cancelRequest` went out.
    is_cancel_sent: bool,
    answer: Answer,
}

/// Whether the client has a link: none yet or one being replaced, one open, or none coming back.
#[derive(Default)]
enum LinkStatus {
    #[default]
    Waiting,
    Open(Arc<LinkShared>),
    /// A different desktop release. Only lifecycle calls pinned to this socket may run.
    Restart(Arc<LinkShared>),
    Down(LinkFault),
}

/// Every call and the link status, under one lock.
#[derive(Default)]
struct ClientState {
    link: LinkStatus,
    destination: Option<Destination>,
    next_generation: u64,
    /// Held calls and resend keys belong to the first device this client reached.
    device_id: Option<DeviceId>,
    calls: HashMap<CallKey, Call>,
    /// Each in-flight call's key by the id its answer comes under.
    answers: HashMap<u64, CallKey>,
    /// Held calls in the order they go out: a dropped link's keyed calls first, then the rest.
    held: VecDeque<CallKey>,
    /// The slot-taking calls in flight on the open link.
    slots_in_use: usize,
    /// Calls using both an ordinary slot and a control-plane slot.
    control_plane_in_use: usize,
}

/// The client's shared state: every handle and the link handles hold it strongly, the link tasks
/// weakly, so the last handle's drop ends the open link and closes its socket.
#[derive(Default)]
pub(crate) struct ClientShared {
    next_id: AtomicU64,
    state: Mutex<ClientState>,
    /// The shells' write queues, one per shell, which every pane typing over this client shares.
    pub(crate) shell_queues: ShellQueues,
    /// The caller's answers to the requests the daemon sends, by method.
    pub(crate) daemon_requests: DaemonRequestAnswers,
}

impl Call {
    fn replay_expired(&self) -> bool {
        self.replay_until
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl Answer {
    fn opens_lane(&self) -> bool {
        matches!(self, Self::Subscribe(_) | Self::CurrentSubscribe(_))
    }

    fn current_only(&self) -> bool {
        matches!(self, Self::Current(_) | Self::CurrentSubscribe(_))
    }

    /// Settles the call with `error`.
    fn fail(self, error: ClientError) {
        match self {
            Self::Call(sender) | Self::Current(sender) => deliver(sender, Err(error)),
            Self::Subscribe(sender) | Self::CurrentSubscribe(sender) => deliver(sender, Err(error)),
            Self::Detached(_) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "A dropped stream's cancel failed"
            ),
        }
    }
}

/// Hands `answer` to its caller; a caller that went away is no fault.
fn deliver<T>(sender: oneshot::Sender<Result<T, ClientError>>, answer: Result<T, ClientError>) {
    if sender.send(answer).is_err() {
        tracing::debug!("A call's caller went away before its answer");
    }
}

impl ClientState {
    fn check_device(&self, device_id: Option<&DeviceId>) -> Result<(), ClientError> {
        if let Some(known) = &self.device_id
            && Some(known) != device_id
        {
            return Err(ClientError::not_connected(LinkFault::DeviceChanged));
        }
        Ok(())
    }

    fn can_send(&self, call: &Call) -> bool {
        call.slot.is_none()
            || (self.slots_in_use < MAX_CALLS_IN_FLIGHT
                && (call.slot != Some(CallSlot::ControlPlane)
                    || self.control_plane_in_use < MAX_CONTROL_PLANE_CALLS))
    }

    /// Sends the call `key` on `link`, encoding it again under a new id when it is a resend.
    fn send(&mut self, ids: &AtomicU64, key: CallKey, link: &Arc<LinkShared>) {
        let call = self
            .calls
            .get_mut(&key)
            .expect("a call being sent is in the table");
        let message = if let Some(message) = call.message.take() {
            if call.resend.is_some() && matches!(self.destination, Some(Destination::Channel(_))) {
                call.replay_until = Some(Instant::now() + KEYED_CALL_RESEND_WINDOW);
            }
            message
        } else {
            // Time spent reconnecting or waiting for a slot also counts.
            if call.replay_expired() {
                let cause = call.first_loss.take().expect("only a lost call is resent");
                let failed = self.calls.remove(&key).expect("the call is in the table");
                failed.answer.fail(ClientError::link_down(cause));
                return;
            }
            let request = call
                .resend
                .clone()
                .expect("a call sent again keeps its request");
            call.id = take_id(ids);
            match encode_request(call.id, request, None) {
                Ok(message) => message,
                Err(error) => {
                    if let Some(call) = self.calls.remove(&key) {
                        call.answer.fail(error);
                    }
                    return;
                }
            }
        };
        if let Some(slot) = call.slot {
            self.slots_in_use += 1;
            if slot == CallSlot::ControlPlane {
                self.control_plane_in_use += 1;
            }
        }
        call.phase = Phase::InFlight {
            generation: link.generation(),
        };
        self.answers.insert(call.id, key);
        link.push_message(message);
    }

    /// Keep the forwarded calls in order while leaving the remaining slots available
    /// to the rest of the application. Only slot-taking calls wait on an open link.
    fn drain(&mut self, ids: &AtomicU64) {
        let LinkStatus::Open(link) = &self.link else {
            return;
        };
        let link = Arc::clone(link);
        while self.slots_in_use < MAX_CALLS_IN_FLIGHT
            && let Some(index) = self
                .held
                .iter()
                .position(|key| self.can_send(&self.calls[key]))
        {
            let key = self.held.remove(index).expect("the held call was found");
            self.send(ids, key, &link);
        }
    }

    /// Sends every held call a newly opened link can take, in order: each slotless one, and the
    /// slot-taking ones up to the cap.
    fn drain_all(&mut self, ids: &AtomicU64, link: &Arc<LinkShared>) {
        for key in std::mem::take(&mut self.held) {
            if self.can_send(&self.calls[&key]) {
                self.send(ids, key, link);
            } else {
                self.held.push_back(key);
            }
        }
    }

    /// Remove this generation's calls in flight. Hold eligible keyed calls for
    /// one resend in ID order, ahead of all held calls. Fail the rest.
    fn take_link_calls(&mut self, generation: u64, fault: &LinkFault) -> Vec<Call> {
        let in_flight: Vec<CallKey> = self
            .calls
            .iter()
            .filter(|(_, call)| call.phase == Phase::InFlight { generation })
            .map(|(key, _)| *key)
            .collect();
        let mut resent = Vec::new();
        let mut failed = Vec::new();
        for key in in_flight {
            let call = self
                .calls
                .get_mut(&key)
                .expect("a call in flight is in the table");
            self.answers.remove(&call.id);
            if call.resend.is_some()
                && !call.is_cancel_sent
                && call.first_loss.is_none()
                && !call.replay_expired()
            {
                call.phase = Phase::Held;
                call.first_loss = Some(fault.clone());
                resent.push((call.id, key));
            } else if let Some(call) = self.calls.remove(&key) {
                failed.push(call);
            }
        }
        resent.sort_unstable_by_key(|(id, _)| *id);
        for (_, key) in resent.into_iter().rev() {
            self.held.push_front(key);
        }
        failed
    }

    fn retire_held_current_calls(&mut self, failed: &mut Vec<Call>) {
        self.held.retain(|key| {
            if !self
                .calls
                .get(key)
                .is_some_and(|call| call.answer.current_only())
            {
                return true;
            }
            failed.push(self.calls.remove(key).expect("the held call was found"));
            false
        });
    }
}

impl ClientShared {
    /// Read both counts under the same client lock as the transition from an opening to
    /// an admitted lane. Like sending a request, take the link lock inside this lock.
    pub(crate) fn receive_windows(&self, link: &LinkShared) -> usize {
        let phase = Phase::InFlight {
            generation: link.generation(),
        };
        let state = self.lock();
        let pending = state
            .calls
            .values()
            .filter(|call| call.phase == phase && call.answer.opens_lane())
            .count();
        link.admitted_windows().saturating_add(pending)
    }

    /// Allocate a link only to the original destination. In particular, never present a
    /// local token to a channel or send held calls to another machine or a replacement key.
    pub(super) fn next_generation(&self, destination: &Destination) -> Result<u64, ClientError> {
        let mut state = self.lock();
        if state.destination.get_or_insert_with(|| destination.clone()) != destination {
            return Err(ClientError::not_connected(LinkFault::DeviceChanged));
        }
        let generation = state.next_generation;
        state.next_generation = generation.wrapping_add(1);
        Ok(generation)
    }

    /// Registers a call now, so calls go out in the order they were made: it is sent on the open
    /// link, or on `pinned` past the cap, or held; one that cannot be written, one made while the
    /// client is down and one pinned to a link that ended settle at once.
    pub(super) fn register(
        &self,
        request: RawRequest,
        answer: Answer,
        pinned: Option<&Arc<LinkShared>>,
        selected: Option<&super::machine::Selection>,
    ) -> Result<CallKey, ClientError> {
        let (answer, pinned, route) = if let Some(selection) = selected {
            let route = selection.route(answer.current_only())?;
            // Only the remote leg may replay a keyed call. The local leg
            // always belongs to the transport that opened the selection.
            let answer = match answer {
                Answer::Call(reply) => Answer::Current(reply),
                Answer::Subscribe(reply) => Answer::CurrentSubscribe(reply),
                Answer::Current(_) | Answer::CurrentSubscribe(_) | Answer::Detached(_) => answer,
            };
            (answer, Some(&selection.link), Some(route))
        } else {
            (answer, pinned, None)
        };
        let id = take_id(&self.next_id);
        let key = CallKey(id);
        let method = request.descriptor.method;
        let current = answer.current_only();
        let slot = if !request.descriptor.takes_call_slot || (pinned.is_some() && !current) {
            None
        } else if method == ControlPlaneCall::DESCRIPTOR.method {
            Some(CallSlot::ControlPlane)
        } else {
            Some(CallSlot::Ordinary)
        };
        let resend = (request.descriptor.keyed && !current).then(|| request.clone());
        let message = match encode_request(id, request, route) {
            Ok(message) => message,
            Err(error) => {
                answer.fail(error);
                return Ok(key);
            }
        };
        let call = Call {
            method,
            slot,
            resend,
            first_loss: None,
            replay_until: None,
            message: Some(message),
            id,
            phase: Phase::Held,
            is_cancel_sent: false,
            answer,
        };
        let mut guard = self.lock();
        let state = &mut *guard;
        if let Some(link) = pinned {
            // Checked under the client's lock: a link that ends after this settles the call. One
            // already ended sends nothing, so the call never left.
            if let Some(fault) = link.fault() {
                drop(guard);
                call.answer.fail(ClientError::not_connected(fault));
                return Ok(key);
            }
            if !current {
                state.calls.insert(key, call);
                state.send(&self.next_id, key, link);
                return Ok(key);
            }
            // A stream's follow-up can wait for a slot on its own link only. A drop
            // retires it with the other current calls, including one still held.
            if !matches!(&state.link, LinkStatus::Open(open) if Arc::ptr_eq(open, link)) {
                drop(guard);
                call.answer
                    .fail(ClientError::not_connected(LinkFault::Closed));
                return Ok(key);
            }
        }
        match &state.link {
            LinkStatus::Down(fault) => {
                let fault = fault.clone();
                drop(guard);
                call.answer.fail(ClientError::not_connected(fault));
            }
            LinkStatus::Open(link) if state.can_send(&call) => {
                let link = Arc::clone(link);
                state.calls.insert(key, call);
                state.send(&self.next_id, key, &link);
            }
            LinkStatus::Waiting if current => {
                drop(guard);
                call.answer
                    .fail(ClientError::not_connected(LinkFault::Closed));
            }
            LinkStatus::Restart(_) => {
                drop(guard);
                call.answer
                    .fail(ClientError::not_connected(LinkFault::Closed));
            }
            LinkStatus::Open(_) | LinkStatus::Waiting => {
                state.calls.insert(key, call);
                state.held.push_back(key);
            }
        }
        Ok(key)
    }

    /// Remove a held call unsent and return true. A call in flight keeps its slot
    /// until its answer, even when the caller will no longer read that answer.
    pub(super) fn withdraw(&self, key: CallKey, action: Withdrawal) -> bool {
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(call) = state.calls.get_mut(&key) else {
            return false;
        };
        let Phase::InFlight { generation } = call.phase else {
            state.calls.remove(&key);
            state.held.retain(|held| *held != key);
            return true;
        };
        match action {
            Withdrawal::Drop => call.resend = None,
            Withdrawal::Cancel if !call.is_cancel_sent => {
                call.is_cancel_sent = true;
                if let LinkStatus::Open(link) = &state.link
                    && link.generation() == generation
                {
                    send_cancel_request(link, call.id);
                }
            }
            Withdrawal::Cancel => {}
        }
        false
    }

    /// Settles the call answered under `id` on `link`; a freed slot sends the next held call. A
    /// subscribe call's success admits its lane and registers its stream before the next frame is
    /// read. An answer to no call in flight is dropped.
    pub(crate) fn receive_answer(
        self: &Arc<Self>,
        link: &Arc<LinkShared>,
        id: &JsonRpcId,
        outcome: Result<RawReply, RemoteError>,
    ) {
        let number = match id {
            JsonRpcId::Number(number) => number.as_u64(),
            JsonRpcId::String(_) | JsonRpcId::Null => None,
        };
        let call = {
            let mut guard = self.lock();
            let state = &mut *guard;
            let phase = Phase::InFlight {
                generation: link.generation(),
            };
            let Some((number, key)) = number
                .and_then(|number| state.answers.get(&number).map(|&key| (number, key)))
                .filter(|(_, key)| state.calls.get(key).is_some_and(|call| call.phase == phase))
            else {
                tracing::debug!("An answer to no call on this link was dropped");
                return;
            };
            state.answers.remove(&number);
            let call = state
                .calls
                .remove(&key)
                .expect("an id in flight names a call");
            if outcome.is_ok() && call.answer.opens_lane() {
                link.admit_lane();
            }
            if let Some(slot) = call.slot {
                state.slots_in_use -= 1;
                if slot == CallSlot::ControlPlane {
                    state.control_plane_in_use -= 1;
                }
                state.drain(&self.next_id);
            }
            call
        };
        match call.answer {
            Answer::Call(sender) | Answer::Current(sender) => {
                deliver(sender, outcome.map_err(ClientError::Remote));
            }
            Answer::Subscribe(sender) | Answer::CurrentSubscribe(sender) => {
                let opened = outcome
                    .map_err(ClientError::Remote)
                    .and_then(|acknowledgment| {
                        self.open_subscription(link, call.method, acknowledgment)
                    });
                // A caller gone by now drops the stream, which cancels it.
                deliver(sender, opened);
            }
            Answer::Detached(subscription_id) => {
                link.forget_released(subscription_id);
                if let Err(error) = outcome {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "A dropped stream's cancel was refused"
                    );
                }
            }
        }
    }

    /// Register the already admitted lane's stream. If the acknowledgment lacks a readable
    /// ID the link cancels the subscription its lane's first message names.
    fn open_subscription(
        self: &Arc<Self>,
        link: &Arc<LinkShared>,
        method: &'static str,
        acknowledgment: RawReply,
    ) -> Result<OpenedSubscription, ClientError> {
        let subscription_id =
            probe_subscription_id(&acknowledgment.json).map_err(|error| ClientError::Reply {
                method: method.to_owned(),
                source: ReplyError::Read(AttachmentError::Json(error)),
            })?;
        let shared = SubscriptionShared::new(method);
        link.register_subscription(subscription_id, Arc::clone(&shared));
        Ok(OpenedSubscription {
            acknowledgment,
            handle: SubscriptionHandle::new(
                subscription_id,
                shared,
                Arc::clone(link),
                Arc::downgrade(self),
            ),
        })
    }

    /// Sends a dropped stream's `$/subscription/cancel` on its link, its answer awaited by nobody.
    pub(crate) fn cancel_subscription_detached(
        &self,
        link: &Arc<LinkShared>,
        subscription_id: SubscriptionId,
    ) {
        match typed_request::<SubscriptionCancel>(&SubscriptionCancelRequest { subscription_id }) {
            Ok(request) => {
                self.register(request, Answer::Detached(subscription_id), Some(link), None)
                    .expect("a detached cancellation has no selection");
            }
            Err(error) => Answer::Detached(subscription_id).fail(error),
        }
    }

    /// Ends `link` for `fault`. Only eligible keyed calls can move to another link.
    /// Other calls tied to this link settle with `ClientError::link_down(fault)`.
    /// A link already ended is left as it is.
    pub(crate) fn end_link(&self, link: &Arc<LinkShared>, fault: LinkFault) {
        // An install or abandon must see the old generation's held calls as soon
        // as it can observe the closed socket.
        let mut state = self.lock();
        let Some(notify) = link.end(fault.clone()) else {
            return;
        };
        let generation = link.generation();
        let mut failed = state.take_link_calls(generation, &fault);
        if matches!(
            &state.link,
            LinkStatus::Open(open) | LinkStatus::Restart(open) if open.generation() == generation
        ) {
            state.link = LinkStatus::Waiting;
            state.slots_in_use = 0;
            state.control_plane_in_use = 0;
            state.retire_held_current_calls(&mut failed);
        }
        drop(state);
        notify();
        let faults = std::iter::repeat_n(fault, failed.len());
        for (call, fault) in failed.into_iter().zip(faults) {
            call.answer.fail(ClientError::link_down(fault));
        }
    }

    /// Rejects a different device before any verification call reaches the candidate link.
    pub(crate) fn check_device(&self, device_id: &DeviceId) -> Result<(), ClientError> {
        self.lock().check_device(Some(device_id))
    }

    /// Makes `link` the client's, closing any link open before it, then sends the held calls, a
    /// dropped link's keyed calls first. A different device or a closed socket fails before
    /// any held call leaves. Only a repair link on a fresh client lacks a device id.
    pub(crate) fn install(
        &self,
        link: &Arc<LinkShared>,
        device_id: Option<&DeviceId>,
        restart_only: bool,
    ) -> Result<(), ClientError> {
        if restart_only {
            // Resolve queued work before making the selected restart socket visible.
            self.abandon(LinkFault::Closed);
        } else if let Some(previous) = self.open_link() {
            self.end_link(&previous, LinkFault::Closed);
        }
        let mut state = self.lock();
        if let Some(fault) = link.fault() {
            return Err(ClientError::not_connected(fault));
        }
        state.check_device(device_id)?;
        if state.device_id.is_none() {
            state.device_id = device_id.cloned();
        }
        state.slots_in_use = 0;
        state.control_plane_in_use = 0;
        if restart_only {
            state.link = LinkStatus::Restart(Arc::clone(link));
        } else {
            state.link = LinkStatus::Open(Arc::clone(link));
            state.drain_all(&self.next_id, link);
        }
        Ok(())
    }

    /// Takes the client down for `cause`: the open link ends, every call waiting to be sent again
    /// after a drop settles `ClientError::link_down(cause)`, as its one resend found no link, and
    /// every other held call, never sent, settles `ClientError::not_connected(cause)`, as does
    /// every call made until a link opens again.
    pub(crate) fn abandon(&self, cause: LinkFault) {
        if let Some(link) = self.open_link() {
            self.end_link(&link, cause.clone());
        }
        let mut guard = self.lock();
        let state = &mut *guard;
        for key in std::mem::take(&mut state.held) {
            if let Some(call) = state.calls.remove(&key) {
                let failure = if call.first_loss.is_some() {
                    ClientError::link_down(cause.clone())
                } else {
                    ClientError::not_connected(cause.clone())
                };
                call.answer.fail(failure);
            }
        }
        state.link = LinkStatus::Down(cause);
    }

    /// Holds new calls for the next link again after the client was taken down; a client that is
    /// not down is left as it is.
    pub(crate) fn hold_calls(&self) {
        let mut state = self.lock();
        if matches!(state.link, LinkStatus::Down(_)) {
            state.link = LinkStatus::Waiting;
        }
    }

    /// Whether this client still holds calls for the next socket after a disconnection.
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(self.lock().link, LinkStatus::Waiting)
    }

    /// Only an installed application link can invoke a registered daemon request.
    pub(crate) fn serves_requests(&self, link: &Arc<LinkShared>) -> bool {
        matches!(&self.lock().link, LinkStatus::Open(open) if Arc::ptr_eq(open, link))
    }

    /// The open transport for lifecycle calls, including a pending restart.
    pub(crate) fn open_link(&self) -> Option<Arc<LinkShared>> {
        match &self.lock().link {
            LinkStatus::Open(link) | LinkStatus::Restart(link) => Some(Arc::clone(link)),
            LinkStatus::Waiting | LinkStatus::Down(_) => None,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ClientState> {
        lock(&self.state)
    }
}

impl Drop for ClientShared {
    fn drop(&mut self) {
        let state = get_mut(&mut self.state);
        if let LinkStatus::Open(link) | LinkStatus::Restart(link) = &state.link
            && let Some(notify) = link.end(LinkFault::Closed)
        {
            notify();
        }
    }
}

/// The next id: ids increase for the client's life and are never reused.
fn take_id(ids: &AtomicU64) -> u64 {
    ids.fetch_add(1, Ordering::Relaxed) + 1
}

/// `request` as one frame-codec message under `id`, carrying this build's protocol version unless
/// its method is exempt; fails as `ClientError::Request` past a cap or where the JSON fails.
fn encode_request(
    id: u64,
    request: RawRequest,
    machine_route: Option<MachineRoute>,
) -> Result<Bytes, ClientError> {
    let RawRequest {
        descriptor,
        params,
        attachments,
    } = request;
    let method = descriptor.method;
    let protocol_version = (!ENVELOPE_PROTOCOL_VERSION_EXEMPT_METHODS.contains(&method))
        .then(|| Value::String(CURRENT_PROTOCOL_VERSION.to_owned()));
    let message = JsonRpcMessage::Request {
        machine_route,
        id: JsonRpcId::Number(id.into()),
        method: method.to_owned(),
        params,
        protocol_version,
    };
    let encoded = message
        .to_vec()
        .map_err(RequestError::from)
        .and_then(|json| {
            MessageBody {
                json: Bytes::from(json),
                attachments,
            }
            .encode()
            .map_err(RequestError::from)
        });
    encoded.map_err(|source| ClientError::Request {
        method: method.to_owned(),
        source,
    })
}

/// Sends `$/cancelRequest` for the call `id` on `link`; it cannot fail but in serde itself, which
/// is logged.
fn send_cancel_request(link: &LinkShared, id: u64) {
    let encoded = to_raw_value(&CancelRequestParams {
        id: JsonRpcId::Number(id.into()),
    })
    .and_then(|params| {
        JsonRpcMessage::Notification {
            method: CANCEL_REQUEST_METHOD.to_owned(),
            params: Some(params),
        }
        .to_vec()
    })
    .map_err(RequestError::from)
    .and_then(|json| {
        MessageBody {
            json: Bytes::from(json),
            attachments: Vec::new(),
        }
        .encode()
        .map_err(RequestError::from)
    });
    match encoded {
        Ok(message) => link.push_message(message),
        Err(error) => tracing::error!(
            error = &error as &(dyn Error + 'static),
            "A call's $/cancelRequest could not be written"
        ),
    }
}
