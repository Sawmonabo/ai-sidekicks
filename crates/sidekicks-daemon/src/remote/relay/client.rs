//! One device connection to a verified machine. The client survives a socket loss,
//! never a change of grant, destination or key. Only the authenticated channel
//! supplies the endpoint that may receive held calls.

use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_client::error::LinkFault;
use sidekicks_client::transport::json_rpc::{ChannelEndpoint, JsonRpcClient};
use sidekicks_client::transport::link::Link;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::negotiation::ConnectionInitializeResponse;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::forwarding::Body;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::NetworkReading;
use sidekicks_store::machine::identity_key::MachineIdentity;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_util::sync::CancellationToken;

use super::gateway::{self, Frames, Input, Leg, Outgoing, Pending, Write};
use super::{Channels, End, Relay, RelayError, Socket};
use crate::hosted_account::RemoteGrant;
use crate::remote::channel::{Channel, ChannelError, Peer, Received};
use crate::remote::direct::{self, Command};

/// A desktop consumer holds this computer's one client until its last view closes.
pub(crate) struct RemoteClient {
    /// Calls made while reconnecting use the client's bounded replay rules.
    pub(crate) rpc: JsonRpcClient,
    /// Each successful initialization, including incompatible read-only connections.
    pub(crate) status: watch::Receiver<ConnectionStatus>,
    pub(in crate::remote) peer: Peer,
    pub(in crate::remote) retry: Arc<Notify>,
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
    pub(in crate::remote) retry: Arc<Notify>,
    legs: mpsc::Sender<Leg>,
    rpc: JsonRpcClient,
    status: watch::Sender<ConnectionStatus>,
    end: CancellationToken,
}

/// The device's sealed relay session can outlive the link and carry a fallback.
pub(super) struct Connection {
    pub(super) channel: Channel,
    legs: mpsc::Sender<Leg>,
    writes: mpsc::Sender<Outgoing>,
    stun: String,
    input: Option<Input>,
}

struct OpenLink<'a> {
    link: &'a Link,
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
            if matches!(status.state, State::Connected(_)) {
                status.state = State::Connecting(Instant::now());
            }
        });
    }
}

impl Destination {
    pub(in crate::remote) fn new(peer: Peer, legs: mpsc::Sender<Leg>) -> (Self, Arc<RemoteClient>) {
        let (status, reading) = watch::channel(ConnectionStatus {
            generation: 0,
            state: State::Connecting(Instant::now()),
        });
        let rpc = JsonRpcClient::new();
        let end = CancellationToken::new();
        let retry = Arc::new(Notify::new());
        let handle = Arc::new(RemoteClient {
            retry: Arc::clone(&retry),
            peer: peer.clone(),
            rpc: rpc.clone(),
            status: reading,
            end: end.clone(),
        });
        (
            Self {
                peer,
                retry,
                legs,
                rpc,
                status,
                end,
            },
            handle,
        )
    }

    /// The enrolled computer this client may reach.
    pub(in crate::remote) fn machine_id(&self) -> Result<&MachineId, HandlerError> {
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
        writes: mpsc::Sender<Outgoing>,
        pending: mpsc::Receiver<Outgoing>,
        stun: String,
    ) -> Result<End, RelayError> {
        let (channel, offer) = Channel::offer(identity, self.peer.clone())?;
        let deadline = channel.deadline();
        let connection = Connection {
            channel,
            legs: self.legs.clone(),
            writes,
            stun,
            input: None,
        };
        let mut relay = Relay::new(socket, Channels::Machine(Box::new(connection)), pending);
        timeout_at(deadline, relay.forward(None, Body::Data(offer))).await??;
        relay.run(network).await
    }

    pub(super) async fn initialize(
        &self,
        grant: &RemoteGrant,
        frames: Frames,
        writes: mpsc::Sender<Write>,
        commands: mpsc::Sender<Command>,
        exposed: &OnceLock<Link>,
    ) {
        let PeerId::Machine { machine_id } = self.peer.id() else {
            return;
        };
        let endpoint = ChannelEndpoint {
            machine_id: machine_id.clone(),
            channel_key: self.peer.channel_key(),
        };
        let Ok((initialized, link)) = self
            .rpc
            .open_channel(&endpoint, frames, gateway::writer(writes))
            .await
        else {
            return;
        };
        let link = OpenLink {
            link: exposed.get_or_init(|| link),
            status: &self.status,
        };
        let revoke = grant.follow_revocations(&self.rpc, link.link);
        self.status.send_modify(|status| {
            status.generation = status.generation.wrapping_add(1);
            status.state = State::Connected(initialized);
        });
        let setup = direct::offer(commands, self.rpc.clone(), link.link);
        tokio::select! {
            _ = link.link.ended() => {}
            () = async { tokio::join!(setup, revoke); } => {
                link.link.ended().await;
            }
        }
    }
}

impl Connection {
    pub(super) async fn receive(
        &mut self,
        bytes: Bytes,
        pending: &mut Pending,
    ) -> Result<Option<Bytes>, RelayError> {
        match self.channel.receive(&bytes).await? {
            Received::Send(bytes) => Ok(Some(bytes)),
            Received::Ready { reply } => {
                if self.input.is_none() {
                    let peer = self.channel.authenticated().ok_or(RelayError::Protocol)?;
                    let input = Input::attach(
                        peer,
                        self.writes.clone(),
                        None,
                        None,
                        self.stun.clone(),
                        &self.legs,
                    )
                    .await
                    .ok_or(RelayError::Protocol)?;
                    self.input = Some(input);
                }
                Ok(reply)
            }
            Received::Message(frame) => {
                if self
                    .input
                    .as_ref()
                    .is_some_and(|input| input.deliver(frame, pending))
                {
                    Ok(None)
                } else {
                    Err(RelayError::Protocol)
                }
            }
        }
    }
}
