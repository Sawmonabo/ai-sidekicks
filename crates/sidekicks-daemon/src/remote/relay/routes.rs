//! Bind an admitted socket incarnation to exactly one trusted peer. A stale writer or close
//! cannot affect a replacement socket under the same device or machine id.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::relay::forwarding::{Body, Envelope, Route};
use sidekicks_store::machine::identity_key::MachineIdentity;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::devices::{Connection, RelayDevices};
use super::gateway::{Gateway, Outgoing};
use super::{Peers, SILENCE};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::ipc::local_gateway::GatewayServices;
use crate::remote::channel::{Channel, ChannelError, ChannelFrame, Peer, Received};

pub(super) struct Routes {
    links: HashMap<Route, Link>,
    local: PeerId,
    identity: Arc<MachineIdentity>,
    services: Arc<GatewayServices>,
    writes: mpsc::Sender<Outgoing>,
    stop: CancellationToken,
    devices: Arc<RelayDevices>,
    peers: Peers,
}

struct Link {
    peer: Peer,
    awaiting_offer_until: Instant,
    channel: Option<Channel>,
    gateway: Option<Gateway>,
    connection: Connection,
}

impl Routes {
    pub(super) fn new(
        account: &HostedSignIn,
        grant: &RemoteGrant,
        services: Arc<GatewayServices>,
        writes: mpsc::Sender<Outgoing>,
        stop: CancellationToken,
    ) -> Self {
        let peers = grant.peers();
        grant.relay_devices.retain(&peers.borrow());
        Self {
            links: HashMap::new(),
            local: PeerId::Machine {
                machine_id: grant.identity.machine_id.clone(),
            },
            identity: account.identity(),
            services,
            writes,
            stop,
            devices: Arc::clone(&grant.relay_devices),
            peers,
        }
    }

    pub(super) async fn changed(&mut self) -> Result<(), tokio::sync::watch::error::RecvError> {
        self.peers.changed().await
    }

    pub(super) fn revoked(&mut self) -> Vec<Route> {
        let peers = self.peers.borrow_and_update();
        let mut closed = Vec::new();
        self.links.retain(|route, link| {
            if link.peer.authorized(&peers) {
                return true;
            }
            closed.push(*route);
            false
        });
        self.devices.retain(&peers);
        closed
    }

    pub(super) fn next_deadline(&self) -> Option<(Instant, Route)> {
        self.links
            .iter()
            .map(|(route, link)| {
                let at = link
                    .channel
                    .as_ref()
                    .map_or(link.awaiting_offer_until, Channel::deadline);
                (at, *route)
            })
            .min_by_key(|(at, _)| *at)
    }

    pub(super) async fn on_deadline(&mut self, route: Route) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        let Some(channel) = &mut link.channel else {
            return self.close(route, None);
        };
        match channel.on_deadline().await {
            Ok(bytes) => bytes.map(Body::Data),
            Err(error) => self.close(route, error.refusal()),
        }
    }

    pub(super) async fn receive(&mut self, envelope: Envelope) -> Option<Body> {
        let route = envelope.route;
        match envelope.body {
            Body::Open(peer) => self.open(route, peer),
            Body::Close(_) => {
                self.links.remove(&route);
                None
            }
            Body::Data(message) => self.data(route, message).await,
        }
    }

    pub(super) fn sent(&self, route: Route) {
        if let Some(link) = self.links.get(&route) {
            link.connection.sent();
        }
    }

    pub(super) fn send(&mut self, route: Route, frame: ChannelFrame) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        let channel = link.channel.as_mut()?;
        match channel.send(frame) {
            Ok(bytes) => Some(Body::Data(bytes)),
            Err(error) => self.close(route, error.refusal()),
        }
    }

    pub(super) fn close(&mut self, route: Route, code: Option<RefusalCode>) -> Option<Body> {
        self.links.remove(&route).map(|_| Body::Close(code))
    }

    fn open(&mut self, route: Route, id: PeerId) -> Option<Body> {
        if self.links.contains_key(&route) {
            return self.close(route, None);
        }
        let peers = self.peers.borrow();
        let peer = peers.get(&id).cloned();
        let Some(peer) = peer.filter(|peer| peer.id() != &self.local) else {
            return Some(Body::Close(None));
        };
        // Displacement closes the old receiver and cancels its in-flight work before the new
        // channel can even start its handshake.
        self.links.retain(|_, link| link.peer.id() != &id);
        self.devices.retain(&peers);
        let connection = self.devices.open(&peer);
        self.links.insert(
            route,
            Link {
                peer,
                awaiting_offer_until: Instant::now() + SILENCE,
                channel: None,
                gateway: None,
                connection,
            },
        );
        None
    }

    async fn data(&mut self, route: Route, message: Bytes) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        link.connection.received();
        let outcome = link.read(&self.identity, &message).await;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        match outcome {
            Ok(Received::Send(bytes)) => Some(Body::Data(bytes)),
            Ok(Received::Ready { reply }) => {
                if link.gateway.is_none() {
                    let peer = link.channel.as_ref()?.authenticated()?;
                    link.gateway = Some(Gateway::start(
                        route,
                        peer.clone(),
                        self.peers.clone(),
                        self.writes.clone(),
                        Arc::clone(&self.services),
                        self.stop.child_token(),
                    ));
                    link.connection.established();
                }
                reply.map(Body::Data)
            }
            Ok(Received::Message(ChannelFrame::Lane(frame))) => {
                if let Some(gateway) = &mut link.gateway
                    && gateway.receive(frame).await
                {
                    return None;
                }
                self.close(route, None)
            }
            // No direct generation has completed its handshake on this connection.
            Ok(Received::Message(ChannelFrame::CutOver)) => {
                link.connection.refused();
                self.close(route, None)
            }
            Err(error) => {
                link.connection.refused();
                self.close(route, error.refusal())
            }
        }
    }
}

impl Link {
    async fn read(
        &mut self,
        identity: &Arc<MachineIdentity>,
        message: &[u8],
    ) -> Result<Received, ChannelError> {
        if let Some(channel) = &mut self.channel {
            return channel.receive(message).await;
        }
        if Instant::now() >= self.awaiting_offer_until {
            return Err(ChannelError::Expired);
        }
        let (channel, reply) = Channel::answer(Arc::clone(identity), self.peer.clone(), message)?;
        self.channel = Some(channel);
        Ok(Received::Send(reply))
    }
}
