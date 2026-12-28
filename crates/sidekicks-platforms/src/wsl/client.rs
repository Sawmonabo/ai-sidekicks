//! The daemon owns one lazily started channel per distribution. The launch lock covers startup
//! and its outcome. Concurrent requests use separate streams and never hold that lock.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt as _;
use futures_util::future::{OptionFuture, join_all};
use serde::de::DeserializeOwned;
use sidekicks_contracts::daemon::status::{
    DaemonWslDistributionStatus as Status, DaemonWslRollback,
};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::instant::WireInstant;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::channel::{Channel, StreamKind};
use super::{Availability, DRAIN, Distribution, Operation, RuntimeConfig, WslStream};
use crate::Spawner;

mod restart;
mod writes;
use restart::{Launch, Restarts};
pub(super) use writes::has_pending;
pub use writes::{
    WritePolicy, WriteStep, check_writes, confirm_relocations, confirm_writes, write_request,
    write_with_checks,
};

pub(super) const LIST_DEADLINE: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_hours(1);
static WAKES: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

/// Retries a blocked WSL inventory immediately after the machine wakes.
#[cfg(windows)]
pub(crate) fn woke() {
    WAKES.send_replace(());
}

/// Whether establishing the server may also start the distribution.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchPolicy {
    /// An explicit action can start a stopped distribution.
    AllowBoot,
    /// An inventory read can reach only a distribution Windows still reports running.
    RunningOnly,
}

// The recovery inventory alone may run while WSL is unresponsive. Cleanup can
// outlive shutdown, but must also respect an unresponsive host.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Work,
    Recovery,
    #[cfg(windows)]
    Cleanup,
}

impl Purpose {
    #[cfg(windows)]
    pub(super) fn admit(self, spawner: &Spawner) -> io::Result<()> {
        if let Some(host) = spawner.distributions.host.get() {
            host.admit(self)?;
        }
        Ok(())
    }

    fn needs_running_host(self) -> bool {
        match self {
            Self::Work | Self::Recovery => true,
            #[cfg(windows)]
            Self::Cleanup => false,
        }
    }
}

pub(super) struct Host {
    storage: RuntimeConfig,
    shutdown: CancellationToken,
    stopping: AsyncMutex<()>,
    health: Mutex<Health>,
    inventory: Arc<AsyncMutex<Inventory>>,
    sessions: Mutex<HashMap<WslPlace, Arc<Session>>>,
    // A lost reply leaves only the exact server's retirement as evidence.
    unfinished: Mutex<HashMap<PathBuf, Vec<GuestWrites>>>,
}

struct GuestWrites {
    retired: Arc<CancellationToken>,
    pending: usize,
    relocation: Option<CancellationToken>,
}

#[derive(Default)]
struct Health {
    has_timed_out: bool,
    blocked: Option<WireInstant>,
}

#[derive(Default)]
struct Inventory {
    snapshot: Option<(Instant, Vec<Distribution>)>,
    unreported: bool,
    cleanup_failure: Option<Arc<io::Error>>,
}

// One observed WSL 2 registration. Reusing a distribution name never reuses
// its channel, an outstanding restart attempt or the previous runtime's rollback.
#[derive(Default)]
struct Session {
    launching: Arc<AsyncMutex<Restarts>>,
    channel: Mutex<Option<Arc<Channel>>>,
    removed: CancellationToken,
    rollback: Mutex<Option<DaemonWslRollback>>,
}

fn running(spawner: &Spawner) -> &watch::Sender<Vec<WslPlace>> {
    spawner
        .distributions
        .running
        .get_or_init(|| watch::channel(Vec::new()).0)
}

