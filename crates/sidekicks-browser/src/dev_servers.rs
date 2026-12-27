//! A single discovery loop serves the active session views and pages that hold a local route.
//! One read per place shares process inspection and HTTP probes across projects.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::{StreamExt as _, stream};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::preview::dev_server::PreviewDevServerListFrame;
use sidekicks_contracts::preview::page::{
    PreviewPage, PreviewPageId, PreviewPageListFrame, PreviewPageRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::cdp::{Commands, Result};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Session;

mod discovery;
mod forward;

use discovery::{Candidate, Endpoint, Scope};
pub use discovery::{ReadListeners, serve};
use forward::{Forwards, Route};

/// A native socket from the latest scan. It need not serve HTTP or belong to a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeListener {
    /// Original bind, before wildcard resolution.
    pub address: SocketAddr,
    /// Recognized from the listener's process when available.
    pub framework: Option<&'static str>,
}

struct SharedPorts {
    listed: watch::Receiver<Vec<Port>>,
    stop: CancellationToken,
}

type Roots = dyn Fn(&SessionId) -> (Vec<TerminalId>, Vec<u32>) + Send + Sync;
type Projects = HashMap<Option<WslPlace>, Vec<(Observation, Scope)>>;

/// A replacement listener with the same port must not inherit the previous server's tab.
#[derive(Clone, Copy)]
pub(crate) struct Tracked {
    endpoint: Option<Endpoint>,
    port: Port,
}

struct Observation {
    session: Arc<Session>,
    tracked: Vec<(PreviewPageId, Tracked)>,
}

/// The latest scan, absent before the first read and replaced after a failed read recovers.
pub type ServerReading = Option<std::result::Result<PreviewDevServerListFrame, io::ErrorKind>>;

/// The places being watched and the connections shared across the browser hosts.
pub(crate) struct Discovery {
    roots: OnceLock<Box<Roots>>,
    shared: Mutex<Option<SharedPorts>>,
    listeners: watch::Sender<Vec<NativeListener>>,
    forwards: Forwards,
    wake: Notify,
    spawner: Spawner,
    stop: CancellationToken,
}

/// Reading and port ownership for one session. Only live views hold a route.
pub(crate) struct Servers {
    updates: watch::Sender<ServerReading>,
    known: Mutex<Vec<Candidate>>,
    routes: Mutex<HashMap<PreviewPageId, Arc<Route>>>,
}

impl Default for Servers {
    fn default() -> Self {
        Self {
            updates: watch::channel(None).0,
            known: Mutex::default(),
            routes: Mutex::default(),
        }
    }
}

impl Servers {
    /// True while a subscription or a live local page needs the next scan.
    pub(crate) fn active(&self) -> bool {
        self.updates.receiver_count() != 0 || !lock(&self.routes).is_empty()
    }

    /// Drops routes when a tab disappears, is released or leaves its server.
    pub(crate) fn retain(&self, frame: &mut PreviewPageListFrame) {
        let mut routes = lock(&self.routes);
        routes.retain(|id, route| {
            let Some(page) = frame.pages.iter_mut().find(|page| page.page_id == *id) else {
                return false;
            };
            if page.released {
                return false;
            }
            let matches = route.matches(page);
            page.dev_server_port = matches.then(|| route.port());
            matches
        });
    }

    fn tracked(&self, frame: &PreviewPageListFrame) -> Vec<(PreviewPageId, Tracked)> {
        let routes = lock(&self.routes);
        frame
            .pages
            .iter()
            .filter_map(|page| {
                let port = page.dev_server_port?;
                let endpoint = routes.get(&page.page_id).map(|route| route.endpoint);
                (page.released || endpoint.is_some())
                    .then(|| (page.page_id.clone(), Tracked { endpoint, port }))
            })
            .collect()
    }

