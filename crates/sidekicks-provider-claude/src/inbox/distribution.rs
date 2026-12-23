//! A Windows host observes the running distributions and keeps their inboxes beside its own.
//! Neither a listener nor an idle accept starts a guest or keeps it running.

use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    LocalSocketListener, LocalSocketListenerExt as _, LocalSocketStream, Spawner, connect_socket,
};
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::installation::read_place_readings;
use sidekicks_provider::wsl::Request;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Notify, watch};
use tokio_util::either::Either;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::guest::Operation;
use super::listener::{ClaudeSessionInboxes, record_inbox_failure};
use crate::DESCRIPTOR;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;

/// One peer connection on the local machine or inside a distribution.
pub(super) type Connection = Either<LocalSocketStream, WslStream>;

/// The native listener or a lease on a socket the distribution owns.
pub(super) enum Listener {
    Native(LocalSocketListener),
    Guest {
        spawner: Spawner,
        place: WslPlace,
        key: Uuid,
        lease: WslStream,
        pending: Option<BoxFuture<'static, io::Result<WslStream>>>,
    },
}

impl Listener {
    /// Where a receipt to this listener's peer must be delivered.
    pub(super) fn origin(&self) -> Option<(Spawner, WslPlace)> {
        match self {
            Self::Native(_) => None,
            Self::Guest { place, spawner, .. } => Some((spawner.clone(), place.clone())),
        }
    }

    /// Finishing an earlier connection must not cancel an accept the guest has already taken.
    pub(super) async fn accept(&mut self) -> io::Result<Connection> {
        match self {
            Self::Native(listener) => listener.accept().await.map(Either::Left),
            Self::Guest {
                spawner,
                place,
                key,
                lease,
                pending,
            } => {
                let opening = pending.get_or_insert_with(|| {
                    let spawner = spawner.clone();
                    let place = place.clone();
                    let key = *key;
                    Box::pin(async move {
                        // A single failed peer should not tear down every other connection.
                        read_with_one_retry(
                            || async {
                                let mut stream =
                                    open(&spawner, &place, Operation::Accept(key)).await?;
                                stream.read_reply::<()>().await?;
                                Ok::<_, io::Error>(stream)
                            },
                            |error| {
                                tracing::debug!(%error, "retrying a guest inbox accept");
                                true
                            },
                        )
                        .await
                    })
                });
                let result = tokio::select! {
                    closed = lease.read_reply::<()>() => {
                        closed?;
                        return Err(io::ErrorKind::ConnectionAborted.into());
                    }
                    accepted = opening => accepted,
                };
                *pending = None;
                result.map(Either::Right)
            }
        }
    }
}

/// The process's launch argument and, for a guest, ownership of its cleanup on the same disk.
pub(crate) struct ProcessSocket {
    path: PathBuf,
    guest: Option<GuestProcess>,
}

struct GuestProcess {
    spawner: Spawner,
    place: WslPlace,
    lease: Mutex<Option<WslStream>>,
}

impl Deref for ProcessSocket {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl ProcessSocket {
    /// Holds a native socket until its process ends.
    pub(crate) fn native(path: PathBuf) -> Self {
        Self { path, guest: None }
    }

    /// The distribution mints a path beside its own inboxes and removes it when released.
    pub(super) async fn in_guest(spawner: &Spawner, place: &WslPlace) -> io::Result<Self> {
        let (path, lease) = request(spawner, place, Operation::Process).await?;
        Ok(Self {
            path,
            guest: Some(GuestProcess {
                spawner: spawner.clone(),
                place: place.clone(),
                lease: Mutex::new(Some(lease)),
            }),
        })
    }

    /// Releases the guest's socket when the process ends, even if the session is still held.
    pub(super) fn release_guest(&self) -> bool {
        if let Some(guest) = &self.guest {
            lock(&guest.lease).take();
            return true;
        }
        false
    }

    /// The distribution serving the process, absent for a native process.
    pub(super) fn place(&self) -> Option<&WslPlace> {
        self.guest.as_ref().map(|guest| &guest.place)
    }

    /// Opens the process's own socket in its filesystem.
    pub(super) async fn connect(&self) -> io::Result<Connection> {
        match &self.guest {
            Some(guest) => connect(&guest.spawner, &guest.place, &self.path).await,
            None => connect_socket(&self.path).await.map(Either::Left),
        }
    }
}

enum Status {
    Opening,
    Listening(FilesystemPath),
    Unavailable,
}

struct Binding {
    status: watch::Receiver<Status>,
    serving: AbortOnDropHandle<()>,
}

impl Binding {
    fn address(&self) -> Option<FilesystemPath> {
        if self.serving.is_finished() {
            return None;
        }
        match &*self.status.borrow() {
            Status::Listening(address) => Some(address.clone()),
            Status::Opening | Status::Unavailable => None,
        }
    }

