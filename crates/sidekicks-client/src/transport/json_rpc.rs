//! The typed JSON-RPC client: typed and untyped calls and subscriptions over the link it holds,
//! each registered when it is made, so calls go out in the order they were made. Calls past the
//! call cap, or made while no link is open, wait in order; a keyed call a dropped link left in
//! flight is sent once more on the next link, and settles if that one drops too. A call bound
//! to the current responder fails instead of waiting for a new link.

use std::future::Future;
use std::sync::{Arc, Weak};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Sink, Stream};
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::{Frame, FrameCodec};
use sidekicks_contracts::jsonrpc::message::JsonRpcError;
use sidekicks_contracts::jsonrpc::negotiation::{
    CONNECTION_INITIALIZE_METHOD, ConnectionInitializeRequest, ConnectionInitializeResponse,
    DaemonHandshake,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method::{Method, MethodDescriptor, SubscriptionMethod};
use sidekicks_contracts::wire::attachment;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;

use self::calls::{Answer, CallKey, ClientShared, Withdrawal};
use super::daemon_requests::{DaemonRequest, DaemonRequestAnswer};
use super::link::{self, Link, LinkShared};
use super::subscription::{Subscription, read_raw_value, read_typed_value};
use crate::daemon_connection::{HANDSHAKE_DEADLINE, initialize_request};
use crate::error::{ClientError, LinkFault, RemoteError, ReplyError, RequestError};
use crate::terminal_write::ShellQueues;

pub(crate) mod calls;
mod machine;
pub use machine::MachineSelection;

/// The destination proven by the channel handshake. The service's initialization response
/// names the caller, so it cannot identify the machine that should receive held calls.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelEndpoint {
    /// The authenticated machine's identity in the caller's trust chain.
    pub machine_id: MachineId,
    /// The public channel key certified for that machine.
    pub channel_key: [u8; 32],
}

#[derive(Clone, PartialEq, Eq)]
enum Destination {
    Local,
    Channel(ChannelEndpoint),
}

/// Which responders may receive a call. A connection can also apply this to its whole lifetime.
#[derive(Clone, Copy, Debug)]
pub enum CallScope {
    /// Use this client's normal holding and keyed resend policy.
    Client,
    /// Wait for a slot only on this link. Never send to a replacement responder.
    CurrentLink,
}

/// A request as sent: the method's contract, its params' JSON, and the params' attachments.
#[derive(Clone, Debug)]
pub struct RawRequest {
    /// The method's contract: its wire name, whether it is keyed and whether it takes a slot.
    pub descriptor: &'static MethodDescriptor,
    /// The params' JSON, absent for a method that takes none.
    pub params: Option<Box<RawValue>>,
    /// The params' attachments, in the order their placeholders index them.
    pub attachments: Vec<Bytes>,
}

/// An answer's JSON (a result, an acknowledgment or a stream value) with its attachments.
#[derive(Debug)]
pub struct RawReply {
    /// The JSON as the daemon sent it.
    pub json: Box<RawValue>,
    /// The message's attachments.
    pub attachments: Vec<Bytes>,
}

/// The daemon's answer to `connection.initialize` on a link [`JsonRpcClient::open_link`] opened.
#[derive(Debug)]
pub enum HandshakeAnswer {
    /// The handshake's answer; the link is the client's.
    Initialized(ConnectionInitializeResponse),
    /// The `daemon.repairing` refusal: the daemon repairs its database file and serves only the
    /// lifecycle verbs on this link, which is open but not yet the client's.
    Repairing(RemoteError),
}

/// The typed JSON-RPC client; cheap to clone, every clone the same client. Calls made while no
/// link is open wait, in order, for the next link or for `abandon`; once every handle and `Link`
/// is dropped the open link ends and its socket closes.
#[derive(Clone, Default)]
pub struct JsonRpcClient {
    selected: Option<Arc<machine::Selection>>,
    shared: Arc<ClientShared>,
}

/// A link `open_link` is opening; dropped before it opened, it ends the link.
pub(crate) struct OpeningLink<'a> {
    client: &'a Arc<ClientShared>,
    link: Arc<LinkShared>,
    is_open: bool,
}

enum Cancellation {
    Explicit(CancellationToken),
    AlsoOnDrop(CancellationToken),
}

