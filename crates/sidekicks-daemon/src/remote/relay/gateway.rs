//! The relay leg ends with its socket. The authenticated connection above it can
//! stay on a data channel across successive relay legs.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, OnceLock};

use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{Sink, StreamExt as _, sink};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::Frame;
use sidekicks_contracts::relay::forwarding::Route;
use sidekicks_store::machine::identity_key::MachineIdentity;
use tokio::sync::{Mutex, mpsc as queue, oneshot};
use tokio_util::sync::CancellationToken;

use super::client::Destination;
use super::cut_over::{self, Boundary};
use super::devices::Activity;
use crate::hosted_account::RemoteGrant;
use crate::ipc::local_gateway::{GatewayServices, serve_forwarded};
use crate::remote::channel::{ChannelFrame, Peer};
use crate::remote::direct::{DirectPeers, Role};

pub(in crate::remote) struct Connections<'a> {
    pub(in crate::remote) grant: &'a RemoteGrant,
    pub(in crate::remote) direct: &'a Mutex<DirectPeers>,
    pub(in crate::remote) identity: Arc<MachineIdentity>,
    pub(in crate::remote) stop: CancellationToken,
}

/// One authenticated socket's handoff into the carrier owner.
pub(in crate::remote) struct Leg {
    pub(super) peer: Peer,
    pub(super) activity: Option<Activity>,
    pub(super) incoming: queue::Receiver<ChannelFrame>,
    writes: queue::Sender<Outgoing>,
    route: Option<Route>,
    pub(super) stun: String,
    pub(super) end: CancellationToken,
}

pub(super) struct Input {
    send: queue::Sender<ChannelFrame>,
    end: CancellationToken,
}

pub(super) enum Outgoing {
    /// TLS bytes for the browser on this machine route only. None closes it.
    Web {
        route: Route,
        bytes: Option<bytes::Bytes>,
    },
    Write {
        route: Option<Route>,
        frame: ChannelFrame,
        sent: oneshot::Sender<()>,
    },
    Closed(Option<Route>),
}

pub(super) struct Write {
    pub(super) frame: Frame,
    pub(super) sent: oneshot::Sender<()>,
}

pub(super) type Pending = Option<BoxFuture<'static, ()>>;
pub(super) type Frames = mpsc::Receiver<Result<Frame, FramingError>>;

