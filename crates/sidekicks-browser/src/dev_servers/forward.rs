//! Windows can share one local listener among several tabs viewing the same guest server.
//! The final tab drops the listener and every connection, including long-lived `WebSockets`.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::loopback;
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
        if let Some(route) = active.get(&key).and_then(Weak::upgrade)
            && route.task.is_some()
            && route.running()
        {
            return Ok(route);
        }
        let mut route = Route {
            address: endpoint.address,
            endpoint,
            task: None,
        };
        if let Some(listener) = loopback::reserve_forward(endpoint.address).await? {
            route.address = listener.local_addr()?;
            let stop = stop.clone();
            let spawner = spawner.clone();
            let distribution = place.clone();
            route.task = Some(tokio::spawn(async move {
                if let Some(Err(error)) = stop
                    .run_until_cancelled(forward(
                        listener,
                        &spawner,
                        &distribution,
                        endpoint.address,
                    ))
                    .await
                {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Preview's local listener stopped"
                    );
                }
            }));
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
    address: SocketAddr,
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
                    let mut guest = loopback::open(&spawner,&place,Some(address.ip()),address.port()).await?;
                    tokio::io::copy_bidirectional(&mut socket,&mut guest).await?;
                    Ok::<_,io::Error>(())
                });
            }
        }
    }
}