    // One task owns the socket, including retries. Dropping it cancels a pending bind or
    // accept without holding the session's close behind a distribution request.
    fn start(
        spawner: &Spawner,
        owner: &Arc<ClaudeSessionInboxes>,
        place: &WslPlace,
        session: Option<SessionId>,
        daemon: Option<watch::Receiver<Status>>,
    ) -> Self {
        let spawner = spawner.clone();
        let place = place.clone();
        let owner = Arc::downgrade(owner);
        let (report, status) = watch::channel(Status::Opening);
        let serving = AbortOnDropHandle::new(tokio::spawn(async move {
            // The daemon must finish its sweep and be ready for receipts before the session
            // accepts messages. A failed first attempt releases the launch immediately.
            if let Some(mut daemon) = daemon {
                loop {
                    match &*daemon.borrow_and_update() {
                        Status::Listening(_) => break,
                        Status::Unavailable => {
                            report.send_replace(Status::Unavailable);
                        }
                        Status::Opening => {}
                    }
                    if daemon.changed().await.is_err() {
                        return;
                    }
                }
            }
            let mut waits = RETRY_WAITS.into_iter();
            loop {
                let operation = Operation::Listen {
                    place: place.clone(),
                    session,
                };
                match request::<(Uuid, FilesystemPath)>(&spawner, &place, operation).await {
                    Ok(((key, address), lease)) => {
                        let Some(inboxes) = owner.upgrade() else {
                            return;
                        };
                        let listener = Listener::Guest {
                            spawner: spawner.clone(),
                            place: place.clone(),
                            key,
                            lease,
                            pending: None,
                        };
                        let serving = match session {
                            Some(id) => Either::Left(inboxes.serve_session(listener, id, &address)),
                            None => Either::Right(inboxes.serve_daemon(listener)),
                        };
                        drop(inboxes);
                        report.send_replace(Status::Listening(address));
                        let started = tokio::time::Instant::now();
                        serving.await;
                        if started.elapsed() >= RETRY_WAITS[0] {
                            waits = RETRY_WAITS.into_iter();
                        }
                    }
                    Err(error) => {
                        record_inbox_failure(session, "binding a distribution inbox", &error);
                    }
                }
                report.send_replace(Status::Unavailable);
                let Some(wait) = waits.next() else {
                    return;
                };
                tokio::time::sleep(wait).await;
            }
        }));
        Self { status, serving }
    }
}

#[derive(Default)]
struct Bindings {
    sessions: HashMap<SessionId, Option<WslPlace>>,
    listeners: HashMap<(WslPlace, Option<SessionId>), Binding>,
    changed: Arc<Notify>,
    observer: Option<AbortOnDropHandle<()>>,
}

impl Bindings {
    fn listen(
        &mut self,
        spawner: &Spawner,
        owner: &Arc<ClaudeSessionInboxes>,
        place: &WslPlace,
        session: SessionId,
    ) -> watch::Receiver<Status> {
        let mut start = |id, daemon| {
            let key = (place.clone(), id);
            if let Some(binding) = self.listeners.get(&key)
                && !binding.serving.is_finished()
            {
                return binding.status.clone();
            }
            let binding = Binding::start(spawner, owner, place, id, daemon);
            let status = binding.status.clone();
            self.listeners.insert(key, binding);
            status
        };
        let daemon = start(None, None);
        start(Some(session), Some(daemon))
    }

    fn address(&self, place: &WslPlace, session: Option<SessionId>) -> Option<FilesystemPath> {
        let daemon = self.listeners.get(&(place.clone(), None))?.address()?;
        match session {
            Some(id) => self.listeners.get(&(place.clone(), Some(id)))?.address(),
            None => Some(daemon),
        }
    }
}

/// One set of guest listeners per driver. Session and guest ends drop their open streams.
pub(crate) struct DistributionInboxes {
    spawner: Spawner,
    pool: Arc<DatabaseReadPool>,
    installation_changes: watch::Receiver<()>,
    bindings: Mutex<Bindings>,
}

impl DistributionInboxes {
    /// A private fixture never observes the account's distributions.
    pub(crate) fn for_host(services: &DriverServices) -> Option<Arc<Self>> {
        let spawner = &services.spawner;
        (wsl::is_host(spawner) && !wsl::is_isolated_host(spawner)).then(|| {
            Arc::new(Self {
                spawner: spawner.clone(),
                pool: Arc::clone(&services.pool),
                installation_changes: services.ports.installation_changes.subscribe(),
                bindings: Mutex::default(),
            })
        })
    }

    /// The guest addresses currently answering this session's inbox, in stable order.
    pub(super) fn addresses(&self, session: &SessionId) -> Vec<(WslPlace, FilesystemPath)> {
        let state = lock(&self.bindings);
        let mut addresses = state
            .listeners
            .keys()
            .filter(|(_, id)| id.as_ref() == Some(session))
            .filter_map(|(place, id)| Some((place.clone(), state.address(place, *id)?)))
            .collect::<Vec<_>>();
        drop(state);
        addresses.sort_by(|(left, _), (right, _)| left.distro.as_str().cmp(right.distro.as_str()));
        addresses
    }

