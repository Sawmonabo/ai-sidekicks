//! A listening machine multiplexes authenticated devices. A desktop reaching another
//! machine carries a single channel without routing headers. Both sockets follow the
//! same deadlines, keepalives and network changes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::zone::MachineZone;
use sidekicks_contracts::relay::forwarding::{
    self, Body, Envelope, EnvelopeError, IDLE_SECONDS, Route, SILENCE_SECONDS,
};
use sidekicks_contracts::relay::negotiation::RELAY_NETWORK_PONG_SECONDS;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::NetworkReading;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;

use self::gateway::{Outgoing, Pending};
use self::routes::Routes;
use self::socket::Socket;
use super::channel::{ChannelError, Peer};
use super::lifecycle::remote_off;
use super::shared_ports::SharedPorts;
use crate::hosted_account::{HostedSignIn, RemoteGrant};

pub(crate) mod client;
mod cut_over;
mod devices;
mod gateway;
mod routes;
mod socket;

pub(super) use self::client::Destination;
pub(crate) use self::devices::RelayDevices;
pub(super) use self::gateway::{Connections, Leg};

const SILENCE: Duration = Duration::from_secs(SILENCE_SECONDS);
const IDLE: Duration = Duration::from_secs(IDLE_SECONDS);
const NETWORK_PONG_WAIT: Duration = Duration::from_secs(RELAY_NETWORK_PONG_SECONDS);

type Peers = watch::Receiver<Arc<HashMap<PeerId, Peer>>>;

/// An approved socket to open. Only the listener uses its own machine as the target.
#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    Listener {
        ports: &'a Arc<SharedPorts>,
        web_zone: &'a watch::Sender<Option<Arc<MachineZone>>>,
        legs: &'a mpsc::Sender<Leg>,
        connected: &'a watch::Sender<u64>,
    },
    Machine(&'a Destination),
}

impl Target<'_> {
    pub(super) fn generation(self) -> u64 {
        match self {
            Self::Listener { connected, .. } => *connected.borrow(),
            Self::Machine(destination) => destination.generation(),
        }
    }
}

/// Only a displaced connection requires an explicit local reconnect.
pub(super) enum Disconnect {
    /// Return to the normal retry policy after a lost connection.
    Retry,
    /// The socket did not answer a path check, or the machine moved to another object.
    Redial,
    /// The relay accepted a newer socket for the same registration.
    Displaced,
}

enum End {
    Lost,
    Redial,
    Displaced,
    PermissionChanged,
    Incompatible,
}

enum Channels {
    Listener(Routes),
    Machine(Box<client::Connection>),
}

struct Relay {
    socket: Socket,
    channels: Channels,
    writes: mpsc::Receiver<Outgoing>,
    pending: Pending,
    last_in: Instant,
    last_out: Instant,
    last_ping: Instant,
    network_ping: u64,
    pong_by: Option<Instant>,
}