    /// Rechecks the tab under its command lock before disposing the view.
    pub(crate) fn stopped(&self, page: &PreviewPage, expected: Tracked) -> bool {
        if page.dev_server_port != Some(expected.port) {
            return false;
        }
        let routes = lock(&self.routes);
        let current = routes.get(&page.page_id);
        match expected.endpoint {
            Some(endpoint) => current.is_some_and(|route| {
                route.endpoint == endpoint
                    && (!route.running()
                        || !lock(&self.known)
                            .iter()
                            .any(|server| server.endpoint == endpoint && server.reachable()))
            }),
            None => {
                page.released
                    && current.is_none()
                    && !lock(&self.known).iter().any(|server| {
                        server.reachable() && server.endpoint.address.port() == expected.port.get()
                    })
            }
        }
    }

    fn failed(&self, kind: io::ErrorKind) {
        self.updates.send_replace(Some(Err(kind)));
    }

    fn publish(&self, candidates: Vec<Candidate>) {
        let mut servers: Vec<_> = candidates
            .iter()
            .filter_map(|candidate| candidate.server.clone())
            .collect();
        servers.sort_by_key(|server| (server.port.get(), !server.started_here));
        servers.dedup_by_key(|server| server.port);
        *lock(&self.known) = candidates;
        let frame = Ok(PreviewDevServerListFrame(servers));
        self.updates.send_if_modified(|latest| {
            if latest.as_ref() == Some(&frame) {
                return false;
            }
            *latest = Some(frame);
            true
        });
    }
}

impl Route {
    fn port(&self) -> Port {
        Port::new(self.endpoint.address.port()).expect("a nonzero listener port")
    }

    fn matches(&self, page: &PreviewPage) -> bool {
        Url::parse(page.address.as_str()).is_ok_and(|url| {
            local_address(&url).is_some_and(|(ip, port)| {
                port.get() == self.address.port() && ip.is_none_or(|ip| ip == self.address.ip())
            })
        })
    }
}

impl Discovery {
    /// Starts idle until the first project view opens.
    pub(crate) fn new(spawner: Spawner, stop: CancellationToken) -> Self {
        Self {
            spawner,
            stop,
            roots: OnceLock::new(),
            shared: Mutex::new(None),
            listeners: watch::Sender::new(Vec::new()),
            wake: Notify::new(),
            forwards: Forwards::default(),
        }
    }

    fn listed(&self) -> Vec<Port> {
        lock(&self.shared)
            .as_ref()
            .filter(|shared| !shared.stop.is_cancelled())
            .map_or_else(Vec::new, |shared| shared.listed.borrow().clone())
    }

    async fn scan(
        &self,
        place: Option<&WslPlace>,
        scopes: Vec<Scope>,
        observing: bool,
    ) -> io::Result<Vec<Vec<Candidate>>> {
        let request = ReadListeners(scopes);
        let Some(place) = place else {
            let observation = observing.then(|| discovery::NativeScan {
                ports: self.listed().into_iter().collect(),
                readings: self.listeners.clone(),
            });
            if request.0.is_empty()
                && observation
                    .as_ref()
                    .is_none_or(|view| view.ports.is_empty())
            {
                return Ok(Vec::new());
            }
            return request.read(false, observation).await;
        };
        let groups: Vec<Vec<Candidate>> = if observing {
            let Some(groups) = tokio::time::timeout(
                Duration::from_secs(30),
                wsl::request_if_running(&self.spawner, place, &request),
            )
            .await??
            else {
                return Ok(vec![Vec::new(); request.0.len()]);
            };
            groups
        } else {
            wsl::request(&self.spawner, place, &request).await?
        };
        if groups.len() != request.0.len()
            || groups.iter().flatten().any(|candidate| !candidate.valid())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(groups)
    }

