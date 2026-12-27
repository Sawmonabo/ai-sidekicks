//! One forward per accepted connection. The socket outlives its subscription only through
//! the reconnect grace. The registration, peer key and port approval always bound its life.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::incoming::MAX_OPEN_LANES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::preview::port::{
    PortTunnelId, PreviewPortTicketIssue, PreviewPortTunnelClose, PreviewPortTunnelFrame,
    PreviewPortTunnelOpen, PreviewPortTunnelOpened, PreviewPortTunnelResume,
    PreviewPortTunnelWrite,
};
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    CallOrigin, HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::subscriptions::subscription_limit_reached;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::SharedPorts;
use super::loopback::SharedPortConnectError;
use super::methods::port_not_shared;
use crate::hosted_account::{PortCertificate, RemoteGrant};
use crate::remote::channel::Peer;

mod connection;
mod web;

use connection::Connection;

type Opening = (
    PreviewPortTunnelOpened,
    Box<dyn Feed<Emission = PreviewPortTunnelFrame>>,
);
type Table = Mutex<HashMap<PortTunnelId, Arc<Connection>>>;

#[derive(Default)]
pub(super) struct Tunnels {
    active: Mutex<Weak<Registration>>,
    table: Arc<Table>,
}

struct Registration {
    grant: RemoteGrant,
    certificate: watch::Receiver<Option<PortCertificate>>,
    tickets: web::Tickets,
    capacity: Mutex<HashMap<PeerId, Weak<Semaphore>>>,
    stop: CancellationToken,
}

#[derive(Clone)]
struct Authority {
    peer: Peer,
    peers: watch::Receiver<Arc<HashMap<PeerId, Peer>>>,
    stop: CancellationToken,
}

impl SharedPorts {
    /// Hold the current enrollment across reconnects, until listening stops. Each accepted
    /// connection joins this grant's drain before dialing a local socket.
    #[must_use]
    pub(crate) fn allow_tunnels(
        &self,
        grant: &RemoteGrant,
        stop: &CancellationToken,
        certificate: watch::Receiver<Option<PortCertificate>>,
    ) -> impl Drop + Send + use<> {
        let registration = Arc::new(Registration {
            grant: grant.clone(),
            certificate,
            tickets: web::Tickets::default(),
            capacity: Mutex::default(),
            stop: stop.clone(),
        });
        *lock(&self.tunnels.active) = Arc::downgrade(&registration);
        registration
    }

    async fn open_tunnel(
        &self,
        port: Port,
        context: HandlerContext,
        subscription: SubscriptionId,
    ) -> Result<Opening, HandlerError> {
        let registration = lock(&self.tunnels.active).upgrade().ok_or_else(closed)?;
        let hold = registration.grant.hold().ok_or_else(closed)?;
        let authority = registration.authority(&context.origin)?;
        let slot = registration.reserve(authority.peer.id())?;
        let (socket, end) = tokio::select! {
            biased;
            () = context.cancellation.cancelled() => return Err(HandlerError::Canceled),
            () = authority.revoked() => return Err(closed()),
            connection = self.connect(port) => connection.map_err(connect_error)?.into_parts(),
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "an ephemeral socket id, never a row or event"
        )]
        let uuid = Uuid::now_v7();
        let id = PortTunnelId::try_from(uuid).expect("version 7 is a valid tunnel UUID");
        let connection = Connection::new(id, socket, authority, end);
        let answer = connection.attach(&context, subscription, None)?;
        lock(&self.tunnels.table).insert(id, Arc::clone(&connection));
        let table = Arc::downgrade(&self.tunnels.table);
        tokio::spawn(async move {
            let _slot = slot;
            let _hold = hold;
            connection.serve().await;
            if let Some(table) = table.upgrade() {
                lock(&table).remove(&id);
            }
        });
        Ok(answer)
    }
}