/// The set of guests currently serving requests. Subscribing never starts a distribution.
pub fn running_distributions(spawner: &Spawner) -> watch::Receiver<Vec<WslPlace>> {
    running(spawner).subscribe()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Registers the host's private storage with the process spawner. This never starts WSL.
pub fn configure(spawner: &Spawner, storage: RuntimeConfig) -> io::Result<()> {
    spawner
        .distributions
        .host
        .set(Host {
            storage,
            shutdown: CancellationToken::new(),
            stopping: AsyncMutex::default(),
            health: Mutex::default(),
            inventory: Arc::default(),
            sessions: Mutex::default(),
            unfinished: Mutex::default(),
        })
        .map_err(|_duplicate| io::Error::other("the WSL host is already configured"))
}

/// Whether this spawner belongs to a Windows host with a private fixture home.
pub fn is_isolated_host(spawner: &Spawner) -> bool {
    super::is_host(spawner)
        && spawner
            .distributions
            .host
            .get()
            .is_some_and(|host| host.storage.is_isolated)
}

/// The part of a Windows-owned folder below the private mount, expressed as a Linux path.
pub fn data_relative(spawner: &Spawner, path: &Path) -> io::Result<PathBuf> {
    let relative = path
        .strip_prefix(&host(spawner)?.storage.data)
        .map_err(io::Error::other)?;
    let mut names = Vec::new();
    for part in relative.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(io::Error::other(
                "a storage path must remain under the data folder",
            ));
        };
        names.push(
            name.to_str()
                .ok_or_else(|| io::Error::other("a storage path is not Unicode"))?,
        );
    }
    Ok(names.join("/").into())
}

pub(super) fn host(spawner: &Spawner) -> io::Result<&Host> {
    spawner
        .distributions
        .host
        .get()
        .ok_or_else(|| io::Error::other("no WSL host"))
}

fn stopping() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the WSL host is stopping")
}

#[derive(Debug, thiserror::Error)]
#[error("WSL stopped")]
pub(super) struct DistributionStopped;

fn distribution_changed() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "The WSL distribution changed.")
}

#[derive(Debug, thiserror::Error)]
#[error("WSL is not answering. Restarting Windows brings it back.")]
struct NotAnswering;

fn unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, NotAnswering)
}

impl Host {
    fn admit(&self, purpose: Purpose) -> io::Result<()> {
        if purpose.needs_running_host() && self.shutdown.is_cancelled() {
            return Err(stopping());
        }
        if purpose != Purpose::Recovery && lock(&self.health).blocked.is_some() {
            return Err(unavailable());
        }
        Ok(())
    }

    async fn attempt<T>(
        &self,
        spawner: &Spawner,
        work: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        self.admit(Purpose::Work)?;
        let result = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(stopping()),
            result = work => result,
        };
        let (wakes, since) = {
            let mut health = lock(&self.health);
            let Err(error) = &result else {
                if health.blocked.is_none() {
                    health.has_timed_out = false;
                }
                return result;
            };
            // Keep the host classification even if recovery succeeds before
            // the failed launch reaches the distribution's restart counter.
            if health.blocked.is_some() {
                return Err(unavailable());
            }
            if error.kind() != io::ErrorKind::TimedOut
                || error
                    .get_ref()
                    .is_some_and(<dyn std::error::Error + Send + Sync>::is::<NotAnswering>)
            {
                return result;
            }
            if !health.has_timed_out {
                health.has_timed_out = true;
                return result;
            }
            let wakes = WAKES.subscribe();
            let since = WireInstant::now();
            health.blocked = Some(since.clone());
            (wakes, since)
        };
        tokio::spawn(recover(spawner.clone(), wakes, since));
        Err(unavailable())
    }

    async fn lock_inventory(&self) -> io::Result<OwnedMutexGuard<Inventory>> {
        let cache = Arc::clone(&self.inventory).lock_owned().await;
        // Retry a failed commit before a new observation can obscure a removal.
        self.commit_inventory(cache, Vec::new()).await
    }

    async fn update_inventory(
        &self,
        mut cache: OwnedMutexGuard<Inventory>,
        started: Instant,
        rows: Vec<Distribution>,
    ) -> io::Result<OwnedMutexGuard<Inventory>> {
        // Only a complete inventory can retire a registration. Conversion to WSL 1
        // ends the WSL 2 processes but keeps the distribution's stored runtime.
        let mut retired = Vec::new();
        lock(&self.sessions).retain(|place, session| {
            if rows
                .iter()
                .any(|row| row.place == *place && row.version == 2)
            {
                return true;
            }
            session.removed.cancel();
            retired.push(Arc::clone(session));
            false
        });
        for session in &retired {
            let channel = lock(&session.channel).take();
            if let Some(channel) = channel {
                channel.distribution_removed();
            }
        }
        cache.unreported = !cache.snapshot.as_ref().is_some_and(|(_, previous)| {
            previous
                .iter()
                .map(|row| &row.place)
                .eq(rows.iter().map(|row| &row.place))
        });
        cache.snapshot = Some((started, rows));
        self.commit_inventory(cache, retired).await
    }

    // Transfer the inventory lock with the observed change. A caller timing out
    // cannot admit a replacement while an old launch can still queue an install.
    async fn commit_inventory(
        &self,
        mut cache: OwnedMutexGuard<Inventory>,
        retired: Vec<Arc<Session>>,
    ) -> io::Result<OwnedMutexGuard<Inventory>> {
        if retired.is_empty() && !cache.unreported {
            return Ok(cache);
        }
        let store = Arc::clone(&self.storage.store);
        tokio::spawn(async move {
            let mut failed = false;
            for session in retired {
                if let Err(error) = session.launching.lock().await.check_cleanup() {
                    cache.cleanup_failure = Some(Arc::new(error));
                    failed = true;
                }
            }
            if cache.unreported {
                let (_, rows) = cache.snapshot.as_ref().expect("an observed inventory");
                let places = rows.iter().map(|row| row.place.clone()).collect();
                store.report(Availability::Inventory(places)).await?;
                cache.unreported = false;
            }
            if failed && let Some(error) = &cache.cleanup_failure {
                return Err(io::Error::other(Arc::clone(error)));
            }
            Ok(cache)
        })
        .await?
    }
}

