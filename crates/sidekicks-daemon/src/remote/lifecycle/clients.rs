//! The local desktop requests a destination for the lifetime of its views. Keep
//! one client per requested machine under the same registration as the listener.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_platforms::NetworkReading;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{RemoteControl, remote_off};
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
    answer: oneshot::Sender<Result<Arc<RemoteClient>, HandlerError>>,
}

struct Visiting {
    peer: Peer,
    client: Weak<RemoteClient>,
    // The old connection was draining when the outbox tried to take a handle.
    recheck: bool,
}

impl RemoteControl {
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
        let (answer, reply) = oneshot::channel();
        let request = Request {
            grant: grant.clone(),
            peer,
            answer,
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(HandlerError::Canceled),
            () = grant.stop.cancelled() => Err(denied()),
            result = async {
                sender.send(request).await.map_err(|_| remote_off())?;
                reply.await.map_err(|_| remote_off())?
            } => result,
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
        let ready = || {
            if let Some(transfers) = self.transfers.get().and_then(Weak::upgrade) {
                transfers.wake();
            }
            if let Some(peers) = self.messages.peers.get() {
                peers.outbox.send_replace(());
            }
        };
        ready();
        let mut clients = HashMap::<PeerId, Visiting>::new();
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                Some((id, displaced)) = connections.next(), if !connections.is_empty() => {
                    if clients.remove(&id).is_some_and(|entry| entry.recheck) && !displaced {
                        ready();
                    }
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
                    if let Some(entry) = clients.get_mut(&id) {
                        let current = entry.client.upgrade()
                            .filter(|_| entry.peer.channel_key() == request.peer.channel_key());
                        entry.recheck |= current.is_none();
                        let _left = request.answer.send(current.ok_or_else(denied));
                        continue;
                    }
                    let (send, legs) = mpsc::channel(1);
                    let (destination, handle) = Destination::new(request.peer, send);
                    clients.insert(id, Visiting {
                        peer: destination.peer.clone(),
                        client: Arc::downgrade(&handle),
                        recheck: false,
                    });
                    let _left = request.answer.send(Ok(handle));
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

fn denied() -> HandlerError {
    DomainError::new(
        "No access to this computer",
        RefusalCode::MachinePermissionDenied,
    )
    .into()
}
