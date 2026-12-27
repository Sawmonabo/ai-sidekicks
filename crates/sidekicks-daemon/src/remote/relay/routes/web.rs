//! A native relay's port route is TLS all the way to the machine. Its bytes
//! never enter the device handshake, presence registry or JSON-RPC gateway.

use std::num::NonZeroU16;
use std::sync::Arc;

use bytes::Bytes;
use sidekicks_contracts::preview::port::{PORT_TUNNEL_CHUNK, PORT_TUNNEL_WINDOW};
use sidekicks_contracts::relay::forwarding::{Body, PORT_ROUTE_LIMIT, Route};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex, split};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use super::{Outgoing, Routes};

/// Removing a route or dropping its socket also drops the TLS task and its I/O.
pub(super) struct Stream {
    input: mpsc::Sender<Bytes>,
    _owner: AbortOnDropHandle<()>,
}

impl Routes {
    /// Only an exact zone on this listening connection can start a web request.
    pub(super) fn open_web(&mut self, route: Route, port: NonZeroU16) -> Option<Body> {
        let Some(ports) = &self.ports else {
            return Some(Body::Close(None));
        };
        if self.web.len() >= PORT_ROUTE_LIMIT {
            return Some(Body::Close(None));
        }
        let ports = Arc::clone(ports);
        let writes = self.writes.clone();
        let (input, incoming) = mpsc::channel(PORT_TUNNEL_WINDOW / PORT_TUNNEL_CHUNK);
        let (service, transport) = duplex(PORT_TUNNEL_CHUNK);
        let task = tokio::spawn(async move {
            tokio::join!(
                ports.serve_web(port, service),
                forward(route, transport, incoming, &writes)
            );
            let _closed = writes.send(Outgoing::Web { route, bytes: None }).await;
        });
        self.web.insert(
            route,
            Stream {
                input,
                _owner: AbortOnDropHandle::new(task),
            },
        );
        None
    }

    /// A queued response after cancellation must never reach another route.
    pub(in crate::remote::relay) fn web_reply(
        &mut self,
        route: Route,
        bytes: Option<Bytes>,
    ) -> Option<Body> {
        match bytes {
            Some(data) => self.web.contains_key(&route).then_some(Body::Data(data)),
            None => self.web.remove(&route).map(|_| Body::Close(None)),
        }
    }
}

impl Stream {
    /// A blocked web request cannot stop the machine socket draining other routes.
    pub(super) fn deliver(&self, bytes: Bytes) -> bool {
        bytes.len() <= PORT_TUNNEL_CHUNK && self.input.try_send(bytes).is_ok()
    }
}

/// Drain all response bytes before sending Close, even when the TLS handler
/// finishes with a final alert while the client is still uploading.
async fn forward(
    route: Route,
    stream: DuplexStream,
    mut incoming: mpsc::Receiver<Bytes>,
    writes: &mpsc::Sender<Outgoing>,
) {
    let (mut read, mut write) = split(stream);
    let inbound = async {
        while let Some(data) = incoming.recv().await {
            if write.write_all(&data).await.is_err() {
                break;
            }
        }
    };
    let outbound = async {
        let mut chunk = vec![0; PORT_TUNNEL_CHUNK];
        while let Ok(len) = read.read(&mut chunk).await {
            if len == 0 {
                break;
            }
            let bytes = Bytes::copy_from_slice(&chunk[..len]);
            if writes
                .send(Outgoing::Web {
                    route,
                    bytes: Some(bytes),
                })
                .await
                .is_err()
            {
                break;
            }
        }
    };
    tokio::pin!(outbound);
    tokio::select! {
        () = inbound => outbound.await,
        () = &mut outbound => {}
    }
}
