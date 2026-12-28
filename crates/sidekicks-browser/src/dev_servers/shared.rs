//! A shared port names no project. Resolve it against one complete scan of the host and
//! all serving guests. Listing and dialing use the same selection, even with no page open.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WindowsPlace, WslPlace};
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_std::mutex_lock::lock;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{Browser, Discovery, Endpoint, PageLink, Projects};

/// Only a socket address, process identity and optional display name cross the guest channel.
/// The place always comes from the channel that answered, never the payload.
#[derive(Serialize, Deserialize)]
pub(super) struct Listener {
    pub(super) address: SocketAddr,
    pub(super) identity: Option<(u32, u64)>,
    pub(super) framework: Option<NonEmptyText>,
}

/// A resolved native or guest loopback socket on a Windows host.
#[derive(Clone)]
pub struct SharedListener {
    endpoint: Endpoint,
    place: Place,
    spawner: Spawner,
    running: watch::Receiver<Vec<WslPlace>>,
}

impl SharedListener {
    /// The location to compare against the grant before opening.
    pub fn place(&self) -> &Place {
        &self.place
    }

    /// Hand over only the stream to the selected listener. A failed check or dial is final.
    pub async fn connect(&self) -> io::Result<Either<TcpStream, wsl::WslStream>> {
        self.check_places()?;
        let stream = match &self.place {
            Place::Windows(_) => {
                let stream = self.endpoint.connect_native().await?;
                stream.set_nodelay(true)?;
                Either::Left(stream)
            }
            Place::Wsl(place) => Either::Right(self.endpoint.connect(&self.spawner, place).await?),
        };
        self.check_places()?;
        Ok(stream)
    }

    fn check_places(&self) -> io::Result<()> {
        if self.running.has_changed().unwrap_or(true) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
}

/// A listening port's location and optional name for the shared-ports list.
pub struct PortListening {
    /// The listening program when recognized.
    pub framework: Option<NonEmptyText>,
    selected: Option<SharedListener>,
    hold: Option<AbortOnDropHandle<()>>,
}

impl PortListening {
    /// Absent on a single-place host.
    pub fn place(&self) -> Option<&Place> {
        self.selected.as_ref().map(SharedListener::place)
    }

    /// A change in serving guests invalidates the uniqueness proof.
    pub fn current(&self) -> bool {
        self.selected
            .as_ref()
            .is_none_or(|target| target.check_places().is_ok())
    }

    /// A new registration must obtain its own reading before taking a hold.
    pub fn release(&mut self) {
        self.hold = None;
    }

    /// Called only after the grant owner accepts this exact place. An unchanged
    /// listener keeps its existing stream between scans and between connections.
    pub fn keep_serving(&mut self, previous: Option<&mut Self>, stop: &CancellationToken) {
        let Some(target) = &self.selected else { return };
        let Place::Wsl(place) = &target.place else {
            return;
        };
        if stop.is_cancelled() || target.check_places().is_err() {
            return;
        }
        if let Some(previous) = previous
            && previous.selected.as_ref().is_some_and(|prior| {
                prior.endpoint == target.endpoint
                    && prior.place == target.place
                    && prior.check_places().is_ok()
            })
            && previous
                .hold
                .as_ref()
                .is_some_and(|hold| !hold.is_finished())
        {
            self.hold = previous.hold.take();
            return;
        }
        let Some(ended) = wsl::server_disconnect(&target.spawner, place) else {
            return;
        };
        let endpoint = target.endpoint;
        let spawner = target.spawner.clone();
        let place = place.clone();
        let mut serving = target.running.clone();
        let stop = stop.clone();
        self.hold = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            tokio::select! {
                biased;
                () = stop.cancelled() => {}
                () = ended.cancelled() => {}
                _ = serving.changed() => {}
                result = endpoint.hold(&spawner, &place, &ended) => {
                    if let Err(error) = result {
                        tracing::debug!(%error, "The shared listener stopped serving");
                    }
                }
            }
        })));
    }
}

/// The list instance and its complete current reading, never deltas from different places.
pub type PortListeningSink =
    Arc<dyn Fn(Arc<[Port]>, HashMap<Port, PortListening>) -> BoxFuture<'static, ()> + Send + Sync>;

struct Follow {
    listed: watch::Receiver<Arc<[Port]>>,
    stop: CancellationToken,
    publish: PortListeningSink,
}

type PlaceListeners = (Option<WslPlace>, Vec<Listener>);
type Requests = HashMap<Port, watch::Sender<Option<SharedListener>>>;

#[derive(Default)]
pub(super) struct SharedPorts {
    follow: Mutex<Option<Follow>>,
    pending: Mutex<Requests>,
}

pub(super) struct ScanPlan {
    follow: Option<(Arc<[Port]>, PortListeningSink)>,
    pending: Requests,
    running: watch::Receiver<Vec<WslPlace>>,
    pub(super) ports: HashSet<Port>,
}

