//! A live connection joins the existing lane reader and writer. Each writer waits for its
//! own carrier receipt, so the gateway's outbox remains the only queue of pending replies.

use std::io;
use std::sync::Arc;

use futures::channel::mpsc;
use futures::sink;
use futures::{Sink, SinkExt as _};
use sidekicks_contracts::jsonrpc::framing::FramingError;
use sidekicks_contracts::jsonrpc::framing::frame::Frame;
use sidekicks_contracts::relay::forwarding::Route;
use tokio::sync::{mpsc as socket, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::Peers;
use crate::ipc::local_gateway::{GatewayServices, serve_forwarded};
use crate::remote::channel::Peer;

pub(super) struct Gateway {
    incoming: mpsc::Sender<Result<Frame, FramingError>>,
    stop: CancellationToken,
    _worker: AbortOnDropHandle<()>,
}

pub(super) enum Outgoing {
    Write {
        route: Option<Route>,
        frame: Frame,
        sent: oneshot::Sender<()>,
    },
    Closed(Route),
}

impl Gateway {
    pub(super) fn start(
        route: Route,
        peer: Peer,
        mut peers: Peers,
        writes: socket::Sender<Outgoing>,
        services: Arc<GatewayServices>,
        stop: CancellationToken,
    ) -> Self {
        // With a single sender a zero-buffer futures channel has exactly one handoff slot.
        let (incoming, frames) = mpsc::channel(0);
        let writer = writer(Some(route), writes.clone());
        let end = stop.clone();
        let worker = tokio::spawn(async move {
            // A blocked socket write must not delay revocation. A rename leaves the keys live.
            let removed = peers.wait_for(|current| !peer.authorized(current));
            let serve = serve_forwarded(peer.clone(), frames, writer, services, end.clone());
            tokio::select! {
                biased;
                () = end.cancelled() => return,
                _ = removed => end.cancel(),
                () = serve => {}
            }
            if writes.send(Outgoing::Closed(route)).await.is_err() {
                end.cancel();
            }
        });
        Self {
            incoming,
            stop,
            _worker: AbortOnDropHandle::new(worker),
        }
    }

    pub(super) async fn receive(&mut self, frame: Frame) -> bool {
        !self.stop.is_cancelled() && self.incoming.send(Ok(frame)).await.is_ok()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

// Only a listening socket routes its writes through an envelope. Both ends
// release the sender after the ordered carrier has accepted the whole message.
pub(super) fn writer(
    route: Option<Route>,
    writes: socket::Sender<Outgoing>,
) -> impl Sink<Frame, Error = FramingError> + Send + Unpin + 'static {
    Box::pin(sink::unfold(writes, move |writes, frame| async move {
        let (sent, receipt) = oneshot::channel();
        writes
            .send(Outgoing::Write { route, frame, sent })
            .await
            .map_err(|_| closed())?;
        receipt.await.map_err(|_| closed())?;
        Ok::<_, FramingError>(writes)
    }))
}

fn closed() -> FramingError {
    FramingError::Io(io::ErrorKind::BrokenPipe.into())
}