// One outage owns its notice and wake/hour retries, independent of the caller
// that missed the deadline. A slow append must not hold up the recovery probe.
async fn recover(spawner: Spawner, mut wakes: watch::Receiver<()>, since: WireInstant) {
    let Ok(host) = host(&spawner) else { return };
    let mut delivered = false;
    let mut recovered = false;
    let mut notice = None;
    while !recovered || !delivered {
        if !delivered && notice.is_none() {
            notice = Some(host.storage.store.report(Availability::NotAnswering {
                since: since.clone(),
            }));
        }
        let next = retry_after_wake(host, &spawner, &mut wakes, recovered);
        tokio::pin!(next);
        recovered = loop {
            tokio::select! {
                () = host.shutdown.cancelled() => return,
                Some(result) = OptionFuture::from(notice.as_mut()) => {
                    notice = None;
                    match result {
                        Ok(()) if recovered => return,
                        Ok(()) => delivered = true,
                        Err(error) => tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "could not report the WSL outage"
                        ),
                    }
                }
                success = &mut next => break success,
            }
        };
    }
}

// Only this owner may probe a blocked host. A pending notice after recovery
// uses the same retry schedule without starting another WSL command.
async fn retry_after_wake(
    host: &Host,
    spawner: &Spawner,
    wakes: &mut watch::Receiver<()>,
    recovered: bool,
) -> bool {
    tokio::select! {
        () = sleep(RETRY_AFTER) => {}
        changed = wakes.changed() => changed.expect("the process owns the wake sender"),
    }
    if recovered {
        return true;
    }
    let cache = match host.lock_inventory().await {
        Ok(cache) => cache,
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "could not save the WSL inventory"
            );
            return false;
        }
    };
    match read_distributions(spawner, Purpose::Recovery).await {
        Ok(None) => false,
        Ok(Some(rows)) => {
            *lock(&host.health) = Health::default();
            if let Err(error) = host.update_inventory(cache, Instant::now(), rows).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "could not update the WSL inventory after recovery"
                );
            }
            true
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "WSL is still unavailable"
            );
            false
        }
    }
}

async fn read_distributions(
    spawner: &Spawner,
    purpose: Purpose,
) -> io::Result<Option<Vec<Distribution>>> {
    #[cfg(windows)]
    let read = super::windows::discover(spawner, purpose);
    #[cfg(not(windows))]
    let read = {
        let _ = (spawner, purpose);
        std::future::ready(Ok(None))
    };
    timeout(LIST_DEADLINE, read).await?
}

/// Lists distributions in the system's order with the default first. Does not boot a distribution.
pub async fn distributions(spawner: &Spawner) -> io::Result<Vec<Distribution>> {
    with_inventory(spawner, Ok).await
}

/// Read a fresh list before removing recorded installations. A missing WSL executable
/// cannot establish that a guest was unregistered. This never starts a distribution.
pub async fn cleanup_inventory(spawner: &Spawner) -> io::Result<Vec<Distribution>> {
    read_distributions(spawner, Purpose::Work)
        .await?
        .ok_or_else(wsl_unavailable)
}

fn wsl_unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "WSL is unavailable.")
}