impl Registration {
    // Disconnecting frees a subscription lane before its tunnel expires. Count the retained
    // sockets against the same ceiling for this peer across transports, including pending dials.
    fn reserve(&self, peer: &PeerId) -> Result<OwnedSemaphorePermit, HandlerError> {
        let mut capacity = lock(&self.capacity);
        let slots = capacity
            .get(peer)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                capacity.retain(|_, previous| previous.strong_count() != 0);
                let slots = Arc::new(Semaphore::new(MAX_OPEN_LANES));
                capacity.insert(peer.clone(), Arc::downgrade(&slots));
                slots
            });
        slots
            .try_acquire_owned()
            .map_err(|_full| subscription_limit_reached().into())
    }

    fn authority(&self, origin: &CallOrigin) -> Result<Authority, HandlerError> {
        let peers = self.grant.peers();
        let (id, key) = identity(origin).ok_or_else(closed)?;
        let peer = peers
            .borrow()
            .get(&id)
            .filter(|peer| peer.channel_key() == key)
            .cloned()
            .ok_or_else(closed)?;
        Ok(Authority {
            peer,
            peers,
            stop: self.stop.clone(),
        })
    }
}

impl Authority {
    fn active(&self) -> bool {
        !self.stop.is_cancelled() && self.peer.authorized(&self.peers.borrow())
    }

    fn owns(&self, caller: &CallOrigin) -> bool {
        identity(caller)
            .is_some_and(|(id, key)| &id == self.peer.id() && key == self.peer.channel_key())
    }

    async fn revoked(&self) {
        let mut peers = self.peers.clone();
        tokio::select! {
            () = self.stop.cancelled() => {}
            _ = peers.wait_for(|current| !self.peer.authorized(current)) => {}
        }
    }
}

fn identity(origin: &CallOrigin) -> Option<(PeerId, [u8; 32])> {
    match origin {
        CallOrigin::Local(_) => None,
        CallOrigin::ForwardedDevice {
            device_id,
            channel_key,
        } => Some((
            PeerId::Device {
                device_id: device_id.clone(),
            },
            *channel_key,
        )),
        CallOrigin::ForwardedMachine {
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

impl Tunnels {
    fn get(&self, id: PortTunnelId) -> Result<Arc<Connection>, HandlerError> {
        lock(&self.table).get(&id).cloned().ok_or_else(closed)
    }
}

/// Register both subscription openings, writes, close and web ticket issuance.
/// Fails if any method already has a handler.
pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    ports: &Arc<SharedPorts>,
) -> Result<(), RegistrationError> {
    let issuing = Arc::clone(ports);
    registry.register::<PreviewPortTicketIssue, _>(move |request, context| {
        let ports = Arc::clone(&issuing);
        async move { ports.issue_ticket(request.port, &context.origin) }.boxed()
    })?;
    let opening = Arc::clone(ports);
    registry.register_subscription::<PreviewPortTunnelOpen, _>(
        move |request, context, subscription| {
            let ports = Arc::clone(&opening);
            async move { ports.open_tunnel(request.port, context, subscription).await }.boxed()
        },
    )?;
    let resuming = Arc::clone(ports);
    registry.register_subscription::<PreviewPortTunnelResume, _>(
        move |request, context, subscription| {
            let ports = Arc::clone(&resuming);
            async move {
                ports.tunnels.get(request.tunnel_id)?.attach(
                    &context,
                    subscription,
                    Some(request.received_offset),
                )
            }
            .boxed()
        },
    )?;
    let writing = Arc::clone(ports);
    registry.register::<PreviewPortTunnelWrite, _>(move |request, context| {
        let ports = Arc::clone(&writing);
        async move {
            ports
                .tunnels
                .get(request.tunnel_id)?
                .write(&context, request)
                .await
        }
        .boxed()
    })?;
    let closing = Arc::clone(ports);
    registry.register::<PreviewPortTunnelClose, _>(move |request, context| {
        let ports = Arc::clone(&closing);
        async move {
            ports.tunnels.get(request.tunnel_id)?.close(&context)?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}

fn connect_error(error: SharedPortConnectError) -> HandlerError {
    match error {
        SharedPortConnectError::NotShared { port } => port_not_shared(port).into(),
        SharedPortConnectError::Unreachable { .. }
        | SharedPortConnectError::Listener(_)
        | SharedPortConnectError::TimedOut => DomainError::new(
            "Couldn't connect to the shared port",
            RefusalCode::PreviewPortUnreachable,
        )
        .with_source(error)
        .into(),
    }
}

fn closed() -> HandlerError {
    DomainError::new(
        "The shared port connection is closed",
        RefusalCode::PreviewPortTunnelClosed,
    )
    .into()
}

fn invalid_offset() -> HandlerError {
    DomainError::new(
        "The shared port couldn't continue from that position",
        RefusalCode::PreviewPortTunnelOffsetInvalid,
    )
    .into()
}