#[derive(Debug, thiserror::Error)]
enum RelayError {
    #[error("the relay endpoint does not belong to the account issuer")]
    Endpoint,
    #[error("the relay endpoint is invalid")]
    Url(#[from] url::ParseError),
    #[error("the upgrade protocol could not be encoded")]
    Header(#[from] tungstenite::http::header::InvalidHeaderValue),
    #[error("the relay could not be reached")]
    Connect(#[from] std::io::Error),
    #[error("the relay connection ended")]
    Socket(#[from] tungstenite::Error),
    #[error("unexpected message on the relay connection")]
    Protocol,
    #[error("the relay credential expired")]
    Expired,
    #[error("the relay did not respond in time")]
    TimedOut(#[from] tokio::time::error::Elapsed),
    #[error("a relay input closed")]
    Closed(#[from] watch::error::RecvError),
    #[error(transparent)]
    Envelope(#[from] EnvelopeError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
}

/// Dial once for the current registration. Refuse stale grants, untrusted endpoints and failed
/// upgrades. A permission-change close prompts a signed read before reporting a turn-off.
pub(super) async fn connect(
    account: &Arc<HostedSignIn>,
    grant: &RemoteGrant,
    network: watch::Receiver<NetworkReading>,
    target: Target<'_>,
    stop: CancellationToken,
) -> Result<Disconnect, HandlerError> {
    let run = async {
        let machine = match target {
            Target::Listener { .. } => &grant.identity.machine_id,
            Target::Machine(destination) => destination.machine_id()?,
        };
        let requested = Instant::now();
        let answer = account.negotiate(grant, machine).await?;
        let tls = account.relay_tls(grant).await?;
        let socket = socket::dial(
            &grant.identity.account.expected_relay_origin,
            &answer,
            tls,
            requested,
            target,
        )
        .await
        .map_err(handler_error)?;
        let stun = answer.stun_address.as_str().to_owned();
        // A forwarding object cannot pass TLS through. Never accept a zone
        // belonging to another issuer or machine, even from the signed-in service.
        let web_port_zone = answer
            .web_port_zone
            .as_ref()
            .filter(|_| answer.forwarding_object.is_none())
            .and_then(|name| {
                let issuer =
                    url::Url::parse(grant.identity.account.expected_relay_origin.as_str()).ok()?;
                MachineZone::new(machine, issuer.domain()?)
                    .filter(|zone| zone.name() == name.as_str())
            });
        drop(answer);
        let (writes, pending) = mpsc::channel(1);
        let end = match target {
            Target::Listener {
                ports,
                web_zone,
                legs,
                connected,
            } => {
                let routes = Routes::new(
                    account,
                    grant,
                    legs.clone(),
                    writes,
                    stun,
                    web_port_zone.as_ref().map(|_| Arc::clone(ports)),
                );
                web_zone.send_replace(web_port_zone.map(Arc::new));
                connected.send_modify(|count| *count = count.wrapping_add(1));
                let result = Relay::new(socket, Channels::Listener(routes), pending)
                    .run(network)
                    .await;
                web_zone.send_replace(None);
                result
            }
            Target::Machine(destination) => {
                destination
                    .open(account.identity(), socket, network, writes, pending, stun)
                    .await
            }
        };
        match end.map_err(handler_error)? {
            End::Lost => Ok(Disconnect::Retry),
            End::Redial => Ok(Disconnect::Redial),
            End::Displaced => Ok(Disconnect::Displaced),
            End::Incompatible => Err(DomainError::new(
                "These computers don't support the same connection profile",
                RefusalCode::ChannelNoCommonProfile,
            )
            .into()),
            // Negotiation checks both grants again. A remote permission change
            // must never turn this computer's switch off.
            End::PermissionChanged if matches!(target, Target::Machine(_)) => {
                Ok(Disconnect::Redial)
            }
            End::PermissionChanged => {
                if account.read_permission(grant).await? {
                    Ok(Disconnect::Retry)
                } else {
                    Err(remote_off().into())
                }
            }
        }
    };
    tokio::select! {
        biased;
        () = grant.stop.cancelled() => Err(HandlerError::Canceled),
        () = stop.cancelled() => Err(HandlerError::Canceled),
        result = run => result,
    }
}

impl Relay {
    fn new(socket: Socket, channels: Channels, writes: mpsc::Receiver<Outgoing>) -> Self {
        let now = Instant::now();
        Self {
            socket,
            channels,
            writes,
            pending: None,
            last_in: now,
            last_out: now,
            last_ping: now,
            network_ping: 0,
            pong_by: None,
        }
    }

    async fn run(
        mut self,
        mut network: watch::Receiver<NetworkReading>,
    ) -> Result<End, RelayError> {
        loop {
            let expires = self
                .pong_by
                .map_or(self.last_in + SILENCE, |at| at.min(self.last_in + SILENCE));
            if Instant::now() >= expires {
                return Ok(self.expired());
            }
            let next_ping = self.last_in.min(self.last_out).max(self.last_ping) + IDLE;
            let next = match &self.channels {
                Channels::Listener(routes) => {
                    routes.next_deadline().map(|(at, route)| (at, Some(route)))
                }
                Channels::Machine(link) => Some((link.channel.deadline(), None)),
            };
            let writable = match &self.channels {
                Channels::Listener(_) => true,
                Channels::Machine(link) => link.channel.writable(),
            };
            let deadline = next.map_or(next_ping, |(at, _)| at.min(next_ping));
            // Bound every write and handoff, not just the read. The peer trust watch also
            // cancels each affected gateway directly while the socket is backpressured.
            let event = async {
                tokio::select! {
                    result = self.channels.revoked() => {
                        for route in result? {
                            self.forward(Some(route), Body::Close(None)).await?;
                        }
                    }
                    result = network.changed() => {
                        result?;
                        // Only a matching protocol pong confirms the changed path. Other
                        // traffic, including the idle text pair, cannot extend this wait.
                        self.network_ping = self.network_ping.wrapping_add(1);
                        let until = Instant::now() + NETWORK_PONG_WAIT;
                        self.pong_by = Some(until);
                        let payload = self.network_ping.to_be_bytes().to_vec();
                        let message = Message::Ping(payload.into());
                        if !matches!(timeout_at(until, self.send(message)).await, Ok(Ok(()))) {
                            return Ok(Some(End::Redial));
                        }
                    }
                    () = sleep_until(deadline) => {
                        if let Some((at, route)) = next && at <= next_ping {
                            let due = match (&mut self.channels, route) {
                                (Channels::Listener(routes), Some(route)) => {
                                    routes.on_deadline(route).await
                                }
                                (Channels::Machine(link), None) => {
                                    link.channel.on_deadline().await?.map(Body::Data)
                                }
                                _ => return Err(RelayError::Protocol),
                            };
                            if let Some(body) = due {
                                self.forward(route, body).await?;
                            }
                        } else {
                            self.ping().await?;
                        }
                    }
                    () = async {
                        if let Some(delivery) = &mut self.pending {
                            delivery.await;
                        }
                    }, if self.pending.is_some() => self.pending = None,
                    incoming = self.socket.next(), if self.pending.is_none() => {
                        let Some(message) = incoming else { return Ok(Some(End::Lost)) };
                        self.last_in = Instant::now();
                        return self.receive(message?).await;
                    }
                    Some(write) = self.writes.recv(), if writable => self.write(write).await?,
                }
                Ok(None)
            };
            match timeout_at(expires, event).await {
                Ok(result) => {
                    if let Some(end) = result? {
                        return Ok(end);
                    }
                }
                Err(_) => return Ok(self.expired()),
            }
        }
    }

    fn expired(&self) -> End {
        if self.pong_by.is_some() {
            End::Redial
        } else {
            End::Lost
        }
    }

    async fn receive(&mut self, message: Message) -> Result<Option<End>, RelayError> {
        match message {
            Message::Binary(bytes) => {
                let (route, answer) = match &mut self.channels {
                    Channels::Listener(routes) => {
                        let envelope = Envelope::decode(bytes)?;
                        (
                            Some(envelope.route),
                            routes.receive(envelope, &mut self.pending).await,
                        )
                    }
                    Channels::Machine(link) => (
                        None,
                        link.receive(bytes, &mut self.pending)
                            .await?
                            .map(Body::Data),
                    ),
                };
                if let Some(body) = answer {
                    self.forward(route, body).await?;
                }
            }
            Message::Text(text) if text.as_str() == forwarding::PONG => {}
            Message::Text(text) if text.as_str() == forwarding::PING => {
                self.send(Message::text(forwarding::PONG)).await?;
            }
            Message::Ping(_) => self.socket.flush().await?,
            Message::Pong(payload) => {
                if payload.as_ref() == self.network_ping.to_be_bytes() {
                    self.pong_by = None;
                }
            }
            Message::Close(frame) => {
                if matches!(&self.channels, Channels::Machine(_))
                    && frame.as_ref().is_some_and(|frame| {
                        u16::from(frame.code) == forwarding::CHANNEL_REFUSED
                            && frame.reason.as_str() == RefusalCode::ChannelNoCommonProfile.as_str()
                    })
                {
                    return Ok(Some(End::Incompatible));
                }
                let end = match frame.map(|frame| u16::from(frame.code)) {
                    Some(forwarding::DISPLACED) => End::Displaced,
                    Some(forwarding::MOVED) => End::Redial,
                    Some(forwarding::PERMISSION_CHANGED) => End::PermissionChanged,
                    _ => End::Lost,
                };
                return Ok(Some(end));
            }
            Message::Text(_) | Message::Frame(_) => return Err(RelayError::Protocol),
        }
        Ok(None)
    }

    async fn write(&mut self, write: Outgoing) -> Result<(), RelayError> {
        match write {
            Outgoing::Web { route, bytes } => {
                if let Channels::Listener(routes) = &mut self.channels
                    && let Some(body) = routes.web_reply(route, bytes)
                {
                    self.forward(Some(route), body).await?;
                }
            }
            Outgoing::Closed(None) => return Err(RelayError::Protocol),
            Outgoing::Closed(Some(route)) => {
                if let Channels::Listener(routes) = &mut self.channels
                    && let Some(close) = routes.close(route, None)
                {
                    self.forward(Some(route), close).await?;
                }
            }
            Outgoing::Write { route, frame, sent } => {
                let body = match (&mut self.channels, route) {
                    (Channels::Listener(routes), Some(route)) => routes.send(route, frame),
                    (Channels::Machine(link), None) => Some(Body::Data(link.channel.send(frame)?)),
                    _ => return Err(RelayError::Protocol),
                };
                if let Some(body) = body {
                    let accepted = matches!(body, Body::Data(_));
                    self.forward(route, body).await?;
                    if accepted {
                        let _disconnected = sent.send(());
                    }
                }
            }
        }
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), RelayError> {
        self.send(Message::text(forwarding::PING)).await?;
        self.last_ping = self.last_out;
        Ok(())
    }

    async fn forward(&mut self, route: Option<Route>, body: Body) -> Result<(), RelayError> {
        let bytes = match (route, body) {
            (Some(route), body) => Envelope { route, body }.encode()?,
            (None, Body::Data(bytes)) => bytes,
            _ => return Err(RelayError::Protocol),
        };
        self.send(Message::Binary(bytes)).await?;
        if let (Channels::Listener(routes), Some(route)) = (&self.channels, route) {
            routes.sent(route);
        }
        Ok(())
    }

    async fn send(&mut self, message: Message) -> Result<(), RelayError> {
        self.socket.send(message).await?;
        self.last_out = Instant::now();
        Ok(())
    }
}

impl Channels {
    async fn revoked(&mut self) -> Result<Vec<Route>, RelayError> {
        match self {
            Self::Listener(routes) => {
                routes.changed().await?;
                Ok(routes.revoked())
            }
            // The client tracks its peer through negotiation, backoff and every dial.
            Self::Machine(_) => std::future::pending().await,
        }
    }
}

fn handler_error(error: RelayError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
