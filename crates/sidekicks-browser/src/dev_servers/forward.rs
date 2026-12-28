//! Windows can share one local listener among several tabs viewing the same guest server.
//! The final tab drops the listener and every connection, including long-lived `WebSockets`.

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::loopback::NetworkingMode;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::discovery::Endpoint;

/// Weak entries share a bound port without prolonging its lifetime.
#[derive(Default)]
pub(super) struct Forwards {
    active: Mutex<Vec<(WslPlace, Weak<Route>)>>,
}

/// A live page's original server and the address Chromium reaches.
pub(super) struct Route {
    pub(super) endpoint: Endpoint,
    pub(super) address: SocketAddr,
    guest: Option<GuestRoute>,
}

struct GuestRoute {
    ended: CancellationToken,
    accepted: Arc<Notify>,
    forwarded: bool,
    task: AbortOnDropHandle<()>,
}

impl Route {
    /// The first committed page starts the guest hold. Further tabs share it.
    pub(super) fn accept(&self) {
        if let Some(guest) = &self.guest {
            guest.accepted.notify_one();
        }
    }

    /// A failed listener or disconnected guest no longer has a usable address.
    pub(super) fn running(&self) -> bool {
        self.guest
            .as_ref()
            .is_none_or(|guest| !guest.ended.is_cancelled() && !guest.task.is_finished())
    }
}

impl Forwards {
    /// Reuses an active forward or reserves the address while excluding a competing open.
    pub(super) async fn route(
        &self,
        guest: Option<(&WslPlace, CancellationToken)>,
        endpoint: Endpoint,
        mode: Option<NetworkingMode>,
        spawner: &Spawner,
        stop: &CancellationToken,
    ) -> io::Result<Arc<Route>> {
        let Some((place, ended)) = guest else {
            return Ok(Arc::new(Route {
                address: endpoint.address,
                endpoint,
                guest: None,
            }));
        };
        let mut active = self.active.lock().await;
        if ended.is_cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        // Old tabs may still use the original direct address after a later open
        // needed a forward. Keep both reserved until their own last tabs close.
        active.retain(|(_, route)| route.strong_count() > 0);
        let mut occupied = HashSet::new();
        let mut direct = None;
        for (owner, weak) in active.iter() {
            let Some(route) = weak.upgrade() else {
                continue;
            };
            occupied.insert(route.address);
            if owner == place && route.endpoint == endpoint && route.running() {
                if route.guest.as_ref().is_some_and(|guest| guest.forwarded) {
                    return Ok(route);
                }
                direct = Some(route);
            }
        }
        let listener = endpoint
            .reserve_forward(&occupied, mode, direct.is_some())
            .await?;
        if ended.is_cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if listener.is_none()
            && let Some(route) = direct
        {
            return Ok(route);
        }
        let address = match &listener {
            Some(listener) => listener.local_addr()?,
            None => endpoint.loopback(),
        };
        let forwarded = listener.is_some();
        let accepted = Arc::new(Notify::new());
        let ready = Arc::clone(&accepted);
        let stop = stop.clone();
        let spawner = spawner.clone();
        let distribution = place.clone();
        let disconnected = ended.clone();
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let hold = async {
                ready.notified().await;
                endpoint.hold(&spawner, &distribution, &disconnected).await
            };
            let carry = async {
                match listener {
                    Some(listener) => {
                        forward(listener, &spawner, &distribution, endpoint, &disconnected).await
                    }
                    None => std::future::pending().await,
                }
            };
            let result = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = disconnected.cancelled() => return,
                result = hold => result,
                result = carry => result,
            };
            if let Err(error) = result {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Preview's local route stopped"
                );
            }
        }));
        let route = Arc::new(Route {
            address,
            endpoint,
            guest: Some(GuestRoute {
                ended,
                accepted,
                forwarded,
                task,
            }),
        });
        active.push((place.clone(), Arc::downgrade(&route)));
        Ok(route)
    }
}

async fn forward(
    listener: TcpListener,
    spawner: &Spawner,
    place: &WslPlace,
    endpoint: Endpoint,
    ended: &CancellationToken,
) -> io::Result<()> {
    let mut clients: JoinSet<io::Result<()>> = JoinSet::new();
    loop {
        tokio::select! {
            Some(answer) = clients.join_next() => {
                if let Err(error) = answer.map_err(io::Error::other).and_then(std::convert::identity) {
                    tracing::debug!(error=&error as &dyn std::error::Error,
                        "Preview's local connection ended");
                }
            }
            accepted = listener.accept(), if clients.len() < 128 => {
                let (mut socket, peer) = accepted?;
                if !peer.ip().is_loopback() {
                    continue;
                }
                let spawner = spawner.clone();
                let place = place.clone();
                let ended = ended.clone();
                clients.spawn(async move {
                    socket.set_nodelay(true)?;
                    let mut guest = ended
                        .run_until_cancelled(endpoint.connect(&spawner, &place))
                        .await
                        .ok_or(io::ErrorKind::NotConnected)??;
                    if ended.is_cancelled() {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                    tokio::io::copy_bidirectional(&mut socket, &mut guest).await?;
                    Ok::<_, io::Error>(())
                });
            }
        }
    }
}
