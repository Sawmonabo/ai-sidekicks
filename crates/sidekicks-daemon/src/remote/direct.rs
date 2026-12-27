//! Direct peers live inside one signed-in, opted-in relay scope. Each device owns one task.
//! The relay's sealed session survives a change of carrier.

#![expect(
    dead_code,
    reason = "the carrier switch that registers each device's peer"
)]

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

mod connection;
mod local_names;
mod local_network;
mod peer;
mod port_mapping;
mod public_address;
mod remote_candidates;
mod sockets;

/// Bound to the account and STUN authority of the current signed-in connection.
pub(super) struct DirectPeers {
    stun: String,
    network: watch::Receiver<NetworkReading>,
    names: Arc<LocalNames>,
    devices: HashMap<PeerId, DeviceTask>,
}

struct DeviceTask {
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
pub(super) enum Command {
    Subscribe {
        id: SubscriptionId,
        request: ChannelDirectPathSubscribeRequest,
        reply: oneshot::Sender<Result<watch::Receiver<ChannelDirectPathState>, RefusalCode>>,
    },
    Candidate(ChannelDirectPathCandidateAddRequest),
    Offer(oneshot::Sender<watch::Receiver<LocalOffer>>),
    Answer {
        sequence: u64,
        id: SubscriptionId,
        state: ChannelDirectPathState,
    },
    CutOver,
    End,
    Discard,
}

/// A machine acting as the device starts a subscription for each new sequence, then sends
/// candidates under that subscription. A change to the candidates keeps the same sequence.
pub(super) struct LocalOffer {
    pub(super) sequence: u64,
    pub(super) request: ChannelDirectPathSubscribeRequest,
    pub(super) candidates: Vec<FreeFormText<CHANNEL_ICE_CANDIDATE_MAX_LEN>>,
}

/// The ordered carrier of whole sealed messages. A new channel gets new queues even when
/// the same peer is retained. Neither outstanding reads nor writes can migrate to it.
pub(super) struct DirectPipe {
    pub(super) incoming: mpsc::Receiver<Bytes>,
    writes: mpsc::Sender<Write>,
}

struct Write {
    bytes: Bytes,
    accepted: oneshot::Sender<()>,
}

impl DirectPeers {
    /// Use the relay's network receiver. Nothing here starts a second network watch.
    pub(super) fn new(stun: String, network: watch::Receiver<NetworkReading>) -> Self {
        Self {
            stun,
            network,
            names: Arc::default(),
            devices: HashMap::new(),
        }
    }

    /// Supersede the old connection, carrying over only an idle RTC with an established identity.
    pub(super) async fn attach(&mut self, id: PeerId) -> DevicePeer {
        let retained = match self.devices.get_mut(&id) {
            Some(old) => old.stop().await,
            None => None,
        };
        let end = CancellationToken::new();
        let (controls, connection) = Connection::new(
            self.stun.clone(),
            retained,
            Arc::clone(&self.names),
            self.network.clone(),
        );
        let worker = tokio::spawn(connection.run(end.clone()));
        self.devices.insert(id, DeviceTask { end, worker });
        controls
    }

    /// Stop both active and dormant peers for a revoked identity.
    pub(super) async fn revoke(&mut self, id: &PeerId) {
        if let Some(old) = self.devices.get_mut(id) {
            old.stop().await;
            self.devices.remove(id);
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
    pub(super) async fn send(&mut self, bytes: Bytes) -> io::Result<()> {
        let (accepted, receipt) = oneshot::channel();
        if self.writes.send(Write { bytes, accepted }).await.is_err() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        receipt.await.map_err(io::Error::other)
    }
}
