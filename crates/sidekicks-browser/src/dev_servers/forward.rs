//! Windows can share one local listener among several tabs viewing the same guest server.
//! The final tab drops the listener and every connection, including long-lived `WebSockets`.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl;
use sidekicks_platforms::wsl::loopback::NetworkingMode;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::discovery::Endpoint;

/// Weak entries share a bound port without prolonging its lifetime.
#[derive(Default)]
pub(super) struct Forwards {
    active: Mutex<HashMap<(WslPlace, Endpoint), Weak<Route>>>,
}

/// A live page's original server and the address Chromium reaches.
pub(super) struct Route {
    pub(super) endpoint: Endpoint,
    pub(super) address: SocketAddr,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Route {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Route {
    /// A failed listener no longer has a usable address.
    pub(super) fn running(&self) -> bool {
        self.task.as_ref().is_none_or(|task| !task.is_finished())
    }
}

impl Forwards {
    /// Reuses an active forward or reserves the address while excluding a competing open.
    pub(super) async fn route(
        &self,
        place: Option<&WslPlace>,
        endpoint: Endpoint,
        mode: Option<NetworkingMode>,
        spawner: &Spawner,
        stop: &CancellationToken,
    ) -> io::Result<Arc<Route>> {
        let Some(place) = place else {
            return Ok(Arc::new(Route {
                address: endpoint.address,
                endpoint,
                task: None,
            }));
        };
        let mut active = self.active.lock().await;
        active.retain(|_, route| route.strong_count() > 0);
        let key = (place.clone(), endpoint);
        let existing = active
            .get(&key)
            .and_then(Weak::upgrade)
            .filter(|route| route.running());
        if let Some(route) = &existing
            && route.task.is_some()
        {
            return Ok(Arc::clone(route));
        }
        let ended = wsl::server_disconnect(spawner, place).ok_or(io::ErrorKind::NotConnected)?;
        let occupied = active
            .iter()
            .filter_map(|(other, route)| {
                let route = route.upgrade()?;
                (other != &key && route.running()).then_some(route.address)
            })
            .collect();
        let mut route = Route {
            address: endpoint.loopback(),
            endpoint,
            task: None,
        };
        let listener = endpoint.reserve_forward(&occupied, mode).await?;
        if ended.is_cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if let Some(listener) = listener {
            route.address = listener.local_addr()?;
            let stop = stop.clone();
            let spawner = spawner.clone();
            let distribution = place.clone();
            route.task = Some(tokio::spawn(async move {
                let result = tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = ended.cancelled() => return,
                    result = forward(listener, &spawner, &distribution, endpoint) => result,
                };
                if let Err(error) = result {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Preview's local listener stopped"
                    );
                }
            }));
        } else if let Some(route) = existing {
            // Keep the same weak entry for all pages using WSL's verified route.
            return Ok(route);
        }
        let route = Arc::new(route);
        active.insert(key, Arc::downgrade(&route));
        Ok(route)
    }
}

async fn forward(
    listener: TcpListener,
    spawner: &Spawner,
    place: &WslPlace,
    endpoint: Endpoint,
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
                if !peer.ip().is_loopback() {continue;}
                let spawner = spawner.clone();
                let place = place.clone();
                clients.spawn(async move {
                    socket.set_nodelay(true)?;
                    let mut guest = endpoint.connect(&spawner, &place).await?;
                    tokio::io::copy_bidirectional(&mut socket,&mut guest).await?;
                    Ok::<_,io::Error>(())
                });
            }
        }
    }
}