    fn scope(&self, session: &Session, folder: SessionWorkingFolder) -> (Option<WslPlace>, Scope) {
        let (terminals, roots) = self.roots.get().map_or_default(|roots| roots(&session.id));
        let place = match folder.place {
            Some(Place::Wsl(place)) => Some(place),
            Some(Place::Windows(_)) | None => None,
        };
        let mut folders = Vec::new();
        if let Some(project) = folder
            .repository
            .filter(|repository| repository.is_project())
        {
            folders.push(project.repository_root);
            folders.extend(project.checkout_root);
            folders.extend(folder.working_folder);
        }
        let known = lock(&session.servers.known).clone();
        (
            place,
            Scope {
                folders,
                roots,
                terminals,
                requested: Vec::new(),
                known,
            },
        )
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// Attaches the live process registries once the daemon has started its shell table.
    pub fn follow_processes(
        &self,
        roots: impl Fn(&SessionId) -> (Vec<TerminalId>, Vec<u32>) + Send + Sync + 'static,
    ) {
        if self.inner.discovery.roots.set(Box::new(roots)).is_err() {
            return;
        }
        let browser = self.clone();
        tokio::spawn(async move {
            let discovery = &browser.inner.discovery;
            let mut active = false;
            loop {
                tokio::select! {
                    ()=discovery.stop.cancelled()=>break,
                    ()=discovery.wake.notified()=>{},
                    ()=tokio::time::sleep(Duration::from_secs(2)),if active=>{},
                }
                let Some(running) = discovery.stop.run_until_cancelled(browser.discover()).await
                else {
                    break;
                };
                active = running;
            }
        });
    }

    /// Shares native readings from the existing discovery loop with the one active shared-port
    /// list. Only listed ports need a scan when no project is being observed.
    pub fn follow_listeners(
        &self,
        mut listed: watch::Receiver<Vec<Port>>,
        stop: CancellationToken,
        publish: impl Fn(&[Port], &[NativeListener]) + Send + 'static,
    ) {
        let discovery = &self.inner.discovery;
        {
            let mut follow = lock(&discovery.shared);
            if stop.is_cancelled() {
                return;
            }
            *follow = Some(SharedPorts {
                listed: listed.clone(),
                stop: stop.clone(),
            });
        }
        let mut readings = discovery.listeners.subscribe();
        // Release the ports reader before publishing. The sink may lock the owner of its sender.
        let current = listed.borrow_and_update().clone();
        if !current.is_empty() {
            publish(&current, &readings.borrow_and_update());
            discovery.wake.notify_one();
        }
        let browser = self.clone();
        tokio::spawn(async move {
            let discovery = &browser.inner.discovery;
            loop {
                tokio::select! {
                    biased;
                    () = discovery.stop.cancelled() => break,
                    () = stop.cancelled() => break,
                    result = listed.changed() => {
                        if result.is_err() {
                            break;
                        }
                        let current = listed.borrow_and_update().clone();
                        publish(&current, &readings.borrow_and_update());
                        discovery.wake.notify_one();
                    }
                    result = readings.changed() => {
                        if result.is_err() {
                            break;
                        }
                        let current = listed.borrow().clone();
                        if !current.is_empty() {
                            publish(&current, &readings.borrow_and_update());
                        }
                    }
                }
            }
        });
    }

    /// Subscribes to the newest complete list. A chat needs no process or network reads.
    pub async fn subscribe_servers(&self, id: SessionId) -> Result<watch::Receiver<ServerReading>> {
        let session = self.inner.pages.session(id).await?;
        let mut reader = session.servers.updates.subscribe();
        if self.folder(id).await?.shape == SessionShape::Chat {
            session.servers.publish(Vec::new());
        } else {
            self.inner.discovery.wake.notify_one();
        }
        if !reader
            .borrow()
            .as_ref()
            .is_some_and(std::result::Result::is_err)
        {
            reader.mark_changed();
        }
        Ok(reader)
    }

    async fn folder(&self, id: SessionId) -> Result<SessionWorkingFolder> {
        self.inner
            .pages
            .pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                Ok(read_working_folder(connection, &id)?)
            })
            .await
    }

    async fn discover(&self) -> bool {
        let mut projects = Projects::new();
        let mut retry = false;
        for session in self.inner.pages.loaded() {
            if !session.servers.active() {
                continue;
            }
            let folder = match self.folder(session.id).await {
                Ok(folder) => folder,
                Err(error) => {
                    if matches!(
                        error.downcast_ref::<WorkingFolderReadError>(),
                        Some(WorkingFolderReadError::Refused(_))
                    ) {
                        lock(&session.servers.routes).clear();
                    } else {
                        retry = true;
                    }
                    session.servers.failed(io::ErrorKind::Other);
                    tracing::warn!(error = error.as_ref(), "Couldn't read Preview's project");
                    continue;
                }
            };
            if folder.shape == SessionShape::Chat && lock(&session.servers.routes).is_empty() {
                continue;
            }
            let (place, mut scope) = self.inner.discovery.scope(&session, folder);
            let mut tracked = session.servers.tracked(&session.updates.borrow());
            // A service restart may precede the guest's reconnect. A released tab has no live
            // forwarding socket to retire and can still restore on the first explicit activation.
            if place
                .as_ref()
                .is_some_and(|place| !wsl::is_live(&self.inner.discovery.spawner, place))
            {
                tracked.retain(|(_, tab)| tab.endpoint.is_some());
            }
            scope
                .requested
                .extend(tracked.iter().map(|(_, tab)| tab.port));
            projects
                .entry(place)
                .or_default()
                .push((Observation { session, tracked }, scope));
        }
        let discovery = &self.inner.discovery;
        if !discovery.listed().is_empty() {
            projects.entry(None).or_default();
        } else if !projects.contains_key(&None) {
            discovery.listeners.send_if_modified(|rows| {
                let changed = !rows.is_empty();
                rows.clear();
                changed
            });
        }
        let running = retry || !projects.is_empty();
        stream::iter(projects)
            .for_each_concurrent(4, |(place, entries)| async move {
                let (sessions, scopes): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
                let groups = match self
                    .inner
                    .discovery
                    .scan(place.as_ref(), scopes, true)
                    .await
                {
                    Ok(groups) => groups,
                    Err(error) => {
                        for observation in sessions {
                            observation.session.servers.failed(error.kind());
                        }
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "Preview couldn't read listening sockets"
                        );
                        return;
                    }
                };
                for (Observation { session, tracked }, candidates) in
                    sessions.into_iter().zip(groups)
                {
                    session.servers.publish(candidates);
                    for (id, expected) in tracked {
                        let stopped = session
                            .updates
                            .borrow()
                            .pages
                            .iter()
                            .find(|page| page.page_id == id)
                            .is_some_and(|page| session.servers.stopped(page, expected));
                        if stopped
                            && let Err(error) = self
                                .close_tab(
                                    PreviewPageRequest {
                                        session_id: session.id,
                                        page_id: id,
                                    },
                                    Some(expected),
                                )
                                .await
                        {
                            tracing::warn!(
                                error = error.as_ref(),
                                "Couldn't close a stopped server's page"
                            );
                        }
                    }
                }
            })
            .await;
        running
    }

    /// Resolves local navigation on the session's side before the browser sees the address.
    pub(crate) async fn destination(
        &self,
        session: &Session,
        mut url: Url,
        requested: Option<Port>,
        discovered: bool,
    ) -> Result<Destination> {
        let Some((ip, displayed)) = local_address(&url) else {
            return Ok(Destination {
                url,
                route: None,
                unreachable: false,
            });
        };
        let discovery = &self.inner.discovery;
        let (place, mut scope) = discovery.scope(session, self.folder(session.id).await?);
        // A reload or a pasted forwarded URL must stay on the original listener,
        // even if a new process has already taken its port in the guest.
        let prior = lock(&session.servers.routes)
            .values()
            .find(|route| {
                !discovered
                    && place.is_some()
                    && route.address.port() == displayed.get()
                    && ip == Some(route.address.ip())
                    && requested.is_none_or(|port| port == route.port())
            })
            .map(|route| route.endpoint);
        let port = requested
            .or_else(|| prior.and_then(|endpoint| Port::new(endpoint.address.port())))
            .unwrap_or(displayed);
        scope.requested.push(port);
        let rows = discovery
            .scan(place.as_ref(), vec![scope], false)
            .await?
            .pop()
            .expect("one session");
        let matching = rows.iter().filter(|candidate| {
            let local = candidate.endpoint.loopback();
            local.port() == port.get()
                && ip.is_none_or(|ip| ip.is_unspecified() || ip == local.ip())
                && candidate.reachable()
                && prior.is_none_or(|endpoint| endpoint == candidate.endpoint)
                && (!discovered || candidate.server.is_some())
        });
        let Some(candidate) = matching.min_by_key(|candidate| {
            let socket = candidate.endpoint.address;
            (
                candidate.server.is_none(),
                !candidate
                    .server
                    .as_ref()
                    .is_some_and(|server| server.started_here),
                socket.is_ipv4(),
                !socket.ip().is_loopback(),
            )
        }) else {
            if requested.is_some() {
                return Err("The dev server is no longer listening.".into());
            }
            // A missing guest listener cannot fall back to a Windows process on the same port.
            return Ok(Destination {
                url,
                route: None,
                unreachable: place.is_some(),
            });
        };
        if candidate.server.is_none() && place.is_none() && requested.is_none() {
            return Ok(Destination {
                url,
                route: None,
                unreachable: false,
            });
        }
        let route = discovery
            .forwards
            .route(
                place.as_ref(),
                candidate.endpoint,
                &discovery.spawner,
                &discovery.stop,
            )
            .await?;
        let ambiguous = ip.is_none()
            && rows.iter().any(|row| {
                row.endpoint.address.port() == port.get()
                    && row.reachable()
                    && row.endpoint.loopback().ip() != route.address.ip()
            });
        if place.is_some() || discovered || ambiguous || ip.is_some_and(|ip| ip.is_unspecified()) {
            url.set_ip_host(route.address.ip())
                .map_err(|()| "The local address has no host.")?;
            url.set_port(Some(route.address.port()))
                .map_err(|()| "The address cannot use a port.")?;
        }
        Ok(Destination {
            url,
            route: Some(route),
            unreachable: false,
        })
    }
}

