//! One device connection to a verified machine. The client survives a socket loss,
//! never a change of grant, destination or key. Only the authenticated channel
//! supplies the endpoint that may receive held calls.

use std::sync::Arc;

use bytes::Bytes;
use futures::SinkExt as _;
use futures::channel::mpsc;
use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_client::error::LinkFault;
use sidekicks_client::transport::json_rpc::{ChannelEndpoint, JsonRpcClient};
use sidekicks_client::transport::link::Link;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::Frame;
use sidekicks_contracts::jsonrpc::negotiation::ConnectionInitializeResponse;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::forwarding::Body;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::NetworkReading;
use sidekicks_store::machine::identity_key::MachineIdentity;
use tokio::sync::{mpsc as socket, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_util::sync::CancellationToken;

use super::gateway::{self, Outgoing};
use super::{Channels, End, Relay, RelayError, Socket};
use crate::remote::channel::{Channel, ChannelError, ChannelFrame, Peer, Received};

/// A desktop consumer holds this computer's one client until its last view closes.
pub(crate) struct RemoteClient {
    /// Calls made while reconnecting use the client's bounded replay rules.
    pub(crate) rpc: JsonRpcClient,
    /// Each successful initialization, including incompatible read-only connections.
    pub(crate) status: watch::Receiver<ConnectionStatus>,
    end: CancellationToken,
}

/// A new generation means subscriptions must reopen at their last applied cursor.
#[derive(Clone)]
pub(crate) struct ConnectionStatus {
    /// Counts completed initializations, even across rapid disconnects.
    pub(crate) generation: u64,
    /// Connection state for the current generation.
    pub(crate) state: State,
}

/// Only an established connection can serve requests. A refusal ends the selection.
#[derive(Clone)]
pub(crate) enum State {
    /// Attempting to connect, with an upper bound on holding unsent calls.
    Connecting(Instant),
    /// The negotiated version and permissions.
    Connected(ConnectionInitializeResponse),
    /// A terminal refusal for this machine.
    Refused(RefusalCode),
}

/// Owned by the grant's active connection set, independently of consumer handles.
pub(in crate::remote) struct Destination {
    pub(in crate::remote) peer: Peer,
    rpc: JsonRpcClient,
    status: watch::Sender<ConnectionStatus>,
    end: CancellationToken,
}

/// The client side of a single relay socket. The first successful handshake
/// starts one link. A scheduled rekey keeps the same link and subscriptions.
pub(super) struct Connection {
    pub(super) channel: Channel,
    initialized: Option<oneshot::Sender<ChannelEndpoint>>,
    incoming: mpsc::Sender<Result<Frame, FramingError>>,
}

struct OpenLink<'a> {
    link: Link,
    status: &'a watch::Sender<ConnectionStatus>,
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.end.cancel();
    }
}

impl Drop for Destination {
    fn drop(&mut self) {
        self.rpc.abandon(LinkFault::Closed);
    }
}

impl Drop for OpenLink<'_> {
    fn drop(&mut self) {
        self.link.close(LinkFault::Closed);
        self.status.send_modify(|status| {
            status.state = State::Connecting(Instant::now());
        });
    }
}

impl Destination {
    pub(in crate::remote) fn new(peer: Peer) -> (Self, Arc<RemoteClient>) {
        let (status, reading) = watch::channel(ConnectionStatus {
            generation: 0,
            state: State::Connecting(Instant::now()),
        });
        let rpc = JsonRpcClient::new();
        let end = CancellationToken::new();
        let handle = Arc::new(RemoteClient {
            rpc: rpc.clone(),
            status: reading,
            end: end.clone(),
        });
        (
            Self {
                peer,
                rpc,
                status,
                end,
            },
            handle,
        )
    }

    pub(super) fn machine_id(&self) -> Result<&MachineId, HandlerError> {
        match self.peer.id() {
            PeerId::Machine { machine_id } => Ok(machine_id),
            PeerId::Device { .. } => Err(HandlerError::Internal(Box::new(
                ChannelError::InvalidTarget,
            ))),
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.status.borrow().generation
    }

    pub(in crate::remote) fn refused(&self, reason: RefusalCode) {
        self.status
            .send_modify(|status| status.state = State::Refused(reason));
    }

    // Never carry held calls beyond the client's reopen window. Continue
    // trying to reach the destination while a local view still requests it.
    pub(in crate::remote) async fn until_released(&self) {
        let mut state = self.status.subscribe();
        loop {
            let deadline = match &state.borrow_and_update().state {
                State::Connecting(at) => Some(*at + LINK_REOPEN_WINDOW),
                State::Connected(_) | State::Refused(_) => None,
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    biased;
                    () = self.end.cancelled() => return,
                    _ = state.changed() => continue,
                    () = sleep_until(deadline) => self.rpc.abandon(LinkFault::Silent),
                }
            }
            tokio::select! {
                () = self.end.cancelled() => return,
                _ = state.changed() => {}
            }
        }
    }

    pub(super) async fn open(
        &self,
        identity: Arc<MachineIdentity>,
        socket: Socket,
        network: watch::Receiver<NetworkReading>,
        writes: socket::Sender<Outgoing>,
        pending: socket::Receiver<Outgoing>,
    ) -> Result<End, RelayError> {
        let (channel, offer) = Channel::offer(identity, self.peer.clone())?;
        let (incoming, frames) = mpsc::channel(0);
        let (opened, endpoint) = oneshot::channel();
        let deadline = channel.deadline();
        let connection = Connection {
            channel,
            initialized: Some(opened),
            incoming,
        };
        let mut relay = Relay::new(socket, Channels::Machine(Box::new(connection)), pending);
        timeout_at(deadline, relay.forward(None, Body::Data(offer))).await??;
        let client = async {
            let endpoint = endpoint.await.map_err(|_| RelayError::Protocol)?;
            let (initialized, link) = self
                .rpc
                .open_channel(&endpoint, frames, gateway::writer(None, writes))
                .await
                .map_err(|_| RelayError::Protocol)?;
            let link = OpenLink {
                link,
                status: &self.status,
            };
            self.status.send_modify(|status| {
                status.generation = status.generation.wrapping_add(1);
                status.state = State::Connected(initialized);
            });
            link.link.ended().await;
            Ok(End::Lost)
        };
        tokio::select! {
            biased;
            result = relay.run(network) => result,
            result = client => result,
        }
    }
}

impl Connection {
    pub(super) async fn receive(&mut self, bytes: Bytes) -> Result<Option<Bytes>, RelayError> {
        match self.channel.receive(&bytes).await? {
            Received::Send(bytes) => Ok(Some(bytes)),
            Received::Ready { reply } => {
                if let Some(opened) = self.initialized.take() {
                    let peer = self.channel.authenticated().ok_or(RelayError::Protocol)?;
                    let PeerId::Machine { machine_id } = peer.id() else {
                        return Err(RelayError::Protocol);
                    };
                    opened
                        .send(ChannelEndpoint {
                            machine_id: machine_id.clone(),
                            channel_key: peer.channel_key(),
                        })
                        .map_err(|_| RelayError::Protocol)?;
                }
                Ok(reply)
            }
            Received::Message(ChannelFrame::Lane(frame)) => {
                self.incoming
                    .send(Ok(frame))
                    .await
                    .map_err(|_| RelayError::Protocol)?;
                Ok(None)
            }
            Received::Message(ChannelFrame::CutOver) => Err(RelayError::Protocol),
        }
    }
}
