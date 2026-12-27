//! The method registry: each method's handler, registered once at start under its wire name and
//! frozen before the socket listens, and the one dispatch path every gate in front of it shares. A
//! call's params are checked and read once before its handler runs, and its result is held to its
//! rules before it is written. A forwarded connection adds its own signaling methods only
//! for its lifetime. A preview page answers the page host methods itself.

use std::collections::HashMap;
use std::collections::hash_map::Entry as MapEntry;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::message::{JsonRpcError, MachineRoute};
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method::{Method, MethodDescriptor, ProcedureType, SubscriptionMethod};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::attachment::{ReceivedError, parse_received, write};
use sidekicks_platforms::PinnedProcess;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::caller_process::provider_services::ProviderHookOrigin;
use crate::domain_error::DomainError;
use crate::in_flight_mutations::RecordedCallId;
use crate::stream::feed::{Feed, SendGate};

/// The gateway's id for one connection, unique for the daemon's life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TransportId(pub u64);

/// The gateway stamps the source of the connection independently of its device ID.
/// Only the local gateway can establish that an action came from this computer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CallOrigin {
    /// A local connection. While the database is being repaired its device row is unavailable.
    Local(Option<DeviceId>),
    /// A linked client on its authenticated channel.
    ForwardedDevice {
        /// The verified device link.
        device_id: DeviceId,
        /// The link's public key at the channel handshake.
        channel_key: [u8; 32],
    },
    /// Another computer on its authenticated channel.
    ForwardedMachine {
        /// The verified machine registration.
        machine_id: MachineId,
        /// The registration's public key at the channel handshake.
        channel_key: [u8; 32],
        /// The computer's device ID for attribution and presence only.
        device_id: DeviceId,
    },
}

/// What the gateway stamps on every call: never read from the request.
#[derive(Clone, Debug)]
pub struct HandlerContext {
    /// The connection the call arrived on.
    pub transport_id: TransportId,
    /// Where the call came from and which device to record as its author.
    pub origin: CallOrigin,
    /// The authenticated channel's setup methods, bound to that connection alone.
    pub channel_methods: Option<Arc<MethodRegistry>>,
    /// The process the system names at the client's end of the connection, pinned at the
    /// connect; `None` where the system could not name it.
    pub caller_process: Option<PinnedProcess>,
    /// The provider connections identified by the pinned caller chain for a hook-only call.
    pub hook_origin: Option<Arc<ProviderHookOrigin>>,
    /// Canceled when the client sends `$/cancelRequest` for this call, or when its connection
    /// closes.
    pub cancellation: CancellationToken,
    /// The call's place among the mutating calls the daemon is running, which a flush or a stop
    /// waits behind; `None` for a call that is not recorded.
    pub recorded_call: Option<RecordedCallId>,
    /// Actions tied to queuing the result or to writing its last frame successfully.
    pub after_reply: AfterReply,
}

/// A queued result can initiate shutdown. Only a successful final write confirms delivery.
#[derive(Clone, Default)]
pub struct AfterReply(Arc<Mutex<ReplyActions>>);

#[derive(Default)]
struct ReplyActions {
    queued: Option<Box<dyn FnOnce() + Send>>,
    written: Option<oneshot::Sender<()>>,
}

/// A call whose handler needs the calling device arrived on a connection that carries none.
#[derive(Debug, thiserror::Error)]
#[error("{method} needs the calling device")]
struct CallingDeviceMissing {
    /// The method whose handler asked.
    method: &'static str,
}

/// A handler's failure: a classified refusal, or a fault the client is told nothing of.
#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    /// A refusal with its code, answered as the error mapper writes it.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// A fault inside the daemon, answered `-32603` with no detail.
    #[error(transparent)]
    Internal(Box<dyn Error + Send + Sync>),
    /// The call ended unanswered: its client canceled it or its connection closed (`-32800`).
    #[error("the call was canceled")]
    Canceled,
}

