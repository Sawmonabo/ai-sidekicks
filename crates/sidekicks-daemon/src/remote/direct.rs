//! Direct peers live inside one signed-in, opted-in relay scope. Each device owns one task.
//! The relay's sealed session survives a change of carrier.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::Arc;

use bytes::Bytes;
use futures::future::join_all;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::channel::direct_path::{
    CHANNEL_ICE_CANDIDATE_MAX_LEN, ChannelDirectPathCandidateAddRequest, ChannelDirectPathState,
    ChannelDirectPathSubscribeRequest, ChannelPath,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::NetworkReading;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::connection::Connection;
use self::local_names::LocalNames;
use self::peer::Peer;
use super::channel::Peer as AuthenticatedPeer;

mod connection;
mod local_names;
mod local_network;
mod peer;
mod port_mapping;
mod public_address;
mod remote_candidates;
mod setup;
mod sockets;

pub(crate) use self::setup::methods;
pub(super) use self::setup::offer;

/// Two computers may be connected in both directions. Each has its own RTC identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Role {
    Offerer,
    Answerer,
}

/// Bound to the account of the current signed-in connection.
pub(super) struct DirectPeers {
    network: watch::Receiver<NetworkReading>,
    names: Arc<LocalNames>,
    devices: HashMap<(PeerId, Role), DeviceTask>,
}

struct DeviceTask {
    key: [u8; 32],
    end: CancellationToken,
    worker: JoinHandle<Option<Peer>>,
}

/// One connection's controls. A replacement connection gets entirely new channels.
pub(super) struct DevicePeer {
    pub(super) commands: mpsc::Sender<Command>,
    pub(super) openings: mpsc::Receiver<DirectPipe>,
    pub(super) path: watch::Receiver<ChannelPath>,
}

/// Commands are serialized with the peer's own events, including the transition to direct.
pub(crate) enum Command {
    /// Answer a remote offer and publish candidate changes until the subscription ends.
    Subscribe {
        /// Identifies this offer when later candidates arrive.
        id: SubscriptionId,
        /// The peer's offer for this generation.
        request: ChannelDirectPathSubscribeRequest,
        /// Returns the answer stream or the reason the offer was refused.
        reply: oneshot::Sender<Result<watch::Receiver<ChannelDirectPathState>, RefusalCode>>,
    },
    /// Add a remote candidate to the named subscription.
    Candidate(ChannelDirectPathCandidateAddRequest),
    /// Start sending local offers and their candidate updates.
    Offer(oneshot::Sender<watch::Receiver<LocalOffer>>),
    /// Apply an answer or candidate update only to its original offer.
    Answer {
        /// Local offer sequence, advanced on each restart.
        sequence: u64,
        /// Remote subscription that supplied this answer.
        id: SubscriptionId,
        /// Latest answer, candidates and restart requests.
        state: ChannelDirectPathState,
    },
    /// Mark the named generation direct after both carriers agree on the boundary.
    CutOver(Arc<()>),
    /// Close the current generation, retaining an established peer for a restart.
    End(Arc<()>),
    /// Retire a failed generation and its peer so the identity cannot be reused.
    Discard(Arc<()>),
}

/// A machine acting as the device starts a subscription for each new sequence, then sends
/// candidates under that subscription. A change to the candidates keeps the same sequence.
pub(crate) struct LocalOffer {
    sequence: u64,
    request: ChannelDirectPathSubscribeRequest,
    candidates: Vec<FreeFormText<CHANNEL_ICE_CANDIDATE_MAX_LEN>>,
}

/// The ordered carrier of whole sealed messages. A new channel gets new queues even when
/// the same peer is retained. Neither outstanding reads nor writes can migrate to it.
pub(super) struct DirectPipe {
    pub(super) generation: Arc<()>,
    pub(super) incoming: mpsc::Receiver<Bytes>,
    writes: mpsc::Sender<Write>,
}

struct Write {
    bytes: Bytes,
    accepted: oneshot::Sender<()>,
}

impl DirectPeers {
    /// Use the relay's network receiver. Nothing here starts a second network watch.
    pub(super) fn new(network: watch::Receiver<NetworkReading>) -> Self {
        Self {
            network,
            names: Arc::default(),
            devices: HashMap::new(),
        }
    }

    /// Supersede the old connection, carrying over only an idle RTC with an established identity.
    pub(super) async fn attach(
        &mut self,
        peer: &AuthenticatedPeer,
        role: Role,
        stun: String,
    ) -> DevicePeer {
        let id = (peer.id().clone(), role);
        let key = peer.channel_key();
        let retained = match self.devices.get_mut(&id) {
            Some(old) => old
                .stop()
                .await
                .filter(|rtc| old.key == key && rtc.stun() == stun),
            None => None,
        };
        let end = CancellationToken::new();
        let (controls, connection) = Connection::new(
            stun,
            retained,
            Arc::clone(&self.names),
            self.network.clone(),
        );
        let worker = tokio::spawn(connection.run(end.clone()));
        self.devices.insert(id, DeviceTask { key, end, worker });
        controls
    }

    /// Stop both active and dormant peers for a revoked identity.
    pub(super) async fn revoke(&mut self, peer: &PeerId, role: Role) {
        let id = (peer.clone(), role);
        if let Some(old) = self.devices.get_mut(&id) {
            old.stop().await;
            self.devices.remove(&id);
        }
    }

    /// Return every mapping and drain pending lookups concurrently across peers.
    pub(super) async fn shutdown(mut self) {
        join_all(self.devices.values_mut().map(DeviceTask::stop)).await;
    }
}

impl DeviceTask {
    async fn stop(&mut self) -> Option<Peer> {
        self.end.cancel();
        match (&mut self.worker).await {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "direct peer task failed"
                );
                None
            }
        }
    }
}

impl Drop for DeviceTask {
    fn drop(&mut self) {
        self.end.cancel();
    }
}

impl DirectPipe {
    /// Return only after SCTP accepted the complete message. Closing the generation cancels
    /// the pending write and every queued write.
    pub(super) fn send(
        &self,
        bytes: Bytes,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static + use<> {
        let writes = self.writes.clone();
        async move {
            let (accepted, receipt) = oneshot::channel();
            if writes.send(Write { bytes, accepted }).await.is_err() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            receipt.await.map_err(io::Error::other)
        }
    }
}
