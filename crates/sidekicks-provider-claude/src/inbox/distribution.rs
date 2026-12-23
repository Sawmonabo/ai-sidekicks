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
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use tokio::sync::{Mutex as AsyncMutex, watch};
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
                        let mut accepted = open(&spawner, &place, Operation::Accept(key)).await?;
                        accepted.read_reply::<()>().await?;
                        Ok(accepted)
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

struct Bound {
    address: FilesystemPath,
    serving: AbortOnDropHandle<()>,
}

#[derive(Default)]
struct Bindings {
    sessions: HashMap<SessionId, Option<WslPlace>>,
    listeners: HashMap<(WslPlace, Option<SessionId>), Bound>,
    observer: Option<AbortOnDropHandle<()>>,
}

/// One set of guest listeners per driver. Session and guest ends drop their open streams.
pub(crate) struct DistributionInboxes {
    spawner: Spawner,
    pool: Arc<DatabaseReadPool>,
    installation_changes: watch::Receiver<()>,
    bindings: Mutex<Bindings>,
    opening: AsyncMutex<()>,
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
                opening: AsyncMutex::default(),
            })
        })
    }

    /// The distributions currently answering this session's inbox, in stable order.
    pub(super) fn places(&self, session: &SessionId) -> Vec<WslPlace> {
        let mut places = lock(&self.bindings)
            .listeners
            .iter()
            .filter(|((_, id), bound)| id.as_ref() == Some(session) && !bound.serving.is_finished())
            .map(|((place, _), _)| place.clone())
            .collect::<Vec<_>>();
        places.sort_by(|left, right| left.distro.as_str().cmp(right.distro.as_str()));
        places
    }

    /// The socket path reported by the distribution that bound it.
    pub(super) fn address(
        &self,
        place: &WslPlace,
        session: Option<&SessionId>,
    ) -> Option<FilesystemPath> {
        lock(&self.bindings)
            .listeners
            .get(&(place.clone(), session.copied()))
            .map(|bound| bound.address.clone())
    }

    /// Closing the last session releases the shared listeners and observer as well.
    pub(super) fn release(&self, session: SessionId) {
        let mut state = lock(&self.bindings);
        state.sessions.remove(&session);
        state.listeners.retain(|(_, id), _| *id != Some(session));
        if state.sessions.is_empty() {
            *state = Bindings::default();
        }
    }

    /// Releases all guest sockets at shutdown.
    pub(super) fn release_all(&self) {
        *lock(&self.bindings) = Bindings::default();
    }

    /// Follows running distributions while the session can receive messages.
    pub(super) async fn bind(
        self: &Arc<Self>,
        owner: &Arc<ClaudeSessionInboxes>,
        session: SessionId,
        place: Option<&WslPlace>,
    ) {
        {
            let mut state = lock(&self.bindings);
            state.sessions.insert(session, place.cloned());
            state.observer.get_or_insert_with(|| {
                let mut running = wsl::running_distributions(&self.spawner);
                let mut installations = self.installation_changes.clone();
                let weak = Arc::downgrade(self);
                let owner = Arc::downgrade(owner);
                AbortOnDropHandle::new(tokio::spawn(async move {
                    loop {
                        let changed = tokio::select! {
                            changed = running.changed() => changed,
                            changed = installations.changed() => changed,
                        };
                        if changed.is_err() {
                            break;
                        }
                        let (Some(guests), Some(owner)) = (weak.upgrade(), owner.upgrade()) else {
                            break;
                        };
                        guests.synchronize(&owner).await;
                    }
                }))
            });
        }
        self.synchronize(owner).await;
    }

    async fn synchronize(&self, owner: &Arc<ClaudeSessionInboxes>) {
        let _opening = self.opening.lock().await;
        let running = wsl::running_distributions(&self.spawner).borrow().clone();
        let sessions = {
            let mut state = lock(&self.bindings);
            state.listeners.retain(|(place, _), bound| {
                running.contains(place) && !bound.serving.is_finished()
            });
            state.sessions.clone()
        };
        if running.is_empty() || sessions.is_empty() {
            return;
        }
        let mut places: HashSet<_> = sessions.values().flatten().cloned().collect();
        let readings = self
            .pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(read_place_readings(
                    reader,
                    &DESCRIPTOR.provider_id(),
                )?)
            })
            .await;
        match readings {
            Ok(readings) => {
                for row in readings {
                    if let Some(Place::Wsl(place)) = row.place
                        && matches!(row.installation, ProviderInstallation::Installed { .. })
                    {
                        places.insert(place);
                    }
                }
                lock(&self.bindings)
                    .listeners
                    .retain(|(place, _), _| places.contains(place));
            }
            Err(error) => record_inbox_failure(None, "reading distribution installations", &*error),
        }
        for place in running.into_iter().filter(|place| places.contains(place)) {
            for session in std::iter::once(None).chain(sessions.keys().copied().map(Some)) {
                if let Err(error) = self.listen(owner, &place, session).await {
                    record_inbox_failure(session, "binding a distribution inbox", &error);
                    if session.is_none() {
                        break;
                    }
                }
            }
        }
    }

    async fn listen(
        &self,
        owner: &Arc<ClaudeSessionInboxes>,
        place: &WslPlace,
        session: Option<SessionId>,
    ) -> io::Result<()> {
        let id = (place.clone(), session);
        if lock(&self.bindings).listeners.contains_key(&id) {
            return Ok(());
        }
        let operation = Operation::Listen {
            place: place.clone(),
            session,
        };
        let ((key, address), lease): ((Uuid, FilesystemPath), _) =
            request(&self.spawner, place, operation).await?;
        let listener = Listener::Guest {
            spawner: self.spawner.clone(),
            place: place.clone(),
            key,
            lease,
            pending: None,
        };
        let mut state = lock(&self.bindings);
        if state.sessions.is_empty() || session.is_some_and(|id| !state.sessions.contains_key(&id))
        {
            return Ok(());
        }
        let task = match session {
            Some(id) => owner.serve_session(listener, id, &address),
            None => owner.serve_daemon(listener),
        };
        state.listeners.insert(
            id,
            Bound {
                address,
                serving: AbortOnDropHandle::new(task),
            },
        );
        Ok(())
    }
}

/// Connects to a process or peer inside a running distribution.
pub(super) async fn connect(
    spawner: &Spawner,
    place: &WslPlace,
    path: &Path,
) -> io::Result<Connection> {
    let ((), stream) = request(spawner, place, Operation::Connect(path.to_owned())).await?;
    Ok(Either::Right(stream))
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