/// Why a dispatch produced no reply. No arm's message names the method or quotes the call.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// The selected machine's wire refusal, already checked by the client.
    #[error("the selected machine refused the request")]
    Remote(Box<JsonRpcError>),
    /// No method is registered under the call's name.
    #[error("the method is not served")]
    MethodNotFound,
    /// The params broke the method's contract, so the handler never ran; never logged, since the
    /// sources can quote the received value.
    #[error("the params break the method's contract")]
    ParamsInvalid(#[source] ReceivedError),
    /// The handler refused the call.
    #[error(transparent)]
    Refused(DomainError),
    /// The call was canceled before its handler answered (`-32800`).
    #[error("the call was canceled")]
    Canceled,
    /// A fault inside the daemon.
    #[error(transparent)]
    Internal(Box<dyn Error + Send + Sync>),
    /// The handler's answer broke its contract's rules: `report` holds each broken rule at its path
    /// in the type's names, `value` the answer's JSON those paths resolve against.
    #[error("the daemon's answer breaks its contract")]
    ResultInvalid {
        /// Each broken rule.
        #[source]
        report: garde::Report,
        /// The answer as it would have been written.
        value: serde_json::Value,
    },
}

/// One call as the gateway hands it over: the method's wire name, its params as received (absent
/// when the request carried none) and the attachments that came with the message.
pub struct Request {
    /// Only a local connection may name its selected-machine subscription.
    pub machine_route: Option<MachineRoute>,
    /// The method's wire name.
    pub method: String,
    /// The params as received; `None` when the request carried none.
    pub params: Option<Box<RawValue>>,
    /// The attachments the params' byte placeholders name.
    pub attachments: Vec<Bytes>,
}

/// A value written for the wire: its JSON and its attachments, as `wire::attachment::write` makes.
pub struct EncodedValue {
    /// The JSON, a placeholder for each byte member.
    pub json: Vec<u8>,
    /// The attachments, in placeholder order.
    pub attachments: Vec<Bytes>,
}

/// What a dispatch answers.
pub enum Reply {
    /// A query's or mutation's result, checked and encoded.
    Result(EncodedValue),
    /// A subscribe call's acknowledgment, checked and encoded, its subscription's id, and the
    /// feed the gateway starts only once it has written the acknowledgment's END chunk.
    Subscription {
        /// The acknowledgment, which carries `subscription_id`.
        acknowledgment: EncodedValue,
        /// The subscribe method's wire name, which the subscription's log lines carry.
        method: &'static str,
        /// The subscription's id, minted by the registry.
        subscription_id: SubscriptionId,
        /// The subscription's emissions.
        feed: Box<dyn EncodedFeed>,
    },
}

/// A subscription's emissions, each checked and encoded, read only when its gate allows.
pub trait EncodedFeed: Send {
    /// The next emission once `gate` lets a frame through; `Ok(None)` when the stream ended
    /// (finished, or its gate closed). An emission that fails its check is
    /// `DispatchError::ResultInvalid`; the feed's own failure is `Refused` or `Internal`.
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<EncodedValue>, DispatchError>>;
}

/// The one dispatch path: the registry and every gate implement it; a gate holds the next one as
/// `Arc<dyn Dispatch>` and the frozen registry for `descriptor`.
pub trait Dispatch: Send + Sync {
    /// Answers `request` under `context`; every way it produces no reply is a `DispatchError`.
    fn dispatch(
        &self,
        request: Request,
        context: HandlerContext,
    ) -> BoxFuture<'static, Result<Reply, DispatchError>>;
}

/// Why a method could not be registered; the daemon's start ends with it.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    /// A second handler for a name already registered.
    #[error("method {method} is registered twice")]
    Duplicate {
        /// The method's wire name.
        method: &'static str,
    },
    /// A subscribe method registered through `register`, or a query or mutation through
    /// `register_subscription`.
    #[error("method {method} is registered through the form of another kind of method")]
    WrongForm {
        /// The method's wire name.
        method: &'static str,
    },
}

