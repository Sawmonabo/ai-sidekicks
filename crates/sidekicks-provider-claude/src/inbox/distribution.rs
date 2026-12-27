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
    LocalSocketListener, LocalSocketListenerExt as _, LocalSocketStream, ProcessRecord, Spawner,
    connect_socket,
};
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::installation::read_place_readings;
use sidekicks_provider::port::session_inbox_address::BoundInboxes;
use sidekicks_provider::wsl::{GuestHome, Request};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Notify, watch};
use tokio_util::either::Either;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::binding::Binding;
use super::deliver::ClaudeInboxDeliveryError;
use super::guest::{Operation, TerminalOperation};
use super::listener::{ClaudeSessionInboxes, record_inbox_failure};
use crate::DESCRIPTOR;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;

/// The same verified login and configuration roots for every terminal operation.
#[derive(Clone)]
pub(crate) struct GuestTerminal {
    /// Selection made against an already running installation.
    pub(crate) home: Arc<GuestHome>,
    /// Host that owns the guest channel.
    pub(crate) spawner: Spawner,
}

impl GuestTerminal {
    /// Retain the selected roots even when a later operation needs a fresh stream.
    pub(crate) async fn open(&self, operation: TerminalOperation) -> io::Result<WslStream> {
        open(
            &self.spawner,
            &self.home.place,
            Operation::Terminal {
                roots: Box::new(self.home.roots()),
                operation,
            },
        )
        .await
    }

    /// Finish a bounded lookup before using any file or socket from it.
    pub(crate) async fn request<T: serde::de::DeserializeOwned>(
        &self,
        operation: TerminalOperation,
    ) -> io::Result<T> {
        tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
            self.open(operation).await?.read_reply().await
        })
        .await?
    }

    /// The guest compares the connected process before accepting any message bytes.
    pub(super) async fn write_frame(
        &self,
        address: &Path,
        expected: &ProcessRecord,
        line: &[u8],
    ) -> Result<(), ClaudeInboxDeliveryError> {
        let mut stream = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
            let mut stream = self
                .open(TerminalOperation::Write {
                    address: address.to_owned(),
                    expected: expected.clone(),
                })
                .await?;
            stream.read_reply::<()>().await?;
            Ok::<_, io::Error>(stream)
        })
        .await
        .map_err(io::Error::from)??;
        // After submission, losing the final acknowledgement cannot prove refusal.
        let confirmation = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, async {
            stream.reply_bytes(line).await?;
            stream.read_reply::<()>().await
        })
        .await
        .map_err(io::Error::from);
        confirmation
            .flatten()
            .map_err(ClaudeInboxDeliveryError::Unconfirmed)
    }
}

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

#[derive(Default)]
struct Bindings {
    sessions: HashMap<SessionId, Option<WslPlace>>,
    listeners: HashMap<WslPlace, GuestListeners>,
    changed: Arc<Notify>,
    observer: Option<AbortOnDropHandle<()>>,
}

struct GuestListeners {
    daemon: Binding,
    sessions: HashMap<SessionId, Binding>,
}

impl Bindings {
    fn listeners_for(
        &mut self,
        spawner: &Spawner,
        owner: &Arc<ClaudeSessionInboxes>,
        place: &WslPlace,
    ) -> &mut GuestListeners {
        let bind_daemon = || listen(spawner, owner, place, None);
        self.listeners
            .entry(place.clone())
            .and_modify(|listeners| {
                if listeners.daemon.is_finished() {
                    listeners.daemon = bind_daemon();
                }
            })
            .or_insert_with(|| GuestListeners {
                daemon: bind_daemon(),
                sessions: HashMap::new(),
            })
    }
}

fn listen(
    spawner: &Spawner,
    owner: &Arc<ClaudeSessionInboxes>,
    place: &WslPlace,
    session: Option<(SessionId, &Binding)>,
) -> Binding {
    let (session, daemon) = session.unzip();
    let spawner = spawner.clone();
    let place = place.clone();
    Binding::start(owner, session, daemon, move |_| {
        let spawner = spawner.clone();
        let place = place.clone();
        async move {
            let operation = Operation::Listen {
                place: place.clone(),
                session,
            };
            let ((key, address), lease) = request(&spawner, &place, operation).await?;
            let listener = Listener::Guest {
                spawner,
                place,
                key,
                lease,
                pending: None,
            };
            Ok((listener, address))
        }
    })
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

    /// Read the owner and the bound guest addresses from the same registration.
    pub(super) fn read_inboxes(&self, session: &SessionId, bound: &mut BoundInboxes) {
        let state = lock(&self.bindings);
        bound.owner = state.sessions.get(session).cloned().flatten();
        bound.distributions = state
            .listeners
            .iter()
            .filter_map(|(place, listeners)| {
                let inbox = listeners.sessions.get(session)?;
                let address = listeners.daemon.while_listening(|_| inbox.address())?;
                Some((place.clone(), address))
            })
            .collect();
        drop(state);
        bound
            .distributions
            .sort_by(|(left, _), (right, _)| left.distro.as_str().cmp(right.distro.as_str()));
    }

    /// The guest receipt socket if it is already listening.
    pub(super) fn bound_daemon_address(&self, place: &WslPlace) -> Option<FilesystemPath> {
        lock(&self.bindings).listeners.get(place)?.daemon.address()
    }

    /// A live guest process needs a working local receipt address before a forwarded
    /// message can reach it. Observation never starts a sleeping distribution.
    pub(super) async fn daemon_address(
        &self,
        owner: &Arc<ClaudeSessionInboxes>,
        place: &WslPlace,
    ) -> io::Result<FilesystemPath> {
        let ready = lock(&self.bindings)
            .listeners_for(&self.spawner, owner, place)
            .daemon
            .ready();
        ready.await
    }

    /// Closing the last session releases the shared listeners and observer as well.
    pub(super) fn release(&self, session: SessionId) {
        let mut state = lock(&self.bindings);
        state.sessions.remove(&session);
        if state.sessions.is_empty() {
            *state = Bindings::default();
        } else {
            for listeners in state.listeners.values_mut() {
                listeners.sessions.remove(&session);
            }
            state.changed.notify_one();
        }
    }

    /// Releases all guest sockets at shutdown.
    pub(super) fn release_all(&self) {
        *lock(&self.bindings) = Bindings::default();
    }

    /// Reconcile all running distributions in the background. Restoring a session must
    /// neither start its sleeping distribution nor wait for a guest connection.
    pub(super) fn bind(
        self: &Arc<Self>,
        owner: &Arc<ClaudeSessionInboxes>,
        session: SessionId,
        place: Option<&WslPlace>,
    ) {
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
        if state.sessions.is_empty() {
            return;
        }
        let running = running.borrow().clone();
        places.extend(state.sessions.values().flatten().cloned());
        state.listeners.retain(|place, _| {
            running.contains(place) && (!has_readings || places.contains(place))
        });
        let sessions: Vec<_> = state.sessions.keys().copied().collect();
        for place in running.into_iter().filter(|place| places.contains(place)) {
            let listeners = state.listeners_for(&self.spawner, owner, &place);
            for &session in &sessions {
                if listeners
                    .sessions
                    .get(&session)
                    .is_none_or(Binding::is_finished)
                {
                    let binding = listen(
                        &self.spawner,
                        owner,
                        &place,
                        Some((session, &listeners.daemon)),
                    );
                    listeners.sessions.insert(session, binding);
                }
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