impl Discovery {
    /// Coalesce waiting opens and the current list into one scan per serving place.
    pub(super) fn plan(&self, projects: &mut Projects) -> ScanPlan {
        let follow = lock(&self.shared.follow).as_ref().and_then(|follow| {
            let listed = follow.listed.borrow().clone();
            (!follow.stop.is_cancelled() && !listed.is_empty())
                .then(|| (listed, Arc::clone(&follow.publish)))
        });
        let mut pending = std::mem::take(&mut *lock(&self.shared.pending));
        pending.retain(|_, sender| sender.receiver_count() != 0);
        let mut ports: HashSet<_> = pending.keys().copied().collect();
        if let Some((listed, _)) = &follow {
            ports.extend(listed.iter().copied());
        }
        let running = wsl::running_distributions(&self.spawner);
        if !ports.is_empty() {
            projects.entry(None).or_default();
            for place in running.borrow().iter() {
                projects.entry(Some(place.clone())).or_default();
            }
        }
        ScanPlan {
            follow,
            pending,
            running,
            ports,
        }
    }
}

impl ScanPlan {
    pub(super) fn following(&self) -> bool {
        self.follow.is_some()
    }

    /// A missing guest read or a changed set of guests cannot establish uniqueness.
    pub(super) async fn publish(self, spawner: &Spawner, scans: Option<Vec<PlaceListeners>>) {
        if self.ports.is_empty() {
            return;
        }
        let serving = self.running.borrow().clone();
        let mut selected = HashMap::new();
        let mut ambiguous = HashSet::new();
        if let Some(scans) = scans.filter(|_| {
            serving.iter().all(|place| wsl::is_live(spawner, place))
                && !self.running.has_changed().unwrap_or(true)
        }) {
            for (place, mut rows) in scans {
                // Within one place prefer IPv6 as on the native dial.
                rows.sort_unstable_by_key(|row| (row.address.is_ipv4(), row.address, row.identity));
                for row in rows {
                    let Some(port) = Port::new(row.address.port()) else {
                        continue;
                    };
                    if !self.ports.contains(&port) || !Endpoint::shared_address(row.address) {
                        continue;
                    }
                    if let Some((other, _)) = selected.get(&port) {
                        if other != &place {
                            ambiguous.insert(port);
                        }
                    } else {
                        selected.insert(port, (place.clone(), row));
                    }
                }
            }
        }
        let mut readings = HashMap::new();
        for (port, (guest, row)) in selected {
            if ambiguous.contains(&port) {
                continue;
            }
            let selected = if wsl::is_host(spawner) {
                let Some((process, started)) = row.identity else {
                    continue;
                };
                let endpoint = Endpoint {
                    address: row.address,
                    process,
                    started,
                };
                if !endpoint.is_valid() {
                    continue;
                }
                let place = guest.map_or(Place::Windows(WindowsPlace::Value), Place::Wsl);
                let listener = SharedListener {
                    endpoint,
                    place,
                    spawner: spawner.clone(),
                    running: self.running.clone(),
                };
                if let Some(request) = self.pending.get(&port) {
                    request.send_replace(Some(listener.clone()));
                }
                Some(listener)
            } else {
                None
            };
            readings.insert(
                port,
                PortListening {
                    selected,
                    framework: row.framework,
                    hold: None,
                },
            );
        }
        drop(self.pending);
        if let Some((listed, publish)) = self.follow {
            publish(listed, readings).await;
        }
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// Observe only already serving guests on a configured host.
    pub fn serving_guests(&self) -> Option<watch::Receiver<Vec<WslPlace>>> {
        let spawner = &self.inner.discovery.spawner;
        wsl::is_host(spawner).then(|| wsl::running_distributions(spawner))
    }

    /// The list wakes the existing discovery loop. It does not start a guest or probe HTTP.
    pub fn follow_listeners(
        &self,
        mut listed: watch::Receiver<Arc<[Port]>>,
        stop: CancellationToken,
        publish: PortListeningSink,
    ) {
        let discovery = &self.inner.discovery;
        {
            let mut follow = lock(&discovery.shared.follow);
            if stop.is_cancelled() {
                return;
            }
            *follow = Some(Follow {
                listed: listed.clone(),
                stop: stop.clone(),
                publish,
            });
        }
        let browser = self.clone();
        tokio::spawn(async move {
            let discovery = &browser.inner.discovery;
            loop {
                if !listed.borrow_and_update().is_empty() {
                    discovery.wake.notify_one();
                }
                tokio::select! {
                    () = discovery.stop.cancelled() => break,
                    () = stop.cancelled() => break,
                    result = listed.changed() => if result.is_err() { break },
                }
            }
        });
    }

    /// Request one current scan on a multi-place host. Concurrent opens share that scan.
    /// A single-place host keeps its ordinary direct loopback dial.
    pub async fn shared_listener(&self, port: Port) -> io::Result<Option<SharedListener>> {
        let discovery = &self.inner.discovery;
        if !wsl::is_host(&discovery.spawner) {
            return Ok(None);
        }
        let mut request = lock(&discovery.shared.pending)
            .entry(port)
            .or_insert_with(|| watch::Sender::new(None))
            .subscribe();
        discovery.wake.notify_one();
        discovery
            .stop
            .run_until_cancelled(request.changed())
            .await
            .and_then(Result::ok)
            .and_then(|()| request.borrow().clone())
            .map(Some)
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }
}