/// What a query's or a mutation's handler returns: its result, or why it gave none.
type HandlerAnswer<T> = BoxFuture<'static, Result<T, HandlerError>>;

/// One registered method's call with its types erased: params and attachments in, reply out.
type Call = Box<
    dyn Fn(
            Option<Box<RawValue>>,
            Vec<Bytes>,
            HandlerContext,
        ) -> BoxFuture<'static, Result<Reply, DispatchError>>
        + Send
        + Sync,
>;

/// One registered method: its table entry and its call.
struct RegisteredMethod {
    descriptor: &'static MethodDescriptor,
    call: Option<Call>,
}

/// Selected calls use the same descriptors and gates as ordinary local calls.
pub type MachineDispatch = Box<
    dyn Fn(
            MachineRoute,
            &'static MethodDescriptor,
            Request,
            HandlerContext,
        ) -> BoxFuture<'static, Result<Reply, DispatchError>>
        + Send
        + Sync,
>;

/// The registry while the daemon starts: each method's handler registered once, then frozen.
#[derive(Default)]
pub struct MethodRegistryBuilder {
    selected: Option<MachineDispatch>,
    methods: HashMap<&'static str, RegisteredMethod>,
}

/// The registry frozen at start: no lock, read by every gate.
pub struct MethodRegistry {
    selected: Option<MachineDispatch>,
    methods: HashMap<&'static str, RegisteredMethod>,
}

/// A subscribe handler's typed feed, each emission held to its rules and written for the wire.
struct CheckedFeed<Emission> {
    feed: Box<dyn Feed<Emission = Emission>>,
}

impl AfterReply {
    /// Leaves `action` to run once the result is queued, in place of any left before.
    pub fn set(&self, action: impl FnOnce() + Send + 'static) {
        lock(&self.0).queued = Some(Box::new(action));
    }

    /// Runs the action left, if any, once.
    pub fn run(&self) {
        let action = lock(&self.0).queued.take();
        if let Some(action) = action {
            action();
        }
    }

    /// Request a receipt for the result. A canceled call, error or failed write closes it unsent.
    pub fn when_written(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        lock(&self.0).written = Some(sender);
        receiver
    }

    /// Take the requested receipt for the transport to send after the result's final frame.
    pub fn take_write_receipt(&self) -> Option<oneshot::Sender<()>> {
        lock(&self.0).written.take()
    }
}

impl fmt::Debug for AfterReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AfterReply")
    }
}

impl CallOrigin {
    /// The authenticated peer and the exact channel key it proved. A local label never suffices.
    pub fn remote_peer(&self) -> Option<(PeerId, [u8; 32])> {
        match self {
            Self::Local(_) => None,
            Self::ForwardedDevice {
                device_id,
                channel_key,
            } => Some((
                PeerId::Device {
                    device_id: device_id.clone(),
                },
                *channel_key,
            )),
            Self::ForwardedMachine {
                machine_id,
                channel_key,
                ..
            } => Some((
                PeerId::Machine {
                    machine_id: machine_id.clone(),
                },
                *channel_key,
            )),
        }
    }

    /// Whether the call came through the local gateway, even during repair.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }

    /// The authenticated device, absent only during local database repair.
    pub fn device_id(&self) -> Option<&DeviceId> {
        match self {
            Self::Local(device) => device.as_ref(),
            Self::ForwardedDevice { device_id, .. } | Self::ForwardedMachine { device_id, .. } => {
                Some(device_id)
            }
        }
    }

    /// The device for operations restricted to this computer, such as posting banners.
    pub fn local_device(&self) -> Option<&DeviceId> {
        self.device_id().filter(|_| self.is_local())
    }
}

impl HandlerContext {
    /// The device the call came from, for `method`'s handler. Fails `Internal` when the connection
    /// carries none: a handler that needs one was wired on a repairing service's socket, a fault in
    /// the daemon.
    pub fn calling_device(&self, method: &'static str) -> Result<DeviceId, HandlerError> {
        self.origin
            .device_id()
            .cloned()
            .ok_or_else(|| HandlerError::Internal(Box::new(CallingDeviceMissing { method })))
    }