// Select a launch while the inventory is still current. A competing refresh
// cannot remove and re-add the name between discovery and selecting its lifetime.
async fn with_inventory<T>(
    spawner: &Spawner,
    select: impl FnOnce(Vec<Distribution>) -> io::Result<T>,
) -> io::Result<T> {
    let Some(host) = spawner.distributions.host.get().filter(|_| super::CAN_HOST) else {
        return select(
            read_distributions(spawner, Purpose::Work)
                .await?
                .unwrap_or_default(),
        );
    };
    host.admit(Purpose::Work)?;
    let started = Instant::now();
    let cache = host.lock_inventory().await?;
    if let Some((when, rows)) = cache.snapshot.as_ref()
        && *when >= started
    {
        return select(rows.clone());
    }
    let Some(rows) = host
        .attempt(spawner, async {
            let rows = read_distributions(spawner, Purpose::Work).await?;
            if rows.is_none()
                && cache
                    .snapshot
                    .as_ref()
                    .is_some_and(|(_, previous)| !previous.is_empty())
            {
                return Err(wsl_unavailable());
            }
            Ok(rows)
        })
        .await?
    else {
        return select(Vec::new());
    };
    let cache = host.update_inventory(cache, started, rows).await?;
    let (_, rows) = cache
        .snapshot
        .as_ref()
        .expect("the inventory just observed");
    select(rows.clone())
}

/// When new launches were suspended, including for sessions with no previous connection.
pub fn unavailable_since(spawner: &Spawner) -> Option<WireInstant> {
    lock(&spawner.distributions.host.get()?.health)
        .blocked
        .clone()
}

/// The last failed upgrade that left a distribution running its previous release.
pub fn rollback(spawner: &Spawner, place: &WslPlace) -> Option<DaemonWslRollback> {
    let session = lock(&spawner.distributions.host.get()?.sessions)
        .get(place)
        .cloned()?;
    lock(&session.rollback).clone()
}

/// Reads known connections without launching a distribution or waiting for a starting channel.
pub fn statuses(spawner: &Spawner) -> Vec<(WslPlace, Status)> {
    let Some(host) = spawner.distributions.host.get() else {
        return Vec::new();
    };
    let health = lock(&host.health);
    lock(&host.sessions)
        .iter()
        .map(|(place, session)| {
            let status = if session.live().is_some() {
                Status::Running {}
            } else if let Some(since) = &health.blocked {
                Status::NotAnswering {
                    since: since.clone(),
                }
            } else {
                Status::Stopped {}
            };
            (place.clone(), status)
        })
        .collect()
}

/// Whether background work can reach this distribution through an already running server.
pub fn is_live(spawner: &Spawner, place: &WslPlace) -> bool {
    live_channel(spawner, place).is_some()
}

/// Follows the currently serving channel. Losing it ends the token even if
/// another channel for the same name is already live.
pub fn server_disconnect(spawner: &Spawner, place: &WslPlace) -> Option<CancellationToken> {
    Some(live_channel(spawner, place)?.disconnect_token())
}

pub(super) fn live_channel(spawner: &Spawner, place: &WslPlace) -> Option<Arc<Channel>> {
    let host = spawner.distributions.host.get()?;
    if host.shutdown.is_cancelled() {
        return None;
    }
    lock(&host.sessions).get(place)?.live()
}

// Authorize the last, synchronous resume against the same registry as removal.
// The distribution name alone cannot identify the server after a new install.
#[cfg(windows)]
pub(super) fn resume_stop(
    spawner: &Spawner,
    place: &WslPlace,
    retired: &Arc<CancellationToken>,
    pending: crate::windows::pipe_child::SuspendedWsl,
) -> io::Result<Option<crate::PipeChild>> {
    let sessions = lock(&host(spawner)?.sessions);
    let Some(session) = sessions.get(place) else {
        return Ok(None);
    };
    let channel = lock(&session.channel);
    if retired.is_cancelled()
        || !channel
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(&live.retired, retired))
    {
        return Ok(None);
    }
    pending.resume().map(Some)
}

/// Opens an independent duplex stream. A failed operation is never replayed on reconnect.
pub async fn open<R: Operation>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &R,
) -> io::Result<WslStream> {
    let channel = connect(spawner, place, LaunchPolicy::AllowBoot, None).await?;
    channel.open(operation, StreamKind::Foreground).await
}

