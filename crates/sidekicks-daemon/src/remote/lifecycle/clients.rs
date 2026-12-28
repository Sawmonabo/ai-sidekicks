//! The local desktop requests a destination for the lifetime of its views. Keep
//! one client per requested machine under the same registration as the listener.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_platforms::NetworkReading;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{RemoteControl, machine_denied as denied, remote_off};
use crate::hosted_account::RemoteGrant;
use crate::remote::channel::Peer;
use crate::remote::direct::Role;
use crate::remote::relay::client::RemoteClient;
use crate::remote::relay::{Connections, Destination, Leg, Target};

/// Installed only while the registered computer is available. A queued
/// request cannot cross a disconnect of the registration that admitted it.
#[derive(Default)]
pub(super) struct Requests(Mutex<Option<mpsc::Sender<Request>>>);

struct Request {
    grant: RemoteGrant,
    peer: Peer,
    answer: oneshot::Sender<Result<ClientAccess, HandlerError>>,
}

enum ClientAccess {
    Ready(Arc<RemoteClient>),
    Draining(watch::Receiver<()>),
}

struct Visiting {
    peer: Peer,
    client: Weak<RemoteClient>,
    // Closing this channel wakes callers waiting for the same authenticated key.
    drained: watch::Sender<()>,
}

impl RemoteControl {
    pub(super) async fn end_deliveries(&self) {
        self.messages.end_machine_deliveries().await;
        if let Some(transfers) = self.transfers.get().and_then(Weak::upgrade) {
            transfers.wake();
            transfers.retire_incoming().await;
        }
    }

    /// Share a client for a local view's selected, verified computer. Reject
    /// forwarding, this machine, a changed sign-in, an inactive switch or a
    /// removed key. The view drops its handle when it no longer needs the client.
    pub(crate) async fn client(
        &self,
        context: &HandlerContext,
        grant: &RemoteGrant,
        machine: &MachineId,
    ) -> Result<Arc<RemoteClient>, HandlerError> {
        self.account.require_local(&context.origin)?;
        self.machine_client(grant, machine, &context.cancellation)
            .await
    }

    /// Internal session tools use this same grant and peer check after their
    /// own authorization. A device request enters only through `client`.
    pub(crate) async fn machine_client(
        &self,
        grant: &RemoteGrant,
        machine: &MachineId,
        cancellation: &CancellationToken,
    ) -> Result<Arc<RemoteClient>, HandlerError> {
        if machine == &grant.identity.machine_id {
            return Err(denied());
        }
        let id = PeerId::Machine {
            machine_id: machine.clone(),
        };
        let peer = grant
            .peers()
            .borrow()
            .get(&id)
            .cloned()
            .ok_or_else(denied)?;
        let sender = lock(&self.clients.0).clone().ok_or_else(remote_off)?;
        // Never switch to a replacement key while waiting for a previous
        // handle to drain. The listener rechecks the grant on every attempt.
        loop {
            let (answer, reply) = oneshot::channel();
            let request = Request {
                grant: grant.clone(),
                peer: peer.clone(),
                answer,
            };
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(HandlerError::Canceled),
                () = grant.stop.cancelled() => return Err(denied()),
                result = async {
                    // The send error owns the rejected grant. Keep only its channel diagnostic.
                    sender.send(request).await
                        .map_err(|error| remote_off().with_source(error.to_string()))?;
                    match reply.await.map_err(|error| remote_off().with_source(error))?? {
                        ClientAccess::Ready(client) => Ok(Some(client)),
                        ClientAccess::Draining(mut drained) => {
                            let _closed = drained.changed().await;
                            Ok::<_, HandlerError>(None)
                        }
                    }
                } => if let Some(client) = result? {
                    return Ok(client);
                }
            }
        }
    }

    // This future resolves only when a device socket reports that this copy
    // was displaced. An ordinary loss, refusal or removal affects one target.
    pub(super) async fn serve_clients(
        &self,
        transport: &Connections<'_>,
        network: watch::Receiver<NetworkReading>,
    ) {
        let grant = transport.grant;
        let (sender, mut requests) = mpsc::channel(1);
        *lock(&self.clients.0) = Some(sender);
        // The device list may already have arrived during registration.
        if let Some(transfers) = self.transfers.get().and_then(Weak::upgrade) {
            transfers.wake();
        }
        if let Some(peers) = self.messages.peers.get() {
            peers.outbox.send_replace(());
        }
        let mut clients = HashMap::<PeerId, Visiting>::new();
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                Some((id, displaced)) = connections.next(), if !connections.is_empty() => {
                    clients.remove(&id);
                    if displaced {
                        return;
                    }
                }
                Some(request) = requests.recv() => {
                    if request.answer.is_closed() {
                        continue;
                    }
                    if !request.grant.same_scope(grant) || grant.stop.is_cancelled()
                        || !request.peer.authorized(&grant.peers().borrow()) {
                        let _left = request.answer.send(Err(denied()));
                        continue;
                    }
                    let id = request.peer.id().clone();
                    if let Some(entry) = clients.get(&id) {
                        let access = if entry.peer.channel_key() != request.peer.channel_key() {
                            Err(denied())
                        } else if let Some(client) = entry.client.upgrade() {
                            Ok(ClientAccess::Ready(client))
                        } else {
                            Ok(ClientAccess::Draining(entry.drained.subscribe()))
                        };
                        let _left = request.answer.send(access);
                        continue;
                    }
                    let (send, legs) = mpsc::channel(1);
                    let (destination, handle) = Destination::new(request.peer, send);
                    clients.insert(id, Visiting {
                        peer: destination.peer.clone(),
                        client: Arc::downgrade(&handle),
                        drained: watch::Sender::new(()),
                    });
                    let _left = request.answer.send(Ok(ClientAccess::Ready(handle)));
                    connections.push(self.visit(transport, destination, network.clone(), legs));
                }
            }
        }
    }

    async fn visit(
        &self,
        transport: &Connections<'_>,
        destination: Destination,
        mut network: watch::Receiver<NetworkReading>,
        legs: mpsc::Receiver<Leg>,
    ) -> (PeerId, bool) {
        let grant = transport.grant;
        network.mark_unchanged();
        let mut peers = grant.peers();
        let Ok(machine) = destination.machine_id() else {
            return (destination.peer.id().clone(), false);
        };
        let target = Target::Machine(&destination);
        let displaced = tokio::select! {
            biased;
            _ = peers.wait_for(|current| !destination.peer.authorized(current)) => {
                destination.refused(RefusalCode::MachinePermissionDenied);
                false
            }
            () = grant.until_disabled(machine) => {
                destination.refused(RefusalCode::MachineRemoteControlOff);
                false
            }
            () = destination.until_released() => false,
            () = transport.visit(&destination, legs) => false,
            result = self.connect(grant, network, target, &transport.stop, true) => match result {
                Ok(()) => true,
                Err(HandlerError::Refused(reason)) => {
                    destination.refused(reason.code);
                    false
                }
                Err(_) => false,
            },
        };
        let id = destination.peer.id().clone();
        drop(destination);
        if !displaced {
            transport
                .direct
                .lock()
                .await
                .revoke(&id, Role::Offerer)
                .await;
        }
        (id, displaced)
    }
}