    /// Whether the local gateway identified this machine's device. A missing device is
    /// the same wiring fault as for [`Self::calling_device`].
    pub fn called_on_this_machine(
        &self,
        method: &'static str,
        machine: &DeviceId,
    ) -> Result<bool, HandlerError> {
        let device = self.calling_device(method)?;
        Ok(self.origin.is_local() && &device == machine)
    }
}

impl From<HandlerError> for DispatchError {
    fn from(error: HandlerError) -> Self {
        match error {
            HandlerError::Refused(error) => Self::Refused(error),
            HandlerError::Internal(error) => Self::Internal(error),
            HandlerError::Canceled => Self::Canceled,
        }
    }
}

impl MethodRegistryBuilder {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a query's or a mutation's `handler`; fails on a subscribe method, a malformed name
    /// and a name already registered. A query's handler is dropped when its call is canceled; a
    /// mutation's runs to its own answer and checks `cancellation` at its commit point itself.
    pub fn register<M, Handler>(&mut self, handler: Handler) -> Result<(), RegistrationError>
    where
        M: Method + 'static,
        M::Params: Send + 'static,
        M::Result: Send + 'static,
        Handler: Fn(M::Params, HandlerContext) -> HandlerAnswer<M::Result> + Send + Sync + 'static,
    {
        if M::DESCRIPTOR.procedure_type == ProcedureType::Subscription {
            return Err(RegistrationError::WrongForm {
                method: M::DESCRIPTOR.method,
            });
        }
        let handler = Arc::new(handler);
        let call: Call = Box::new(
            move |params: Option<Box<RawValue>>,
                  attachments: Vec<Bytes>,
                  context: HandlerContext| {
                answer_call::<M, Handler>(Arc::clone(&handler), params, attachments, context)
                    .boxed()
            },
        );
        self.insert(const { &M::DESCRIPTOR }, Some(call))
    }

    /// Registers a query or a mutation whose calls on one connection must be admitted in the order
    /// they arrive: `admit` runs inside the dispatch, before the gateway reads the connection's
    /// next message, and takes the call's place; `run` is the rest, which runs as `register`'s
    /// handlers do. `admit` never waits; its refusal answers the call. Fails as `register` does.
    pub fn register_ordered<M, Admit, Run, Admitted>(
        &mut self,
        admit: Admit,
        run: Run,
    ) -> Result<(), RegistrationError>
    where
        M: Method + 'static,
        M::Params: Send + 'static,
        M::Result: Send + 'static,
        Admit: Fn(&HandlerContext, &M::Params) -> Result<Admitted, HandlerError>
            + Send
            + Sync
            + 'static,
        Run: Fn(Admitted) -> HandlerAnswer<M::Result> + Send + Sync + 'static,
        Admitted: 'static,
    {
        if M::DESCRIPTOR.procedure_type == ProcedureType::Subscription {
            return Err(RegistrationError::WrongForm {
                method: M::DESCRIPTOR.method,
            });
        }
        let call: Call = Box::new(
            move |params: Option<Box<RawValue>>,
                  attachments: Vec<Bytes>,
                  context: HandlerContext| {
                if context.cancellation.is_cancelled() {
                    return futures::future::ready(Err(DispatchError::Canceled)).boxed();
                }
                let admitted = read_params::<M>(params.as_deref(), attachments)
                    .and_then(|params| admit(&context, &params).map_err(DispatchError::from));
                match admitted {
                    Ok(admitted) => finish_call::<M>(run(admitted), context.cancellation).boxed(),
                    Err(error) => futures::future::ready(Err(error)).boxed(),
                }
            },
        );
        self.insert(const { &M::DESCRIPTOR }, Some(call))
    }