/// Opens a background stream on a live guest. It neither starts that guest nor keeps it awake.
pub async fn observe<R: Operation>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &R,
) -> io::Result<Option<WslStream>> {
    let Some(channel) = live_channel(spawner, place) else {
        return Ok(None);
    };
    channel
        .open(operation, StreamKind::Observer)
        .await
        .map(Some)
}

/// Sends a one-reply operation through the distribution's channel.
pub async fn request<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<T> {
    let channel = connect(spawner, place, LaunchPolicy::AllowBoot, None).await?;
    channel
        .call(
            operation,
            StreamKind::Foreground,
            Instant::now() + super::CALL_DEADLINE,
            WslStream::read_reply,
        )
        .await
}

/// Checks a provider under a single deadline, including the time spent
/// establishing the channel. Scheduled work uses [`request_if_running`].
pub async fn request_for_check<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
    policy: LaunchPolicy,
) -> io::Result<T> {
    let deadline = Instant::now() + super::CALL_DEADLINE;
    let channel = connect(spawner, place, policy, Some(deadline)).await?;
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    channel
        .call(
            operation,
            match policy {
                LaunchPolicy::RunningOnly => StreamKind::Observer,
                LaunchPolicy::AllowBoot => StreamKind::Foreground,
            },
            deadline,
            WslStream::read_reply,
        )
        .await
}

/// Reads a live guest without starting or restarting it, for a background reading.
pub async fn request_if_running<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<Option<T>> {
    request_if_running_with(spawner, place, operation, WslStream::read_reply).await
}

/// Read a complete response, including any binary frames, under one channel deadline.
/// Return none without starting a guest and propagate channel and decoding failures.
pub async fn request_if_running_with<T>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
    read: impl AsyncFnOnce(&mut WslStream) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let Some(channel) = live_channel(spawner, place) else {
        return Ok(None);
    };
    channel
        .call(
            operation,
            StreamKind::Observer,
            Instant::now() + super::CALL_DEADLINE,
            read,
        )
        .await
        .map(Some)
}

#[cfg(windows)]
pub(super) fn check_storage_removal(
    spawner: &Spawner,
    data: &Path,
    is_isolated: bool,
) -> io::Result<()> {
    if let Some(host) = spawner.distributions.host.get() {
        if host.storage.data != data || host.storage.is_isolated != is_isolated {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "another WSL installation is configured",
            ));
        }
        if !host.shutdown.is_cancelled() || !lock(&host.sessions).is_empty() {
            return Err(io::Error::other("the WSL runtime is still in use"));
        }
        // A retired registration leaves the session table before its launch
        // finishes unwinding. Its inventory hold still protects storage.
        let inventory = host.inventory.try_lock().map_err(io::Error::other)?;
        if let Some(error) = &inventory.cleanup_failure {
            return Err(io::Error::other(Arc::clone(error)));
        }
    }
    Ok(())
}

/// Drains the live guests together. On timeout, only the pinned Linux server is stopped.
/// A failed stop never terminates the distribution or the person's other work.
pub async fn stop(spawner: &Spawner, remaining: Duration) -> io::Result<()> {
    let Some(host) = spawner.distributions.host.get() else {
        return Ok(());
    };
    host.shutdown.cancel();
    let deadline = Instant::now() + remaining.min(DRAIN);
    let _stopping = host.stopping.lock().await;
    let sessions = lock(&host.sessions).clone();
    let results = join_all(sessions.into_iter().map(|(place, session)| async move {
        // The publication lock is held only for an in-memory swap. A canceled launch
        // cannot publish after shutdown, even when its caller has stopped polling it.
        let channel = lock(&session.channel).clone();
        if let Some(channel) = channel {
            channel.retire(spawner, &place, deadline).await?;
        }
        let launching = timeout_at(deadline, session.launching.lock()).await?;
        launching.check_cleanup()?;
        lock(&host.sessions).remove(&place);
        Ok::<_, io::Error>(())
    }))
    .await;
    results.into_iter().collect::<io::Result<()>>()?;
    // A removed registration can still own the last installation write.
    // Finish its inventory commit before handing storage to offline cleanup.
    let inventory = timeout_at(deadline, host.lock_inventory()).await??;
    if let Some(error) = &inventory.cleanup_failure {
        return Err(io::Error::other(Arc::clone(error)));
    }
    Ok(())
}

