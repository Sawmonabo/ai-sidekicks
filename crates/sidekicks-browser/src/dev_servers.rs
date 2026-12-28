//! A single discovery loop serves the active session views and pages that hold a local route.
//! One read per place shares process inspection and HTTP probes across projects.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::{StreamExt as _, stream};
use sidekicks_contracts::place::WslPlace;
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
    SessionWorkingFolder, WorkingFolderReadError, WorkingFolderRepository, read_working_folder,
};
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::cdp::{Commands, Result};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Session;

mod discovery;
mod forward;
mod shared;

use discovery::{Candidate, Endpoint, Scope};
pub use discovery::{ReadListeners, serve};
use forward::{Forwards, Route};
use shared::SharedPorts;
pub use shared::{PortListening, PortListeningSink, SharedListener};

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
    shared: SharedPorts,
    forwards: Forwards,
    wake: Arc<Notify>,
    spawner: Spawner,
    stop: CancellationToken,
}

/// Reading and port ownership for one session. Only live views hold a route.
pub(crate) struct Servers {
    updates: watch::Sender<ServerReading>,
    known: Mutex<Vec<Candidate>>,
    routes: Mutex<HashMap<PreviewPageId, Weak<PageRoute>>>,
}

/// Only the live target owns its route. A discarded or retired target releases it
/// even if its directory write is still queued.
#[derive(Default)]
pub(crate) struct PageRoute(Mutex<Option<Arc<Route>>>);