    /// Registers a subscribe call's `handler`, which gets the subscription's id the registry mints
    /// and answers the acknowledgment carrying it and the typed feed; fails as `register` does.
    /// The handler is dropped when its call is canceled before it answers.
    pub fn register_subscription<M, Handler>(
        &mut self,
        handler: Handler,
    ) -> Result<(), RegistrationError>
    where
        M: SubscriptionMethod + 'static,
        M::Params: Send + 'static,
        M::Result: Send + 'static,
        M::Emission: Send + 'static,
        Handler: Fn(
                M::Params,
                HandlerContext,
                SubscriptionId,
            ) -> BoxFuture<
                'static,
                Result<(M::Result, Box<dyn Feed<Emission = M::Emission>>), HandlerError>,
            > + Send
            + Sync
            + 'static,
    {
        if M::DESCRIPTOR.procedure_type != ProcedureType::Subscription {
            return Err(RegistrationError::WrongForm {
                method: M::DESCRIPTOR.method,
            });
        }
        let handler = Arc::new(handler);
        let call: Call = Box::new(
            move |params: Option<Box<RawValue>>,
                  attachments: Vec<Bytes>,
                  context: HandlerContext| {
                answer_subscribe_call::<M, Handler>(
                    Arc::clone(&handler),
                    params,
                    attachments,
                    context,
                )
                .boxed()
            },
        );
        self.insert(const { &M::DESCRIPTOR }, Some(call))
    }

    /// Make a method available only to an authenticated selection. An ordinary
    /// request has no handler, even when it arrives on a forwarded connection.
    pub fn register_selected<M: Method>(&mut self) -> Result<(), RegistrationError> {
        self.insert(const { &M::DESCRIPTOR }, None)
    }

    /// Set the dispatcher for requests addressed to a local machine selection.
    pub fn route_machines(&mut self, dispatch: MachineDispatch) {
        assert!(self.selected.replace(dispatch).is_none());
    }

    /// Freezes the registry for dispatch; nothing registers after.
    pub fn freeze(self) -> MethodRegistry {
        MethodRegistry {
            methods: self.methods,
            selected: self.selected,
        }
    }

    fn insert(
        &mut self,
        descriptor: &'static MethodDescriptor,
        call: Option<Call>,
    ) -> Result<(), RegistrationError> {
        let method = descriptor.method;
        match self.methods.entry(method) {
            MapEntry::Occupied(_) => Err(RegistrationError::Duplicate { method }),
            MapEntry::Vacant(slot) => {
                slot.insert(RegisteredMethod { descriptor, call });
                Ok(())
            }
        }
    }
}

impl MethodRegistry {
    /// Resolve a method for the same connection used by the final dispatch.
    pub fn descriptor_for(
        &self,
        method: &str,
        context: &HandlerContext,
    ) -> Option<&'static MethodDescriptor> {
        self.lookup(method, &context.origin, context.channel_methods.as_deref())
            .map(|registered| registered.descriptor)
    }

    fn lookup<'a>(
        &'a self,
        method: &str,
        origin: &CallOrigin,
        channel: Option<&'a Self>,
    ) -> Option<&'a RegisteredMethod> {
        self.methods.get(method).or_else(|| {
            if origin.is_local() {
                return None;
            }
            channel?.methods.get(method)
        })
    }

    /// The table entry of `method`, or `None` when no handler is registered under it.
    pub fn descriptor(&self, method: &str) -> Option<&'static MethodDescriptor> {
        self.methods
            .get(method)
            .map(|registered| registered.descriptor)
    }
}

impl fmt::Debug for MethodRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.methods.keys()).finish()
    }
}

impl Dispatch for MethodRegistry {
    fn dispatch(
        &self,
        mut request: Request,
        mut context: HandlerContext,
    ) -> BoxFuture<'static, Result<Reply, DispatchError>> {
        let channel = context.channel_methods.take();
        match self.lookup(&request.method, &context.origin, channel.as_deref()) {
            Some(registered) if request.machine_route.is_some() => {
                if let (Some(dispatch), Some(route), true) = (
                    &self.selected,
                    request.machine_route.take(),
                    context.origin.is_local(),
                ) {
                    return dispatch(route, registered.descriptor, request, context);
                }
                futures::future::ready(Err(DispatchError::MethodNotFound)).boxed()
            }
            Some(RegisteredMethod {
                call: Some(call), ..
            }) => call(request.params, request.attachments, context),
            Some(_) | None => futures::future::ready(Err(DispatchError::MethodNotFound)).boxed(),
        }
    }
}