impl Session {
    fn live(&self) -> Option<Arc<Channel>> {
        if self.removed.is_cancelled() {
            return None;
        }
        lock(&self.channel)
            .as_ref()
            .filter(|channel| channel.is_live())
            .cloned()
    }
}

// An expired caller waiting for an inventory, a peer launch or a backoff is
// not a failed WSL command. Only the launch owner reports a missed deadline.
async fn within_budget<T>(
    deadline: Option<Instant>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    match deadline {
        Some(end) if end <= Instant::now() => Err(io::ErrorKind::TimedOut.into()),
        Some(end) => timeout_at(end, work).await?,
        None => work.await,
    }
}

async fn connect(
    spawner: &Spawner,
    place: &WslPlace,
    policy: LaunchPolicy,
    deadline: Option<Instant>,
) -> io::Result<Arc<Channel>> {
    if let Some(channel) = live_channel(spawner, place) {
        return Ok(channel);
    }
    let host = host(spawner)?;
    let selection = with_inventory(spawner, |rows| {
        let distribution = rows
            .into_iter()
            .find(|item| item.place == *place)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "No WSL distribution named {} is on this computer.",
                        place.distro.as_str()
                    ),
                )
            })?;
        if distribution.version != 2 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "Needs WSL 2"));
        }
        let mut sessions = lock(&host.sessions);
        if host.shutdown.is_cancelled() {
            return Err(stopping());
        }
        let session = sessions.entry(place.clone()).or_default().clone();
        Ok((distribution, session))
    });
    let (distribution, session) = within_budget(deadline, selection).await?;
    let connecting = connect_selected(spawner, host, &distribution, &session, policy, deadline);
    tokio::select! {
        biased;
        () = session.removed.cancelled() => Err(distribution_changed()),
        result = connecting => result,
    }
}

async fn connect_selected(
    spawner: &Spawner,
    host: &Host,
    distribution: &Distribution,
    session: &Arc<Session>,
    policy: LaunchPolicy,
    deadline: Option<Instant>,
) -> io::Result<Arc<Channel>> {
    let place = &distribution.place;
    let mut restarts = within_budget(deadline, async {
        tokio::select! {
            () = host.shutdown.cancelled() => Err(stopping()),
            guard = Arc::clone(&session.launching).lock_owned() => Ok(guard),
        }
    })
    .await?;
    host.admit(Purpose::Work)?;
    if session.removed.is_cancelled() {
        return Err(distribution_changed());
    }
    if let Some(channel) = session.live() {
        return Ok(channel);
    }
    if restarts.exhausted() {
        return Err(Restarts::report(restarts, host, place, deadline).await);
    }
    if policy == LaunchPolicy::RunningOnly && !distribution.is_running {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            DistributionStopped,
        ));
    }
    let previous = lock(&session.channel).clone();
    let restarting = if let Some(channel) = previous {
        let retiring = channel.retire(spawner, place, Instant::now() + DRAIN);
        tokio::select! {
            biased;
            () = host.shutdown.cancelled() => return Err(stopping()),
            result = within_budget(deadline, retiring) => result?,
        }
        !channel.exited_cleanly()
    } else {
        false
    };
    loop {
        host.admit(Purpose::Work)?;
        if restarting {
            tokio::select! {
                () = host.shutdown.cancelled() => return Err(stopping()),
                result = within_budget(deadline, restarts.wait()) => result?,
            }
        }
        if session.removed.is_cancelled() {
            return Err(distribution_changed());
        }
        // Poll once under the caller's admission and deadline. Only an in-flight
        // launch continues after cancellation. Further retries need this caller.
        let attempt = restart::attempt(
            spawner.clone(),
            distribution.clone(),
            Arc::clone(session),
            policy,
            restarting,
            restarts,
        );
        let outcome = within_budget(deadline, async move {
            let mut attempt = Box::pin(attempt);
            if let Some(outcome) = attempt.as_mut().now_or_never() {
                return outcome;
            }
            tokio::spawn(attempt).await?
        })
        .await?;
        match outcome {
            Launch::Ready(_) if host.shutdown.is_cancelled() => return Err(stopping()),
            Launch::Ready(_) if session.removed.is_cancelled() => {
                return Err(distribution_changed());
            }
            Launch::Ready(channel) => return Ok(channel),
            Launch::Retry(guard) => restarts = guard,
        }
    }
}
