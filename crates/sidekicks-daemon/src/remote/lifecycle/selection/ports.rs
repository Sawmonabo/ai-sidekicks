//! One copy of a computer's shared ports for all of its local desktop selections.
//! A session tool can keep the same client alive without retaining these listeners.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _};
use sidekicks_client::error::{ClientError, LinkFault};
use sidekicks_client::port_tunnel::forward;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::jsonrpc::framing::incoming::MAX_OPEN_LANES;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::preview::port::{
    PreviewPortShareListFrame as Frame, PreviewPortShareSubscribe,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::registry::{
    DispatchError, EncodedFeed, EncodedValue, HandlerError, Reply, Request, encode_checked,
    mint_subscription_id, read_params,
};
use sidekicks_ipc::stream::feed::SendGate;
use sidekicks_platforms::bind_localhost;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{ConnectionStatus, RemoteClient, RemoteGrant, State, View, proxy};
use crate::remote::lifecycle::remote_off;

/// Owned only by live desktop selections of this exact authenticated client.
pub(super) struct Ports {
    updates: watch::Receiver<Option<Update>>,
    _lifetime: DropGuard,
}

struct Update {
    generation: u64,
    frame: Result<Frame, (ClientError, Arc<Notify>)>,
}

struct Feed {
    generation: u64,
    updates: watch::Receiver<Option<Update>>,
    connection: watch::Receiver<ConnectionStatus>,
    stop: CancellationToken,
}

struct Forwarding {
    rpc: JsonRpcClient,
    listeners: HashMap<Port, Listener>,
    slots: Arc<Semaphore>,
    updates: watch::Sender<Option<Update>>,
}

struct Listener {
    remote: Port,
    added_at: WireInstant,
    local: Port,
    ipv4: TcpListener,
    ipv6: Option<TcpListener>,
    stop: CancellationToken,
}

impl Ports {
    /// Attach one service-side list reader and its listener set to the grant.
    pub(super) fn start(
        client: &RemoteClient,
        grant: &RemoteGrant,
    ) -> Result<Arc<Self>, HandlerError> {
        let lease = grant.hold().ok_or_else(remote_off)?;
        let (updates, reading) = watch::channel(None);
        let forwarding = Forwarding {
            rpc: client.rpc.clone(),
            listeners: HashMap::new(),
            slots: Arc::new(Semaphore::new(MAX_OPEN_LANES)),
            updates,
        };
        let status = client.status.clone();
        let stop = grant.stop.child_token();
        let lifetime = stop.clone().drop_guard();
        tokio::spawn(async move {
            let _lease = lease;
            tokio::select! {
                biased;
                () = stop.cancelled() => {}
                () = forwarding.run(status) => {}
            }
        });
        Ok(Arc::new(Self {
            updates: reading,
            _lifetime: lifetime,
        }))
    }

    /// Each window reads the newest projection on its own credited lane.
    pub(super) fn subscribe(
        &self,
        view: &View,
        generation: u64,
        request: Request,
    ) -> Result<Reply, DispatchError> {
        read_params::<PreviewPortShareSubscribe>(request.params.as_deref(), request.attachments)?;
        let subscription_id = mint_subscription_id();
        let mut updates = self.updates.clone();
        // Subscribing again after a refusal requests one fresh reading. Multiple
        // readers of that failure wake the same attempt, without a retry timer.
        let retrying = updates.borrow_and_update().as_ref().is_some_and(|update| {
            if let Err((_, retry)) = &update.frame
                && update.generation == generation
            {
                retry.notify_one();
                return true;
            }
            false
        });
        if !retrying {
            updates.mark_changed();
        }
        let mut connection = view.client.status.clone();
        connection.mark_unchanged();
        Ok(Reply::Subscription {
            method: PreviewPortShareSubscribe::DESCRIPTOR.method,
            subscription_id,
            acknowledgment: encode_checked(&SubscribeAcknowledgmentResponse { subscription_id })?,
            feed: Box::new(Feed {
                generation,
                updates,
                connection,
                stop: view.stop.clone(),
            }),
        })
    }
}

impl EncodedFeed for Feed {
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<EncodedValue>, DispatchError>> {
        async move {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => Ok(None),
                _ = self.connection.changed() => Err(proxy::failure(&ClientError::not_connected(LinkFault::Closed))),
                result = async {
                    while self.updates.changed().await.is_ok() && gate.ready().await.is_ok() {
                        let current = self.updates.borrow_and_update();
                        if let Some(update) = current.as_ref().filter(|update| update.generation == self.generation) {
                            let frame = update.frame.as_ref().map_err(|(error, _)| proxy::failure(error))?;
                            return encode_checked(frame).map(Some);
                        }
                    }
                    Ok(None)
                } => result,
            }
        }.boxed()
    }
}