/// A registered call its caller waits on; dropped while still held, it leaves the client unsent.
struct PendingCall {
    client: Arc<ClientShared>,
    key: CallKey,
    cancel: Option<Cancellation>,
}

impl JsonRpcClient {
    /// A client with no link yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The handle over `shared`.
    pub(crate) fn from_shared(shared: Arc<ClientShared>) -> Self {
        Self {
            shared,
            selected: None,
        }
    }

    /// Tracks this client's reconnect lifetime without keeping its calls or socket alive.
    pub(crate) fn downgrade(&self) -> Weak<ClientShared> {
        Arc::downgrade(&self.shared)
    }

    /// The shells' write queues every clone of this client shares.
    pub(crate) fn shell_queues(&self) -> &ShellQueues {
        self.selected
            .as_ref()
            .map_or(&self.shared.shell_queues, |s| &s.shells)
    }

    /// Opens a link over `stream`: sends `connection.initialize` first (no envelope
    /// `protocolVersion`) and reads its answer; a successful answer, `compatible: false` among
    /// them, must name the same device on every link. Keyed calls from a dropped link go out under
    /// new ids in their order, then the held calls go out up to the cap. A `daemon.repairing`
    /// refusal keeps the link open but not the client's, so no held call goes out on a link that
    /// serves only the lifecycle verbs; the caller installs it with [`Self::install`] or closes
    /// it. Any other error answer or a reply that does not read closes it and fails with that
    /// error; a link that ends first, or before it becomes the client's, fails as not connected
    /// with its fault, since no call went out on it.
    pub async fn open_link<S>(
        &self,
        stream: S,
        initialize: &ConnectionInitializeRequest,
    ) -> Result<(HandshakeAnswer, Link), ClientError>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (answer, opening) = self.initialize_link(stream, initialize).await?;
        let link = opening.accept(&answer, false)?;
        Ok((answer, link))
    }

    /// Open a link on an already authenticated channel. Take `endpoint` from the handshake
    /// and keep this client for that destination within the current grant. A changed target,
    /// a refused or unanswered initialization or a lost channel fails before any replay.
    ///
    /// Carrier changes keep these same frame halves alive. On actual loss, the channel owner
    /// reconnects within the client's reopen window or abandons the client. Consumers drain
    /// their old subscriptions and reopen from the last cursor or byte offset they applied.
    pub async fn open_channel<R, W>(
        &self,
        endpoint: &ChannelEndpoint,
        incoming: R,
        outgoing: W,
    ) -> Result<(ConnectionInitializeResponse, Link), ClientError>
    where
        R: Stream<Item = Result<Frame, FramingError>> + Send + Unpin + 'static,
        W: Sink<Frame, Error = FramingError> + Send + Unpin + 'static,
    {
        let request = initialize_request(None);
        let destination = Destination::Channel(endpoint.clone());
        let handshake = self.initialize_frames(&destination, incoming, outgoing, &request);
        let (answer, opening) = timeout(HANDSHAKE_DEADLINE, handshake)
            .await
            .map_err(|_elapsed| ClientError::not_connected(LinkFault::Silent))??;
        let link = opening.accept(&answer, false)?;
        match answer {
            HandshakeAnswer::Initialized(response) => Ok((response, link)),
            HandshakeAnswer::Repairing(refusal) => {
                link.close(LinkFault::Closed);
                Err(ClientError::Remote(refusal))
            }
        }
    }

    /// Runs the handshake without releasing held calls. A failed handshake or dropped
    /// attempt closes the socket before any calls can be replayed on it.
    pub(crate) async fn initialize_link<S>(
        &self,
        stream: S,
        initialize: &ConnectionInitializeRequest,
    ) -> Result<(HandshakeAnswer, OpeningLink<'_>), ClientError>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        self.initialize_frames(
            &Destination::Local,
            FramedRead::new(reader, FrameCodec),
            FramedWrite::new(writer, FrameCodec),
            initialize,
        )
        .await
    }

    async fn initialize_frames<R, W>(
        &self,
        destination: &Destination,
        incoming: R,
        outgoing: W,
        initialize: &ConnectionInitializeRequest,
    ) -> Result<(HandshakeAnswer, OpeningLink<'_>), ClientError>
    where
        R: Stream<Item = Result<Frame, FramingError>> + Send + Unpin + 'static,
        W: Sink<Frame, Error = FramingError> + Send + Unpin + 'static,
    {
        let link = link::start(
            Arc::downgrade(&self.shared),
            self.shared.next_generation(destination)?,
            incoming,
            outgoing,
        );
        let opening = OpeningLink {
            client: &self.shared,
            link,
            is_open: false,
        };
        let answer = self.issue(
            typed_request::<DaemonHandshake>(initialize),
            Answer::Call,
            None,
            Some(&opening.link),
        );
        let answer = match answer.await {
            Ok(reply) => HandshakeAnswer::Initialized(read_reply::<ConnectionInitializeResponse>(
                CONNECTION_INITIALIZE_METHOD,
                reply,
            )?),
            Err(ClientError::Remote(refusal))
                if refusal.is_refusal(RefusalCode::DaemonRepairing) =>
            {
                HandshakeAnswer::Repairing(refusal)
            }
            Err(ClientError::Unavailable { cause, .. }) => {
                return Err(ClientError::not_connected(cause));
            }
            Err(error) => return Err(error),
        };
        Ok((answer, opening))
    }

    /// Makes `link`, opened on this client with a `daemon.repairing` answer, the client's, so
    /// calls go out on it; fails as not connected, with the link's fault, where it ended
    /// meanwhile.
    pub(crate) fn install(&self, link: &Link) -> Result<(), ClientError> {
        self.shared.install(link.shared(), None, false)
    }

    /// A typed call, registered now; the params are the caller's own (written with
    /// `wire::attachment::write`), and the reply is read with its attachments and held to its
    /// garde rules. Fails as the daemon refused it, as `ClientError::Reply` when the reply does
    /// not read, or as `ClientError::Request` when the params cannot be written.
    pub fn call<M>(
        &self,
        params: &M::Params,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(params, Answer::Call, None, None)
    }

    /// `call`, canceled by `cancel`: a held call settles `ClientError::Canceled` and sends
    /// nothing; a call in flight sends `$/cancelRequest` once and settles from the daemon's one
    /// answer.
    pub fn call_until<M>(
        &self,
        params: &M::Params,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(
            params,
            Answer::Call,
            Some(Cancellation::Explicit(cancel.clone())),
            None,
        )
    }

    /// Like `call_until`, but fail on a missing or lost connection, even for keyed
    /// requests. A caller waiting for a slot never moves to a replacement responder.
    pub fn call_current<M>(
        &self,
        params: &M::Params,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(
            params,
            Answer::Current,
            Some(Cancellation::Explicit(cancel.clone())),
            None,
        )
    }

    /// Like [`Self::call_current`], also request cancellation if the caller drops the
    /// future. Use for work owned by that wait, such as a temporary session query.
    /// A sent request still occupies its slot until its answer or link loss.
    pub fn call_current_cancel_on_drop<M>(
        &self,
        params: &M::Params,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(
            params,
            Answer::Current,
            Some(Cancellation::AlsoOnDrop(cancel.clone())),
            None,
        )
    }

    /// Send a follow-up only to the exact live connection that opened its stream.
    pub fn call_on_link<M: Method + 'static>(
        &self,
        params: &M::Params,
        link: &Link,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M> {
        self.call_current_on::<M>(params, link.shared())
    }

    /// A subscription's follow-up call. Wait for its normal slot only on the original
    /// responder and fail if it has gone away, even if another link is already open.
    pub(crate) fn call_current_on<M>(
        &self,
        params: &M::Params,
        link: &Arc<LinkShared>,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(params, Answer::Current, None, Some(link))
    }

    /// Register now with `call_until`'s cancellation and return the reply unread.
    pub fn call_raw(
        &self,
        scope: CallScope,
        request: RawRequest,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<RawReply, ClientError>> + Send + 'static + use<> {
        let answer = match scope {
            CallScope::Client => Answer::Call,
            CallScope::CurrentLink => Answer::Current,
        };
        self.issue(
            Ok(request),
            answer,
            Some(Cancellation::Explicit(cancel.clone())),
            None,
        )
    }

    /// Capture the responder for a sequence of lifecycle calls. Fail on a lost link.
    pub(crate) fn current_link(&self) -> Result<Arc<LinkShared>, ClientError> {
        self.shared
            .open_link()
            .ok_or_else(|| ClientError::not_connected(LinkFault::Closed))
    }

    /// Sends a call on this link alone, bypassing held calls. A lost link fails the call.
    pub(crate) fn call_raw_on(
        &self,
        request: RawRequest,
        link: &Arc<LinkShared>,
    ) -> impl Future<Output = Result<RawReply, ClientError>> + Send + 'static + use<> {
        self.issue(Ok(request), Answer::Call, None, Some(link))
    }

    /// Opens a subscription, registered now, and answers once its acknowledgment arrives, with
    /// the acknowledgment (read and held to its garde rules) and the stream; an acknowledgment
    /// that does not read cancels the subscription and fails as `ClientError::Reply`.
    pub fn subscribe<M>(
        &self,
        params: &M::Params,
    ) -> impl Future<Output = Result<(M::Result, Subscription<M::Emission>), ClientError>>
    + Send
    + 'static
    + use<M>
    where
        M: SubscriptionMethod + 'static,
    {
        self.issue_subscription::<M>(params, None)
    }

    /// Open a stream scoped to this link. A slot wait cannot carry its offer to a
    /// replacement connection.
    pub fn subscribe_on_link<M: SubscriptionMethod + 'static>(
        &self,
        params: &M::Params,
        link: &Link,
    ) -> impl Future<Output = Result<(M::Result, Subscription<M::Emission>), ClientError>>
    + Send
    + 'static
    + use<M> {
        self.issue_subscription::<M>(params, Some(link.shared()))
    }

    /// Register a typed subscription, optionally pinned to a live stream's responder.
    pub(crate) fn issue_subscription<M: SubscriptionMethod + 'static>(
        &self,
        params: &M::Params,
        link: Option<&Arc<LinkShared>>,
    ) -> impl Future<Output = Result<(M::Result, Subscription<M::Emission>), ClientError>>
    + Send
    + 'static
    + use<M> {
        let answer = if link.is_some() {
            Answer::CurrentSubscribe
        } else {
            Answer::Subscribe
        };
        let opening = self.issue(typed_request::<M>(params), answer, None, link);
        async move {
            let (acknowledgment, subscription) =
                opening.await?.into_stream(read_typed_value::<M::Emission>);
            let acknowledgment = read_reply::<M::Result>(M::DESCRIPTOR.method, acknowledgment)?;
            Ok((acknowledgment, subscription))
        }
    }

    /// The untyped subscribe, registered now: the acknowledgment and each value passed on unread
    /// (a value is the notify's `value` member with the message's attachments).
    pub fn subscribe_raw(
        &self,
        request: RawRequest,
    ) -> impl Future<Output = Result<(RawReply, Subscription<RawReply>), ClientError>>
    + Send
    + 'static
    + use<> {
        self.subscribe_raw_on(request, None)
    }

    /// Open a routed stream on the selected machine's current channel only.
    pub fn subscribe_raw_current(
        &self,
        request: RawRequest,
    ) -> impl Future<Output = Result<(RawReply, Subscription<RawReply>), ClientError>>
    + Send
    + 'static
    + use<> {
        let opening = self.issue(Ok(request), Answer::CurrentSubscribe, None, None);
        async move { Ok(opening.await?.into_stream(read_raw_value)) }
    }

    /// Subscribe on the same link that verified a lifecycle request's responder.
    /// A lost link fails a pinned opening instead of moving it to a new responder.
    pub(crate) fn subscribe_raw_on(
        &self,
        request: RawRequest,
        link: Option<&Arc<LinkShared>>,
    ) -> impl Future<Output = Result<(RawReply, Subscription<RawReply>), ClientError>>
    + Send
    + 'static
    + use<> {
        let opening = self.issue(Ok(request), Answer::Subscribe, None, link);
        async move { Ok(opening.await?.into_stream(read_raw_value)) }
    }

    /// Makes `answer` this client's answer to the daemon's `method` requests, replacing any before
    /// it; a request for a method with no answer is answered with method-not-found.
    pub fn answer_daemon_requests_raw(&self, method: &str, answer: DaemonRequestAnswer) {
        if self.selected.is_none() {
            self.shared.daemon_requests.register(method, answer);
        }
    }

    /// The typed `answer_daemon_requests_raw` for `M`: the params are read with their
    /// attachments and held to their garde rules, which fails the request as
    /// `request.paramsInvalid`, and the result is written with its attachments.
    pub fn answer_daemon_requests<M, F, Fut>(&self, answer: F)
    where
        M: Method + 'static,
        M::Params: 'static,
        F: Fn(M::Params) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<M::Result, JsonRpcError>> + Send + 'static,
    {
        let answer = Arc::new(answer);
        let raw: DaemonRequestAnswer = Arc::new(
            move |request: DaemonRequest| -> BoxFuture<'static, Result<RawReply, JsonRpcError>> {
                let answer = Arc::clone(&answer);
                Box::pin(async move {
                    let params = read_daemon_params::<M>(request)?;
                    let result = answer(params).await?;
                    let (json, attachments) = attachment::write(&result)
                        .map_err(|error| JsonRpcError::internal(error.to_string()))?;
                    let json = String::from_utf8(json).expect("serde_json writes UTF-8");
                    let json = RawValue::from_string(json)
                        .map_err(|error| JsonRpcError::internal(error.to_string()))?;
                    Ok(RawReply { json, attachments })
                })
            },
        );
        self.answer_daemon_requests_raw(M::DESCRIPTOR.method, raw);
    }

    /// A typed call sent on `link` alone, past the cap, never held; fails with the link's fault
    /// once it has ended.
    pub(crate) fn call_on<M>(
        &self,
        params: &M::Params,
        link: &Arc<LinkShared>,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M>
    where
        M: Method + 'static,
    {
        self.issue_typed::<M>(params, Answer::Call, None, Some(link))
    }

    fn issue_typed<M: Method + 'static>(
        &self,
        params: &M::Params,
        answer: fn(oneshot::Sender<Result<RawReply, ClientError>>) -> Answer,
        cancel: Option<Cancellation>,
        pinned: Option<&Arc<LinkShared>>,
    ) -> impl Future<Output = Result<M::Result, ClientError>> + Send + 'static + use<M> {
        let answer = self.issue(typed_request::<M>(params), answer, cancel, pinned);
        async move { read_reply::<M::Result>(M::DESCRIPTOR.method, answer.await?) }
    }

    /// Takes the client down: the open link ends, so a call in flight on it settles as a drop
    /// does; every call waiting to be sent again after a drop settles with
    /// `ClientError::link_down(cause)`, and every other held call with
    /// `ClientError::not_connected(cause)`, as does every call made until [`Self::hold_calls`] or
    /// a link opens again.
    pub fn abandon(&self, cause: LinkFault) {
        self.shared.abandon(cause);
    }

    /// After [`Self::abandon`], holds new calls again, in order, for the next link.
    pub fn hold_calls(&self) {
        self.shared.hold_calls();
    }

    /// Closes the open link (`LinkFault::Closed`), takes the client down as `abandon` does, and
    /// answers once the link's socket is closed.
    pub async fn close(&self) {
        let link = self.shared.open_link();
        self.shared.abandon(LinkFault::Closed);
        if let Some(link) = link {
            link.socket_closed().await;
        }
    }

    /// Registers a call now and answers the future that waits for its answer; a request that
    /// could not be built fails in that future.
    fn issue<T>(
        &self,
        request: Result<RawRequest, ClientError>,
        answer: fn(oneshot::Sender<Result<T, ClientError>>) -> Answer,
        cancel: Option<Cancellation>,
        pinned: Option<&Arc<LinkShared>>,
    ) -> impl Future<Output = Result<T, ClientError>> + Send + 'static + use<T>
    where
        T: Send + 'static,
    {
        let registered = request.and_then(|request| {
            let (sender, receiver) = oneshot::channel();
            let key =
                self.shared
                    .register(request, answer(sender), pinned, self.selected.as_deref())?;
            let pending = PendingCall {
                client: Arc::clone(&self.shared),
                key,
                cancel,
            };
            Ok((pending, receiver))
        });
        async move {
            let (pending, receiver) = registered?;
            pending.answer(receiver).await
        }
    }
}

