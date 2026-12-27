//! One outbound WebSocket of the registered machine. The lifecycle owner decides whether to
//! dial again. Each admitted device has its own Noise state and gateway on this connection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::relay::forwarding::{
    self, Body, Envelope, EnvelopeError, IDLE_SECONDS, Route, SILENCE_SECONDS,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::NetworkReading;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;

use self::gateway::Outgoing;
use self::routes::Routes;
use self::socket::Socket;
use super::channel::{ChannelFrame, Peer};
use super::lifecycle::remote_off;
use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::ipc::local_gateway::GatewayServices;

mod devices;
mod gateway;
mod routes;
mod socket;

pub(crate) use self::devices::RelayDevices;

const SILENCE: Duration = Duration::from_secs(SILENCE_SECONDS);
const IDLE: Duration = Duration::from_secs(IDLE_SECONDS);
const NETWORK_PONG_WAIT: Duration = Duration::from_secs(5);

type Peers = watch::Receiver<Arc<HashMap<PeerId, Peer>>>;

/// Only a displaced connection requires an explicit local reconnect.
pub(crate) enum Disconnect {
    /// Return to the normal retry policy after a lost connection.
    Retry,
    /// The network changed and the socket did not answer. Redial immediately.
    NetworkChanged,
    /// The relay accepted a newer socket for the same registration.
    Displaced,
}

enum End {
    Lost,
    NetworkChanged,
    Displaced,
    PermissionChanged,
}

struct Relay {
    socket: Socket,
    routes: Routes,
    writes: mpsc::Receiver<Outgoing>,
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
}

/// Dial once for the current registration. Refuse stale grants, untrusted endpoints and failed
/// upgrades. A permission-change close prompts a signed read before reporting a turn-off.
pub(crate) async fn connect(
    account: &Arc<HostedSignIn>,
    grant: &RemoteGrant,
    network: watch::Receiver<NetworkReading>,
    connected: &watch::Sender<u64>,
    services: Arc<GatewayServices>,
    stop: CancellationToken,
) -> Result<Disconnect, HandlerError> {
    let run = async {
        let requested = Instant::now();
        let answer = account.negotiate(grant).await?;
        let tls = account.relay_tls(grant).await?;
        let socket = socket::dial(
            &grant.identity.account.expected_relay_origin,
            &answer,
            tls,
            requested,
        )
        .await
        .map_err(handler_error)?;
        drop(answer);
        let (writes, pending) = mpsc::channel(1);
        let routes = Routes::new(account, grant, services, writes, stop.clone());
        let now = Instant::now();
        let relay = Relay {
            socket,
            routes,
            writes: pending,
            last_in: now,
            last_out: now,
            last_ping: now,
            network_ping: 0,
            pong_by: None,
        };
        connected.send_modify(|count| *count = count.wrapping_add(1));
        match relay.run(network).await.map_err(handler_error)? {
            End::Lost => Ok(Disconnect::Retry),
            End::NetworkChanged => Ok(Disconnect::NetworkChanged),
            End::Displaced => Ok(Disconnect::Displaced),
            End::PermissionChanged => {
                if account.read_permission(grant).await? {
                    Ok(Disconnect::Retry)
                } else {
                    Err(remote_off())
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
            let next = self.routes.next_deadline();
            let deadline = next.map_or(next_ping, |(at, _)| at.min(next_ping));
            // Bound every write and handoff, not just the read. The peer trust watch also
            // cancels each affected gateway directly while the socket is backpressured.
            let event = async {
                tokio::select! {
                    result = self.routes.changed() => {
                        result?;
                        for route in self.routes.revoked() {
                            self.forward(route, Body::Close(None)).await?;
                        }
                    }
                    result = network.changed() => {
                        result?;
                        // Only a matching protocol pong confirms the changed path. Other
                        // traffic, including the idle text pair, cannot extend this wait.
                        self.network_ping = self.network_ping.wrapping_add(1);
                        let until = Instant::now() + NETWORK_PONG_WAIT;
                        self.pong_by = Some(until);
                        let message = Message::Ping(self.network_ping.to_be_bytes().to_vec().into());
                        if !matches!(timeout_at(until, self.send(message)).await, Ok(Ok(()))) {
                            return Ok(Some(End::NetworkChanged));
                        }
                    }
                    () = sleep_until(deadline) => {
                        if let Some((at, route)) = next && at <= next_ping {
                            if let Some(body) = self.routes.on_deadline(route).await {
                                self.forward(route, body).await?;
                            }
                        } else {
                            self.ping().await?;
                        }
                    }
                    incoming = self.socket.next() => {
                        let Some(message) = incoming else { return Ok(Some(End::Lost)) };
                        self.last_in = Instant::now();
                        return self.receive(message?).await;
                    }
                    Some(write) = self.writes.recv() => self.write(write).await?,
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
            End::NetworkChanged
        } else {
            End::Lost
        }
    }

    async fn receive(&mut self, message: Message) -> Result<Option<End>, RelayError> {
        match message {
            Message::Binary(bytes) => {
                let envelope = Envelope::decode(bytes)?;
                let route = envelope.route;
                if let Some(body) = self.routes.receive(envelope).await {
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
                let end = match frame.map(|frame| u16::from(frame.code)) {
                    Some(forwarding::DISPLACED) => End::Displaced,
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
            Outgoing::Closed(route) => {
                if let Some(close) = self.routes.close(route, None) {
                    self.forward(route, close).await?;
                }
            }
            Outgoing::Write { route, frame, sent } => {
                if let Some(body) = self.routes.send(route, ChannelFrame::Lane(frame)) {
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

    async fn forward(&mut self, route: Route, body: Body) -> Result<(), RelayError> {
        let bytes = Envelope { route, body }.encode()?;
        self.send(Message::Binary(bytes)).await?;
        self.routes.sent(route);
        Ok(())
    }

    async fn send(&mut self, message: Message) -> Result<(), RelayError> {
        self.socket.send(message).await?;
        self.last_out = Instant::now();
        Ok(())
    }
}

fn handler_error(error: RelayError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