impl Forwarding {
    async fn run(mut self, mut status: watch::Receiver<ConnectionStatus>) {
        loop {
            let current = status.borrow_and_update().clone();
            let generation = current.generation;
            if status.has_changed().is_err() {
                return;
            }
            match current.state {
                State::Refused(_) => return,
                State::Connecting(_) => {}
                State::Connected(initialized) => {
                    if !initialized.compatible {
                        self.listeners.clear();
                    }
                    tokio::select! {
                        biased;
                        _ = status.changed() => continue,
                        error = self.follow(generation, initialized.compatible) => {
                            if !matches!(error, ClientError::Unavailable { .. }) {
                                self.listeners.clear();
                            }
                            let retry = Arc::new(Notify::new());
                            self.updates.send_replace(Some(Update {
                                generation,
                                frame: Err((error, Arc::clone(&retry))),
                            }));
                            tokio::select! {
                                _ = status.changed() => continue,
                                () = retry.notified() => continue,
                            }
                        }
                    }
                }
            }
            if status.changed().await.is_err() {
                return;
            }
        }
    }

    async fn follow(&mut self, generation: u64, compatible: bool) -> ClientError {
        let (_, mut list) = match self
            .rpc
            .subscribe::<PreviewPortShareSubscribe>(&EmptyPayload {})
            .await
        {
            Ok(opened) => opened,
            Err(error) => return error,
        };
        let mut next = list.next().await;
        while let Some(reading) = next {
            let mut frame = match reading {
                Ok(frame) => frame,
                Err(error) => return error,
            };
            self.reconcile(&mut frame, compatible).await;
            self.updates.send_replace(Some(Update {
                generation,
                frame: Ok(frame),
            }));
            next = self.accept_until_change(&mut list).await;
        }
        self.listeners.clear();
        ClientError::not_connected(LinkFault::Closed)
    }

    async fn reconcile(&mut self, frame: &mut Frame, compatible: bool) {
        // Removing and subsequently sharing the same number starts a fresh grant.
        let active: HashMap<_, _> = frame
            .ports
            .iter()
            .map(|row| (row.port, &row.added_at))
            .collect();
        self.listeners
            .retain(|port, listener| active.get(port).copied() == Some(&listener.added_at));
        for row in &mut frame.ports {
            // A peer cannot choose an address on this computer.
            row.local_port = None;
            if !compatible {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = self.listeners.entry(row.port)
            {
                tokio::task::coop::consume_budget().await;
                match Listener::bind(row.port, row.added_at.clone()).await {
                    Ok(listener) => {
                        entry.insert(listener);
                    }
                    Err(error) => {
                        tracing::warn!(port = row.port.get(), %error, "Could not reserve a shared port on localhost");
                        continue;
                    }
                }
            }
            row.local_port = self.listeners.get(&row.port).map(|listener| listener.local);
        }
    }

    // Keep sockets bound over link loss but accept only on the link that
    // confirmed these shares. Existing connections own their own resume grace.
    async fn accept_until_change(
        &self,
        list: &mut Subscription<Frame>,
    ) -> Option<Result<Frame, ClientError>> {
        let mut accepting: FuturesUnordered<_> =
            self.listeners.values().map(Listener::accept).collect();
        loop {
            tokio::select! {
                biased;
                next = list.next() => return next,
                Some((listener, socket)) = accepting.next(), if !accepting.is_empty() => {
                    accepting.push(listener.accept());
                    let Ok(permit) = Arc::clone(&self.slots).try_acquire_owned() else {
                        continue;
                    };
                    let connection = forward(self.rpc.clone(), list, listener.remote, socket, listener.stop.clone());
                    tokio::spawn(async move {
                        let _permit = permit;
                        if connection.await.is_err() {
                            tracing::debug!("The shared port connection closed");
                        }
                    });
                }
            }
        }
    }
}

impl Listener {
    async fn bind(remote: Port, added_at: WireInstant) -> io::Result<Self> {
        for number in (remote.get()..=u16::MAX).chain(1..remote.get()) {
            let local = Port::new(number).expect("localhost port numbers start at one");
            match bind_localhost(local) {
                Ok((ipv4, ipv6)) => {
                    return Ok(Self {
                        remote,
                        added_at,
                        local,
                        ipv4,
                        ipv6,
                        stop: CancellationToken::new(),
                    });
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AddrInUse.into())
    }

    async fn accept(&self) -> (&Self, TcpStream) {
        loop {
            let next = match &self.ipv6 {
                Some(ipv6) => tokio::select! {
                    result = self.ipv4.accept() => result,
                    result = ipv6.accept() => result,
                },
                None => self.ipv4.accept().await,
            };
            match next {
                Ok((socket, peer)) if peer.ip().is_loopback() => return (self, socket),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => {}
                // A system-wide shortage of descriptors must not spin the accept loop.
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