    /// The socket path reported by the distribution that bound it.
    pub(super) fn address(
        &self,
        place: &WslPlace,
        session: Option<&SessionId>,
    ) -> Option<FilesystemPath> {
        lock(&self.bindings).address(place, session.copied())
    }

    /// Closing the last session releases the shared listeners and observer as well.
    pub(super) fn release(&self, session: SessionId) {
        let mut state = lock(&self.bindings);
        state.sessions.remove(&session);
        state.listeners.retain(|(_, id), _| *id != Some(session));
        if state.sessions.is_empty() {
            *state = Bindings::default();
        } else {
            state.changed.notify_one();
        }
    }

    /// Releases all guest sockets at shutdown.
    pub(super) fn release_all(&self) {
        *lock(&self.bindings) = Bindings::default();
    }

    /// Waits only for this session's first attempt in its own distribution. The observer
    /// reconciles other places independently, including when the owner is native.
    pub(super) async fn bind(
        self: &Arc<Self>,
        owner: &Arc<ClaudeSessionInboxes>,
        session: SessionId,
        place: Option<&WslPlace>,
    ) {
        let own = {
            let mut state = lock(&self.bindings);
            state.sessions.insert(session, place.cloned());
            let changed = Arc::clone(&state.changed);
            state.observer.get_or_insert_with(|| {
                let mut running = wsl::running_distributions(&self.spawner);
                let mut installations = self.installation_changes.clone();
                let weak = Arc::downgrade(self);
                let owner = Arc::downgrade(owner);
                AbortOnDropHandle::new(tokio::spawn(async move {
                    loop {
                        let update = tokio::select! {
                            () = changed.notified() => Ok(()),
                            changed = running.changed() => changed,
                            changed = installations.changed() => changed,
                        };
                        if update.is_err() {
                            break;
                        }
                        let (Some(guests), Some(owner)) = (weak.upgrade(), owner.upgrade()) else {
                            break;
                        };
                        guests.synchronize(&owner).await;
                    }
                }))
            });
            state.changed.notify_one();
            place.map(|place| state.listen(&self.spawner, owner, place, session))
        };
        if let Some(mut own) = own
            && own
                .wait_for(|status| !matches!(status, Status::Opening))
                .await
                .is_err()
        {
            tracing::debug!("the distribution closed during the session's first inbox bind");
        }
    }

    async fn synchronize(&self, owner: &Arc<ClaudeSessionInboxes>) {
        let running = wsl::running_distributions(&self.spawner);
        if running.borrow().is_empty() {
            lock(&self.bindings).listeners.clear();
            return;
        }
        let readings = self
            .pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(read_place_readings(
                    reader,
                    &DESCRIPTOR.provider_id(),
                )?)
            })
            .await;
        // Session and distribution membership may have changed during the database read.
        let mut places = HashSet::new();
        let has_readings = readings.is_ok();
        if let Err(error) = &readings {
            record_inbox_failure(None, "reading distribution installations", &**error);
        }
        for row in readings.into_iter().flatten() {
            if let Some(Place::Wsl(place)) = row.place
                && matches!(row.installation, ProviderInstallation::Installed { .. })
            {
                places.insert(place);
            }
        }
        let mut state = lock(&self.bindings);
        let running = running.borrow().clone();
        places.extend(state.sessions.values().flatten().cloned());
        state.listeners.retain(|(place, _), _| {
            running.contains(place) && (!has_readings || places.contains(place))
        });
        let sessions: Vec<_> = state.sessions.keys().copied().collect();
        for place in running.into_iter().filter(|place| places.contains(place)) {
            for &session in &sessions {
                state.listen(&self.spawner, owner, &place, session);
            }
        }
    }
}

async fn connect(spawner: &Spawner, place: &WslPlace, path: &Path) -> io::Result<Connection> {
    let ((), stream) = request(spawner, place, Operation::Connect(path.to_owned())).await?;
    Ok(Either::Right(stream))
}

/// Waits for the guest to finish writing before dropping the stream can cancel its operation.
pub(super) async fn write_answer(
    spawner: &Spawner,
    place: &WslPlace,
    path: &Path,
    answer: &[u8],
) -> io::Result<()> {
    tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
        let mut stream = open(spawner, place, Operation::WriteAnswer(path.to_owned())).await?;
        stream.write_all(answer).await?;
        stream.shutdown().await?;
        stream.read_reply().await
    })
    .await?
}

async fn request<T: serde::de::DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: Operation,
) -> io::Result<(T, WslStream)> {
    tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
        let mut stream = open(spawner, place, operation).await?;
        let reply = stream.read_reply().await?;
        Ok((reply, stream))
    })
    .await?
}

async fn open(spawner: &Spawner, place: &WslPlace, operation: Operation) -> io::Result<WslStream> {
    let mut stream = wsl::observe(
        spawner,
        place,
        &Request::Inboxes {
            provider: DESCRIPTOR.provider_id(),
        },
    )
    .await?
    .ok_or(io::ErrorKind::NotConnected)?;
    stream.reply(&operation).await?;
    Ok(stream)
}