fn attached_route(slot: &Weak<PageRoute>) -> Option<Arc<Route>> {
    let page = slot.upgrade()?;
    lock(&page.0).clone()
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
        self.updates.receiver_count() != 0 || self.has_route()
    }

    fn has_route(&self) -> bool {
        lock(&self.routes)
            .values()
            .any(|slot| attached_route(slot).is_some())
    }

    /// Reserve a fresh slot when preparing a target. No route is published yet.
    pub(crate) fn attach(&self, id: &PreviewPageId) -> Arc<PageRoute> {
        let slot = Arc::new(PageRoute::default());
        let mut routes = lock(&self.routes);
        routes.retain(|_, slot| slot.strong_count() > 0);
        routes.insert(id.clone(), Arc::downgrade(&slot));
        slot
    }

    /// Project the proposed directory without disturbing any live page before commit.
    pub(crate) fn stage(
        &self,
        frame: &mut PreviewPageListFrame,
        replacement: Option<(&PreviewPageId, &Destination, &Discovery)>,
    ) -> impl FnOnce() + Send + use<> {
        let mut changes = Vec::new();
        let mut wake = None;
        for (id, slot) in lock(&self.routes).iter() {
            let replacing = replacement.filter(|(page, _, _)| *page == id);
            let route = match replacing {
                Some((_, destination, discovery)) => {
                    if destination.routed() {
                        wake = Some(Arc::clone(&discovery.wake));
                    }
                    destination.route.clone()
                }
                None => attached_route(slot),
            };
            if route.is_none() && replacing.is_none() {
                continue;
            }
            let active = frame
                .pages
                .iter_mut()
                .find(|page| page.page_id == *id && !page.released);
            let kept = active.is_some_and(|page| {
                page.dev_server_port = route
                    .as_ref()
                    .filter(|route| route.matches(page))
                    .map(|route| route.port());
                page.dev_server_port.is_some()
            });
            if kept && replacing.is_none() {
                continue;
            }
            changes.push((slot.clone(), route.filter(|_| kept)));
        }
        move || {
            for (slot, route) in changes {
                if let Some(slot) = slot.upgrade() {
                    let mut current = lock(&slot.0);
                    *current = route;
                    if let Some(route) = current.as_ref() {
                        route.accept();
                    }
                }
            }
            if let Some(wake) = wake {
                wake.notify_one();
            }
        }
    }

    fn tracked(&self, frame: &PreviewPageListFrame) -> Vec<(PreviewPageId, Tracked)> {
        let routes = lock(&self.routes);
        frame
            .pages
            .iter()
            .filter_map(|page| {
                let port = page.dev_server_port?;
                let endpoint = routes
                    .get(&page.page_id)
                    .and_then(attached_route)
                    .map(|route| route.endpoint);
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
        let current = routes.get(&page.page_id).and_then(attached_route);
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
            shared: SharedPorts::default(),
            wake: Arc::new(Notify::new()),
            forwards: Forwards::default(),
        }
    }

    async fn scan(
        &self,
        place: Option<&WslPlace>,
        scopes: Vec<Scope>,
        observing: Option<&HashSet<Port>>,
    ) -> io::Result<discovery::Scan> {
        let request = ReadListeners {
            scopes,
            observing: observing.cloned(),
        };
        let Some(place) = place else {
            return request.read(false).await;
        };
        // An open, like a background scan, must not wake a distribution to check its ports.
        let Some(scan): Option<discovery::Scan> = tokio::time::timeout(
            Duration::from_secs(30),
            wsl::request_if_running(&self.spawner, place, &request),
        )
        .await??
        else {
            return Ok(discovery::Scan {
                groups: vec![Vec::new(); request.scopes.len()],
                listeners: Vec::new(),
                networking: None,
            });
        };
        if scan.groups.len() != request.scopes.len()
            || scan
                .groups
                .iter()
                .flatten()
                .any(|candidate| !candidate.valid())
            || scan.listeners.iter().any(|listener| {
                !Endpoint::shared_address(listener.address)
                    || Port::new(listener.address.port()).is_none_or(|port| !request.observes(port))
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(scan)
    }

    fn scope(&self, session: &Session, folder: SessionWorkingFolder) -> (Option<WslPlace>, Scope) {
        let (terminals, roots) = self.roots.get().map_or_default(|roots| roots(&session.id));
        let place = distribution_place(folder.place.as_ref()).cloned();
        let mut folders = Vec::new();
        if let Some(project) = folder
            .repository
            .filter(WorkingFolderRepository::is_project)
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
                        for slot in lock(&session.servers.routes)
                            .values()
                            .filter_map(Weak::upgrade)
                        {
                            lock(&slot.0).take();
                        }
                    } else {
                        retry = true;
                    }
                    session.servers.failed(io::ErrorKind::Other);
                    tracing::warn!(error = error.as_ref(), "Couldn't read Preview's project");
                    continue;
                }
            };
            if folder.shape == SessionShape::Chat && !session.servers.has_route() {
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
        let active = !projects.is_empty();
        let plan = discovery.plan(&mut projects);
        let running = retry || active || plan.following();
        let ports = &plan.ports;
        let scans = stream::iter(projects)
            .map(|(place, entries)| async move {
                let (sessions, scopes): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
                let scan = match discovery.scan(place.as_ref(), scopes, Some(ports)).await {
                    Ok(scan) => scan,
                    Err(error) => {
                        for observation in sessions {
                            observation.session.servers.failed(error.kind());
                        }
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "Preview couldn't read listening sockets"
                        );
                        return None;
                    }
                };
                for (Observation { session, tracked }, candidates) in
                    sessions.into_iter().zip(scan.groups)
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
                Some((place, scan.listeners))
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
        plan.publish(&discovery.spawner, scans.into_iter().collect())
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
            .filter_map(attached_route)
            .find(|route| {
                !discovered
                    && place.is_some()
                    && route.address.port() == displayed.get()
                    && ip == Some(route.address.ip())
                    && requested.is_none_or(|port| port == route.port())
            });
        let port = requested
            .or_else(|| prior.as_ref().map(|route| route.port()))
            .unwrap_or(displayed);
        scope.requested.push(port);
        // A reconnect may reuse the distribution name, pid and port. Follow the original
        // channel from before the reading through reservation and navigation.
        let guest = if let Some(place) = &place {
            let Some(ended) = wsl::server_disconnect(&discovery.spawner, place) else {
                return Destination::missing(url, requested, true);
            };
            Some((place, ended))
        } else {
            None
        };
        let mut scan = discovery.scan(place.as_ref(), vec![scope], None).await?;
        let rows = scan.groups.pop().expect("one session");
        let matching = rows.iter().filter(|candidate| {
            let local = candidate.endpoint.loopback();
            local.port() == port.get()
                && ip.is_none_or(|ip| ip.is_unspecified() || ip == local.ip())
                && candidate.reachable()
                && prior
                    .as_ref()
                    .is_none_or(|route| route.running() && route.endpoint == candidate.endpoint)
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
            return Destination::missing(url, requested, place.is_some());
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
                guest,
                candidate.endpoint,
                scan.networking,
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
    // A missing guest listener cannot fall back to a Windows process on the same port.
    fn missing(url: Url, requested: Option<Port>, guest: bool) -> Result<Self> {
        if requested.is_some() {
            return Err("The dev server is no longer listening.".into());
        }
        Ok(Self {
            url,
            route: None,
            unreachable: guest,
        })
    }

    fn available(&self) -> bool {
        !self.unreachable && self.route.as_ref().is_none_or(|route| route.running())
    }

    /// Only a reachable address that stayed on its port can reuse a Chromium entry.
    pub(crate) fn reaches(&self, url: &Url) -> bool {
        self.available() && &self.url == url
    }

    /// A guest address with no listener gets a retryable failed tab without a Windows dial.
    pub(crate) async fn navigate(&self, page: &Commands<'_>, wait: &str) -> Result<()> {
        if !self.available() {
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

    /// Only a local listener needs a live route restored with its directory entry.
    pub(crate) fn routed(&self) -> bool {
        self.route.is_some()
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
        Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(ip).to_canonical()),
        Host::Domain(_) => return None,
    };
    if ip.is_some_and(|ip| !ip.is_loopback() && !ip.is_unspecified()) {
        return None;
    }
    Some((ip, Port::new(url.port_or_known_default()?)?))
}