/// One query or mutation call: refused if already canceled, params read, the handler run (a
/// query's dropped on cancel), and the result checked and encoded.
async fn answer_call<M, Handler>(
    handler: Arc<Handler>,
    params: Option<Box<RawValue>>,
    attachments: Vec<Bytes>,
    context: HandlerContext,
) -> Result<Reply, DispatchError>
where
    M: Method + 'static,
    M::Params: 'static,
    Handler: Fn(M::Params, HandlerContext) -> HandlerAnswer<M::Result>,
{
    if context.cancellation.is_cancelled() {
        return Err(DispatchError::Canceled);
    }
    let params = read_params::<M>(params.as_deref(), attachments)?;
    let cancellation = context.cancellation.clone();
    finish_call::<M>((*handler)(params, context), cancellation).await
}

/// A query's or mutation's `answer` awaited (a query's dropped once `cancellation` is canceled),
/// and its result checked and encoded.
async fn finish_call<M>(
    answer: HandlerAnswer<M::Result>,
    cancellation: CancellationToken,
) -> Result<Reply, DispatchError>
where
    M: Method + 'static,
{
    let result = match M::DESCRIPTOR.procedure_type {
        ProcedureType::Mutation => answer.await?,
        ProcedureType::Query | ProcedureType::Subscription => cancellation
            .run_until_cancelled(answer)
            .await
            .ok_or(DispatchError::Canceled)??,
    };
    Ok(Reply::Result(encode_checked(&result)?))
}

/// One subscribe call: refused if already canceled, params read, a subscription id minted, the
/// handler run (dropped on cancel), and the acknowledgment checked and encoded beside the feed.
async fn answer_subscribe_call<M, Handler>(
    handler: Arc<Handler>,
    params: Option<Box<RawValue>>,
    attachments: Vec<Bytes>,
    context: HandlerContext,
) -> Result<Reply, DispatchError>
where
    M: SubscriptionMethod + 'static,
    M::Params: 'static,
    M::Emission: Send + 'static,
    Handler: Fn(
        M::Params,
        HandlerContext,
        SubscriptionId,
    ) -> BoxFuture<
        'static,
        Result<(M::Result, Box<dyn Feed<Emission = M::Emission>>), HandlerError>,
    >,
{
    if context.cancellation.is_cancelled() {
        return Err(DispatchError::Canceled);
    }
    let params = read_params::<M>(params.as_deref(), attachments)?;
    let cancellation = context.cancellation.clone();
    let subscription_id = mint_subscription_id();
    let answer = (*handler)(params, context, subscription_id);
    let (acknowledgment, feed) = cancellation
        .run_until_cancelled(answer)
        .await
        .ok_or(DispatchError::Canceled)??;
    Ok(Reply::Subscription {
        acknowledgment: encode_checked(&acknowledgment)?,
        method: M::DESCRIPTOR.method,
        subscription_id,
        feed: Box::new(CheckedFeed { feed }),
    })
}

/// A call's params read once against their contract; absent params read as the JSON `null`, which
/// every params schema refuses.
pub fn read_params<M>(
    params: Option<&RawValue>,
    attachments: Vec<Bytes>,
) -> Result<M::Params, DispatchError>
where
    M: Method + 'static,
    M::Params: 'static,
{
    let json = params.map_or("null", RawValue::get);
    parse_received::<M::Params>(json.as_bytes(), attachments).map_err(DispatchError::ParamsInvalid)
}