/// The actual browser location and the listener whose lifetime the page holds.
pub(crate) struct Destination {
    /// The location to hand Chromium.
    pub(crate) url: Url,
    route: Option<Arc<Route>>,
    unreachable: bool,
}

impl Destination {
    /// Only a reachable address that stayed on its port can reuse a Chromium entry.
    pub(crate) fn reaches(&self, url: &Url) -> bool {
        !self.unreachable && &self.url == url
    }

    /// A guest address with no listener gets a retryable failed tab without a Windows dial.
    pub(crate) async fn navigate(&self, page: &Commands<'_>, wait: &str) -> Result<()> {
        if self.unreachable {
            return Err("The dev server is no longer listening.".into());
        }
        page.navigate(self.url.as_str(), wait).await
    }

    /// Starts a tab at the effective address while keeping the original port for restoration.
    pub(crate) fn opening(&self, id: PreviewPageId) -> Result<PreviewPage> {
        let mut tab = crate::pages::opening(id, self.url.clone())?;
        tab.dev_server_port = self.route.as_ref().map(|route| route.port());
        Ok(tab)
    }

    /// Transfers the route to the page once the host has accepted it.
    pub(crate) fn keep(&self, session: &Session, page: &PreviewPageId, discovery: &Discovery) {
        let mut routes = lock(&session.servers.routes);
        if let Some(route) = &self.route {
            routes.insert(page.clone(), Arc::clone(route));
            discovery.wake.notify_one();
        } else {
            routes.remove(page);
        }
    }
}

/// The original port for a page whose Windows listener had to move.
pub(crate) fn moved_from(page: &PreviewPage) -> Option<Port> {
    let port = page.dev_server_port?;
    let url = Url::parse(page.address.as_str()).ok()?;
    (url.port_or_known_default() != Some(port.get())).then_some(port)
}

fn local_address(url: &Url) -> Option<(Option<IpAddr>, Port)> {
    let ip = match url.host()? {
        Host::Domain(domain) if domain.trim_end_matches('.') == "localhost" => None,
        Host::Ipv4(ip) if ip.is_loopback() || ip.is_unspecified() => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) if ip.is_loopback() || ip.is_unspecified() => Some(IpAddr::V6(ip)),
        Host::Domain(_) | Host::Ipv4(_) | Host::Ipv6(_) => return None,
    };
    Some((ip, Port::new(url.port_or_known_default()?)?))
}
