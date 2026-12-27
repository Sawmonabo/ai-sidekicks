//! A browser is a TLS byte stream on one specific machine outlet. It never
//! occupies a device slot, receives an account grant or supplies a route id.

use std::collections::HashMap;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use axum::extract::ws::Message;
use bytes::Bytes;
use sidekicks_contracts::preview::port::{PORT_TUNNEL_CHUNK, PORT_TUNNEL_WINDOW};
use sidekicks_contracts::relay::forwarding::{Body, Envelope, PORT_ROUTE_LIMIT, Route};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::{MAX_SILENCE, Outlet};

/// Response queues are shared only by clones of this incarnation's outlet.
#[derive(Clone, Default)]
pub(super) struct Ports(Arc<Mutex<HashMap<Route, mpsc::Sender<Bytes>>>>);

impl Ports {
    /// Register before announcing the connection so the first response cannot race it.
    fn register(&self, route: Route) -> Option<mpsc::Receiver<Bytes>> {
        let mut routes = lock(&self.0);
        if routes.len() >= PORT_ROUTE_LIMIT || routes.contains_key(&route) {
            return None;
        }
        let (sender, receiver) = mpsc::channel(PORT_TUNNEL_WINDOW / PORT_TUNNEL_CHUNK);
        routes.insert(route, sender);
        Some(receiver)
    }

    /// A slow tab cannot hold the machine reader or pass a gap in a TLS stream.
    /// Dropping its sender closes the connection after any earlier bytes drain.
    pub(super) fn deliver(&self, route: Route, bytes: Bytes) {
        let mut routes = lock(&self.0);
        if let Some(sender) = routes.get(&route)
            && (bytes.len() > PORT_TUNNEL_CHUNK || sender.try_send(bytes).is_err())
        {
            routes.remove(&route);
        }
    }

    /// Retire the sender so the browser drains its final TLS records.
    pub(super) fn close(&self, route: Route) {
        lock(&self.0).remove(&route);
    }
}

impl Outlet {
    /// A replacement, permission change or disconnect cancels both directions
    /// immediately, even if the machine or browser is backpressured.
    pub(crate) async fn forward_port(
        &self,
        port: NonZeroU16,
        first: Vec<u8>,
        mut client: TcpStream,
    ) {
        let open = Envelope::open_port(port);
        let route = open.route;
        let Some(mut replies) = self.ports.register(route) else {
            return;
        };
        let mut closed = self.end.subscribe();
        let (mut read, mut write) = client.split();
        let upstream = async {
            if !self.port_message(open).await {
                return;
            }
            let first = Bytes::from(first);
            for offset in (0..first.len()).step_by(PORT_TUNNEL_CHUNK) {
                let data = first.slice(offset..first.len().min(offset + PORT_TUNNEL_CHUNK));
                if !self
                    .port_message(Envelope {
                        route,
                        body: Body::Data(data),
                    })
                    .await
                {
                    return;
                }
            }
            let mut chunk = vec![0; PORT_TUNNEL_CHUNK];
            while let Ok(len) = read.read(&mut chunk).await {
                if len == 0
                    || !self
                        .port_message(Envelope {
                            route,
                            body: Body::Data(Bytes::copy_from_slice(&chunk[..len])),
                        })
                        .await
                {
                    break;
                }
            }
        };
        let downstream = async {
            while let Some(data) = replies.recv().await {
                if !matches!(
                    timeout(MAX_SILENCE, write.write_all(&data)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        };
        tokio::select! {
            biased;
            _ = closed.wait_for(Option::is_some) => {}
            () = self.messages.closed() => {}
            () = downstream => {}
            () = upstream => {}
        }
        self.ports.close(route);
        // Keep the terminal frame ordered behind earlier data even while the
        // socket drains. A disconnected writer cancels this send.
        if self.end.borrow().is_none() {
            self.port_message(Envelope {
                route,
                body: Body::Close(None),
            })
            .await;
        }
    }

    /// Share the ordered machine writer with authenticated channels.
    async fn port_message(&self, message: Envelope) -> bool {
        let Ok(bytes) = message.encode() else {
            return false;
        };
        self.messages.send(Message::Binary(bytes)).await.is_ok()
    }
}