impl PendingCall {
    /// Waits for the call's answer; a `cancel` that fires withdraws a held call as
    /// `ClientError::Canceled`, or sends a call in flight its `$/cancelRequest` and keeps waiting.
    async fn answer<T>(
        &self,
        mut receiver: oneshot::Receiver<Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        if let Some(Cancellation::Explicit(cancel) | Cancellation::AlsoOnDrop(cancel)) =
            &self.cancel
        {
            tokio::select! {
                biased;
                answer = &mut receiver => return received(answer),
                () = cancel.cancelled() => {}
            }
            if self.client.withdraw(self.key, Withdrawal::Cancel) {
                return Err(ClientError::Canceled);
            }
        }
        received(receiver.await)
    }
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        if matches!(self.cancel, Some(Cancellation::AlsoOnDrop(_))) {
            // A current-only call cannot replay. The table already ignores a settled key
            // and coalesces this with a cancellation sent while the token was being watched.
            self.client.withdraw(self.key, Withdrawal::Cancel);
        } else {
            self.client.withdraw(self.key, Withdrawal::Drop);
        }
    }
}

impl OpeningLink<'_> {
    /// Returns the socket for pre-installation checks unless a different device answered.
    pub(crate) fn for_verification(
        &self,
        response: &ConnectionInitializeResponse,
    ) -> Result<&Arc<LinkShared>, ClientError> {
        self.client.check_device(&response.device_id)?;
        Ok(&self.link)
    }

    /// Installs a successful handshake or hands the caller its repair link. A changed
    /// device or lost socket fails before any held call goes out.
    pub(crate) fn accept(
        mut self,
        answer: &HandshakeAnswer,
        restart_only: bool,
    ) -> Result<Link, ClientError> {
        if let HandshakeAnswer::Initialized(response) = answer {
            self.client
                .install(&self.link, Some(&response.device_id), restart_only)?;
        }
        self.is_open = true;
        Ok(Link::new(Arc::clone(&self.link), Arc::clone(self.client)))
    }
}