enum Endpoint<'a> {
    Listener(&'a Arc<GatewayServices>),
    Client(&'a Destination),
}

impl Input {
    pub(super) async fn attach(
        peer: &Peer,
        writes: queue::Sender<Outgoing>,
        route: Option<Route>,
        activity: Option<Activity>,
        stun: String,
        legs: &queue::Sender<Leg>,
    ) -> Option<Self> {
        let end = CancellationToken::new();
        let (send, incoming) = queue::channel(1);
        let leg = Leg {
            peer: peer.clone(),
            activity,
            incoming,
            writes,
            route,
            stun,
            end: end.clone(),
        };
        legs.send(leg).await.ok()?;
        Some(Self { send, end })
    }

    // Stop reading the socket on backpressure, while still serving writes and
    // their receipts. Otherwise crossed writes could stall both directions.
    pub(super) fn deliver(&self, frame: ChannelFrame, pending: &mut Pending) -> bool {
        match self.send.try_send(frame) {
            Ok(()) => true,
            Err(queue::error::TrySendError::Closed(_)) => false,
            Err(queue::error::TrySendError::Full(frame)) => {
                let send = self.send.clone();
                *pending = Some(Box::pin(async move {
                    let _ended = send.send(frame).await;
                }));
                true
            }
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.end.cancel();
    }
}

impl Leg {
    pub(super) fn write(
        &self,
        frame: ChannelFrame,
    ) -> impl Future<Output = bool> + Send + 'static + use<> {
        let writes = self.writes.clone();
        let route = self.route;
        let end = self.end.clone();
        async move {
            let (sent, receipt) = oneshot::channel();
            let write = Outgoing::Write { route, frame, sent };
            end.run_until_cancelled(async {
                writes.send(write).await.is_ok() && receipt.await.is_ok()
            })
            .await
            .unwrap_or(false)
        }
    }

    pub(super) async fn close(&self) {
        let _ended = self
            .end
            .run_until_cancelled(self.writes.send(Outgoing::Closed(self.route)))
            .await;
    }
}

impl Connections<'_> {
    pub(in crate::remote) async fn listen(
        &self,
        services: &Arc<GatewayServices>,
        mut authenticated: queue::Receiver<Leg>,
    ) {
        let mut connections = HashMap::<PeerId, queue::Sender<Leg>>::new();
        let mut workers = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                Some(id) = workers.next(), if !workers.is_empty() => {
                    connections.remove(&id);
                }
                Some(leg) = authenticated.recv() => {
                    let id = leg.peer.id().clone();
                    let send = connections.entry(id).or_insert_with(|| {
                        let (send, mut incoming) = queue::channel(1);
                        let peer = leg.peer.clone();
                        workers.push(async move {
                            let mut peers = self.grant.peers();
                            tokio::select! {
                                biased;
                                _ = peers.wait_for(|current| !peer.authorized(current)) => {}
                                () = self.run(
                                    &peer, Endpoint::Listener(services), &mut incoming
                                ) => {}
                            }
                            self.direct.lock().await.revoke(peer.id(), Role::Answerer).await;
                            peer.id().clone()
                        });
                        send
                    });
                    if let Err(error) = send.try_send(leg) {
                        error.into_inner().close().await;
                    }
                }
            }
        }
    }

    pub(in crate::remote) async fn visit(
        &self,
        destination: &Destination,
        mut legs: queue::Receiver<Leg>,
    ) {
        self.run(&destination.peer, Endpoint::Client(destination), &mut legs)
            .await;
    }

    async fn run(&self, peer: &Peer, endpoint: Endpoint<'_>, legs: &mut queue::Receiver<Leg>) {
        let role = match endpoint {
            Endpoint::Listener(_) => Role::Answerer,
            Endpoint::Client(_) => Role::Offerer,
        };
        let mut leg = None;
        let mut first = None;
        loop {
            let mut current = if let Some(current) = leg.take() {
                current
            } else {
                let Some(next) = legs.recv().await else {
                    return;
                };
                next
            };
            if current.end.is_cancelled() {
                first = None;
                continue;
            }
            if current.peer.channel_key() != peer.channel_key() {
                current.close().await;
                return;
            }
            // Wait for a device falling back to initialize a fresh gateway
            // over its retained relay session.
            if role == Role::Answerer && first.is_none() {
                first = match current
                    .end
                    .run_until_cancelled(current.incoming.recv())
                    .await
                {
                    Some(Some(ChannelFrame::Lane(frame))) => Some(frame),
                    Some(Some(ChannelFrame::CutOver)) => {
                        if let Some(activity) = &current.activity {
                            activity.refused();
                        }
                        current.close().await;
                        continue;
                    }
                    Some(None) | None => continue,
                };
            }
            if let Some(frame) = first.as_ref()
                && !matches!(frame, Frame::Data {lane, ..} if lane.is_control())
            {
                current.close().await;
                first = None;
                continue;
            }
            let device = self
                .direct
                .lock()
                .await
                .attach(peer, role, current.stun.clone())
                .await;
            if current.end.is_cancelled() {
                first = None;
                continue;
            }
            let activity = current.activity.clone();
            let _showing = activity
                .as_ref()
                .map(|stats| stats.show(device.path.clone()));
            let (incoming, frames) = mpsc::channel(0);
            let (writes, outgoing) = queue::channel(1);
            let stop = self.stop.child_token();
            let _cancel = stop.clone().drop_guard();
            let exposed = OnceLock::new();
            let commands = device.commands.clone();
            let application = async {
                match &endpoint {
                    Endpoint::Listener(services) => {
                        serve_forwarded(
                            peer.clone(),
                            frames,
                            writer(writes),
                            Arc::clone(services),
                            commands,
                            stop,
                        )
                        .await;
                    }
                    Endpoint::Client(destination) => {
                        destination
                            .initialize(self.grant, frames, writes, commands, &exposed)
                            .await;
                    }
                }
            };
            leg = Some(current);
            let transfer = cut_over::Transfer {
                local: &self.identity,
                peer,
                role,
                incoming,
                outgoing,
                device,
                activity: activity.as_ref(),
                link: &exposed,
                legs,
                relay: &mut leg,
            };
            let outcome = tokio::select! {
                () = application => Boundary::Close,
                result = transfer.drive(first.take()) => result,
            };
            match outcome {
                Boundary::Restart(initial) => first = initial,
                Boundary::Close => {
                    if let Some(old) = leg.take() {
                        old.close().await;
                    }
                }
            }
        }
    }
}

pub(super) fn writer(
    writes: queue::Sender<Write>,
) -> impl Sink<Frame, Error = FramingError> + Send + Unpin + 'static {
    Box::pin(sink::unfold(writes, move |writes, frame| async move {
        let (sent, receipt) = oneshot::channel();
        writes
            .send(Write { frame, sent })
            .await
            // Retain the channel diagnostic without holding the rejected frame.
            .map_err(|error| closed(error.to_string()))?;
        receipt.await.map_err(closed)?;
        Ok::<_, FramingError>(writes)
    }))
}

fn closed(cause: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> FramingError {
    FramingError::Io(io::Error::new(io::ErrorKind::BrokenPipe, cause))
}