/// `value` held to its rules, then written for the wire; a broken rule is `ResultInvalid` with
/// the JSON it would have been written as, and a failed write is `Internal`.
pub fn encode_checked<T>(value: &T) -> Result<EncodedValue, DispatchError>
where
    T: Serialize + garde::Validate<Context = ()>,
{
    let checked = value.validate();
    let (json, attachments) =
        write(value).map_err(|error| DispatchError::Internal(Box::new(error)))?;
    match checked {
        Ok(()) => Ok(EncodedValue { json, attachments }),
        Err(report) => {
            let value = serde_json::from_slice(&json)
                .map_err(|error| DispatchError::Internal(Box::new(error)))?;
            Err(DispatchError::ResultInvalid { report, value })
        }
    }
}

/// Assign a fresh lane identity to one locally served subscription, including
/// a selected-machine feed shared by multiple desktop views.
pub fn mint_subscription_id() -> SubscriptionId {
    #[expect(
        clippy::disallowed_methods,
        reason = "a subscription id is an ephemeral token no row or event stores"
    )]
    let uuid = Uuid::now_v7();
    SubscriptionId::try_from(uuid).expect("a version 7 UUID is a subscription id")
}

impl<Emission> EncodedFeed for CheckedFeed<Emission>
where
    Emission: Serialize + garde::Validate<Context = ()> + Send + 'static,
{
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<EncodedValue>, DispatchError>> {
        async move {
            match self.feed.next(gate).await {
                Ok(Some(emission)) => encode_checked(&emission).map(Some),
                Ok(None) => Ok(None),
                Err(error) => Err(DispatchError::from(error)),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt as _;
    use serde_json::json;
    use sidekicks_contracts::method::{Method, MethodDescriptor, ProcedureType};
    use sidekicks_contracts::schema::received_check;
    use sidekicks_contracts::typescript::TypeName;
    use sidekicks_contracts::wire::attachment::ReceivedError;
    use sidekicks_contracts::wire::attachment::check_received;

    use super::{Dispatch as _, DispatchError, HandlerContext, MethodRegistryBuilder};
    use crate::call_fixtures::{Named, context, request};

    /// The wire name the test method registers under.
    const TEST_METHOD: &str = "test.checked";

    /// A unary query with a checked result.
    struct CheckedQuery;

    impl Method for CheckedQuery {
        type Params = Named;
        type Result = Named;
        const DESCRIPTOR: MethodDescriptor = MethodDescriptor {
            method: TEST_METHOD,
            procedure_type: ProcedureType::Query,
            is_mutating: false,
            params: TypeName::of::<Named>(),
            result: TypeName::of::<Named>(),
            emission: None,
            refusals: &[],
            received_check: received_check::<Named>,
            check_params: check_received::<Named>,
            keyed: false,
            takes_call_slot: true,
        };
    }

    #[tokio::test]
    async fn dispatch_refuses_invalid_params_and_invalid_unary_results() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let mut builder = MethodRegistryBuilder::new();
        builder
            .register::<CheckedQuery, _>(move |named: Named, _context: HandlerContext| {
                counted.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(Named {
                        name: format!("{} is too long", named.name),
                    })
                }
                .boxed()
            })
            .expect("the name registers");
        let registry = builder.freeze();
        let answer = registry
            .dispatch(
                request(TEST_METHOD, Some(&json!({ "name": 7 }))),
                context(1),
            )
            .await;
        assert!(matches!(
            answer,
            Err(DispatchError::ParamsInvalid(ReceivedError::Shape { .. }))
        ));
        let answer = registry
            .dispatch(
                request(TEST_METHOD, Some(&json!({ "name": "too long" }))),
                context(1),
            )
            .await;
        assert!(matches!(
            answer,
            Err(DispatchError::ParamsInvalid(ReceivedError::Rule { .. }))
        ));
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        let answer = registry
            .dispatch(
                request(TEST_METHOD, Some(&json!({ "name": "ok" }))),
                context(1),
            )
            .await;
        let Err(DispatchError::ResultInvalid { value, .. }) = answer else {
            panic!("the unary result must be refused");
        };
        assert_eq!(value, json!({ "name": "ok is too long" }));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
