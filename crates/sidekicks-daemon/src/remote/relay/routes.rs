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

use super::Peers;
use super::devices::{Connection, RelayDevices};
use super::gateway::{Input, Leg, Outgoing, Pending};
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::remote::channel::{Channel, ChannelFrame, Peer, Received};
use crate::remote::shared_ports::SharedPorts;

mod web;

pub(super) struct Routes {
    links: HashMap<Route, Link>,
    web: HashMap<Route, web::Stream>,
    ports: Option<Arc<SharedPorts>>,
    local: PeerId,
    identity: Arc<MachineIdentity>,
    legs: mpsc::Sender<Leg>,
    writes: mpsc::Sender<Outgoing>,
    stun: String,
    devices: Arc<RelayDevices>,
    peers: Peers,
}

struct Link {
    peer: Peer,
    channel: Channel,
    input: Option<Input>,
    connection: Connection,
}

impl Routes {
    pub(super) fn new(
        account: &HostedSignIn,
        grant: &RemoteGrant,
        legs: mpsc::Sender<Leg>,
        writes: mpsc::Sender<Outgoing>,
        stun: String,
        ports: Option<Arc<SharedPorts>>,
    ) -> Self {
        let peers = grant.peers();
        grant.relay_devices.retain(&peers.borrow());
        Self {
            links: HashMap::new(),
            web: HashMap::new(),
            ports,
            local: PeerId::Machine {
                machine_id: grant.identity.machine_id.clone(),
            },
            identity: account.identity(),
            legs,
            writes,
            stun,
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
            .map(|(route, link)| (link.channel.deadline(), *route))
            .min_by_key(|(at, _)| *at)
    }

    pub(super) async fn on_deadline(&mut self, route: Route) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        match link.channel.on_deadline().await {
            Ok(bytes) => bytes.map(Body::Data),
            Err(error) => self.close(route, error.refusal()),
        }
    }

    pub(super) async fn receive(
        &mut self,
        envelope: Envelope,
        pending: &mut Pending,
    ) -> Option<Body> {
        let route = envelope.route;
        match envelope.body {
            Body::Open(_) | Body::PortOpen(_)
                if self.links.contains_key(&route) || self.web.contains_key(&route) =>
            {
                self.links.remove(&route);
                self.web.remove(&route);
                Some(Body::Close(None))
            }
            Body::Open(peer) => self.open(route, peer),
            Body::PortOpen(port) => self.open_web(route, port),
            Body::Close(_) => {
                self.links.remove(&route);
                self.web.remove(&route);
                None
            }
            Body::Data(message) => {
                if let Some(stream) = self.web.get(&route) {
                    if !stream.deliver(message) {
                        self.web.remove(&route);
                        return Some(Body::Close(None));
                    }
                    return None;
                }
                self.data(route, message, pending).await
            }
        }
    }

    pub(super) fn sent(&self, route: Route) {
        if let Some(link) = self.links.get(&route) {
            link.connection.activity().sent();
        }
    }

    pub(super) fn send(&mut self, route: Route, frame: ChannelFrame) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        match link.channel.send(frame) {
            Ok(bytes) => Some(Body::Data(bytes)),
            Err(error) => self.close(route, error.refusal()),
        }
    }

    pub(super) fn close(&mut self, route: Route, code: Option<RefusalCode>) -> Option<Body> {
        self.links.remove(&route).map(|_| Body::Close(code))
    }

    fn open(&mut self, route: Route, id: PeerId) -> Option<Body> {
        let peers = self.peers.borrow();
        let peer = peers.get(&id).cloned();
        let Some(peer) = peer.filter(|peer| peer.id() != &self.local) else {
            return Some(Body::Close(None));
        };
        // Retire this relay leg. A working direct connection survives until
        // the replacement has authenticated and starts a new lane exchange.
        self.links.retain(|_, link| link.peer.id() != &id);
        self.devices.retain(&peers);
        let connection = self.devices.open(&peer);
        self.links.insert(
            route,
            Link {
                channel: Channel::listen(Arc::clone(&self.identity), peer.clone()),
                peer,
                input: None,
                connection,
            },
        );
        None
    }

    async fn data(&mut self, route: Route, message: Bytes, pending: &mut Pending) -> Option<Body> {
        let link = self.links.get_mut(&route)?;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        link.connection.activity().received();
        let outcome = link.channel.receive(&message).await;
        if !link.peer.authorized(&self.peers.borrow()) {
            return self.close(route, None);
        }
        match outcome {
            Ok(Received::Send(bytes)) => Some(Body::Data(bytes)),
            Ok(Received::Ready { reply }) => {
                if link.input.is_none() {
                    let peer = link.channel.authenticated()?;
                    let Some(input) = Input::attach(
                        peer,
                        self.writes.clone(),
                        Some(route),
                        Some(link.connection.activity()),
                        self.stun.clone(),
                        &self.legs,
                    )
                    .await
                    else {
                        return self.close(route, None);
                    };
                    link.input = Some(input);
                }
                reply.map(Body::Data)
            }
            Ok(Received::Message(frame)) => {
                if link
                    .input
                    .as_ref()
                    .is_some_and(|input| input.deliver(frame, pending))
                {
                    return None;
                }
                self.close(route, None)
            }
            Err(error) => {
                link.connection.activity().refused();
                self.close(route, error.refusal())
            }
        }
    }
}