impl Drop for OpeningLink<'_> {
    fn drop(&mut self) {
        if !self.is_open {
            self.client.end_link(&self.link, LinkFault::Closed);
        }
    }
}

/// A call's answer; a call settled without one was dropped with its client.
fn received<T>(
    answer: Result<Result<T, ClientError>, oneshot::error::RecvError>,
) -> Result<T, ClientError> {
    answer.unwrap_or_else(|_closed| Err(ClientError::link_down(LinkFault::Closed)))
}

/// `M`'s request for `params`, written with its attachments; fails as `ClientError::Request` where
/// the params' own `Serialize` fails.
pub fn typed_request<M: Method>(params: &M::Params) -> Result<RawRequest, ClientError> {
    let descriptor = const { &M::DESCRIPTOR };
    let request_error = |source: serde_json::Error| ClientError::Request {
        method: descriptor.method.to_owned(),
        source: RequestError::Json(source),
    };
    let (json, attachments) = attachment::write(params).map_err(request_error)?;
    let json = String::from_utf8(json).expect("serde_json writes UTF-8");
    let params = RawValue::from_string(json).map_err(request_error)?;
    Ok(RawRequest {
        descriptor,
        params: Some(params),
        attachments,
    })
}

/// Reads a daemon's request params as `M`'s params with their attachments, checked as a server
/// checks what it receives; fails as `request.paramsInvalid`.
fn read_daemon_params<M>(request: DaemonRequest) -> Result<M::Params, JsonRpcError>
where
    M: Method,
    M::Params: 'static,
{
    let json = request.params.as_deref().map_or("null", RawValue::get);
    // The refusal names no value and its error is not logged, since its sources can quote one.
    attachment::parse_received(json.as_bytes(), request.attachments).map_err(|_refusal| {
        JsonRpcError::refusal(
            RefusalCode::RequestParamsInvalid,
            "The daemon's request params break their contract".to_owned(),
            None,
        )
    })
}

/// Reads `method`'s reply as `T` with its attachments, then holds it to `T`'s garde rules; fails
/// as `ClientError::Reply`.
fn read_reply<T>(method: &str, reply: RawReply) -> Result<T, ClientError>
where
    T: DeserializeOwned + garde::Validate<Context = ()>,
{
    let reply_error = |source: ReplyError| ClientError::Reply {
        method: method.to_owned(),
        source,
    };
    let value: T = attachment::parse(reply.json.get().as_bytes(), reply.attachments)
        .map_err(|error| reply_error(error.into()))?;
    value
        .validate()
        .map_err(|report| reply_error(report.into()))?;
    Ok(value)
}
