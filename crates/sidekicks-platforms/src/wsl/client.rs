//! The daemon owns one lazily started channel per distribution. The launch lock covers only the
//! transition to ready. Concurrent requests use separate streams and never hold that lock.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use serde::de::DeserializeOwned;
use sidekicks_contracts::daemon::status::{
    DaemonWslDistributionStatus as Status, DaemonWslRollback,
};
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::{FreeFormText, is_blank};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use super::channel::{Channel, handshake};
use super::{
    Availability, DRAIN, Distribution, Operation, READY_DEADLINE, RuntimeConfig, WslStream,
};
use crate::Spawner;

mod writes;
pub(super) use writes::has_pending;
pub use writes::{
    WritePolicy, WriteStep, check_writes, confirm_relocations, confirm_writes, write_request,
    write_with_checks,
};

pub(super) const LIST_DEADLINE: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_hours(1);
const BACKOFF_MS: [u64; 5] = [100, 300, 1000, 3000, 10_000];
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
    inventory: AsyncMutex<Option<(Instant, Vec<Distribution>)>>,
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
struct Session {
    launching: AsyncMutex<()>,
    channel: Mutex<Option<Arc<Channel>>>,
    restart_failure: Mutex<Option<String>>,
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
            inventory: AsyncMutex::default(),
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

fn host(spawner: &Spawner) -> io::Result<&Host> {
    spawner
        .distributions
        .host
        .get()
        .ok_or_else(|| io::Error::other("no WSL host"))
}

fn stopping() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the WSL host is stopping")
}

fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "WSL is not answering. Restarting Windows brings it back.",
    )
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
        {
            let mut health = lock(&self.health);
            if health.blocked.is_some() {
                return result;
            }
            if result.is_ok() {
                health.has_timed_out = false;
            }
            if !result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
            {
                return result;
            }
            if !health.has_timed_out {
                health.has_timed_out = true;
                return result;
            }
            health.blocked = Some(WireInstant::now());
        }
        tokio::spawn(recover(spawner.clone(), WAKES.subscribe()));
        self.storage
            .store
            .report(Availability::NotAnswering)
            .await?;
        Err(unavailable())
    }

    async fn update_inventory(
        &self,
        cache: &mut Option<(Instant, Vec<Distribution>)>,
        started: Instant,
        rows: Vec<Distribution>,
    ) -> io::Result<Vec<Distribution>> {
        let places = rows.iter().map(|row| row.place.clone()).collect::<Vec<_>>();
        if !cache
            .as_ref()
            .is_some_and(|(_, previous)| previous.iter().map(|row| &row.place).eq(places.iter()))
        {
            self.storage
                .store
                .report(Availability::Inventory(places))
                .await?;
        }
        *cache = Some((started, rows.clone()));
        Ok(rows)
    }
}

// Only the recovery task may launch a new inventory read while WSL is blocked. Existing
// healthy channels remain usable and no stopped distribution is booted for a retry.
async fn recover(spawner: Spawner, mut wakes: watch::Receiver<()>) {
    let Ok(host) = host(&spawner) else { return };
    loop {
        tokio::select! {
            () = host.shutdown.cancelled() => return,
            () = sleep(RETRY_AFTER) => {}
            changed = wakes.changed() => changed.expect("the process owns the wake sender"),
        }
        let mut cache = host.inventory.lock().await;
        let result = tokio::select! {
            () = host.shutdown.cancelled() => return,
            result = read_distributions(&spawner, Purpose::Recovery) => result,
        };
        match result {
            Ok(rows) => {
                *lock(&host.health) = Health::default();
                if let Err(error) = host
                    .update_inventory(&mut cache, Instant::now(), rows)
                    .await
                {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "could not update the WSL inventory after recovery"
                    );
                }
                return;
            }
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "WSL is still unavailable"
            ),
        }
    }
}

async fn read_distributions(spawner: &Spawner, purpose: Purpose) -> io::Result<Vec<Distribution>> {
    #[cfg(windows)]
    let read = super::windows::discover(spawner, purpose);
    #[cfg(not(windows))]
    let read = {
        let _ = (spawner, purpose);
        std::future::ready(Ok(Vec::new()))
    };
    timeout(LIST_DEADLINE, read).await?
}

/// Lists distributions in the system's order with the default first. Does not boot a distribution.
pub async fn distributions(spawner: &Spawner) -> io::Result<Vec<Distribution>> {
    let Some(host) = spawner.distributions.host.get().filter(|_| super::CAN_HOST) else {
        return read_distributions(spawner, Purpose::Work).await;
    };
    host.admit(Purpose::Work)?;
    let started = Instant::now();
    let mut cache = host.inventory.lock().await;
    if let Some((when, rows)) = cache.as_ref()
        && *when >= started
    {
        return Ok(rows.clone());
    }
    let rows = host
        .attempt(spawner, read_distributions(spawner, Purpose::Work))
        .await?;
    host.update_inventory(&mut cache, Instant::now(), rows)
        .await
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

fn live_channel(spawner: &Spawner, place: &WslPlace) -> Option<Arc<Channel>> {
    let host = spawner.distributions.host.get()?;
    if host.shutdown.is_cancelled() {
        return None;
    }
    lock(&host.sessions).get(place)?.live()
}

/// Opens an independent duplex stream. A failed operation is never replayed on reconnect.
pub async fn open<R: Operation>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &R,
) -> io::Result<WslStream> {
    let channel = connect(spawner, place, LaunchPolicy::AllowBoot, None).await?;
    channel.open(operation, false).await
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
    channel.open(operation, true).await.map(Some)
}

/// Sends a one-reply operation through the distribution's channel.
pub async fn request<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<T> {
    let channel = connect(spawner, place, LaunchPolicy::AllowBoot, None).await?;
    channel
        .call(operation, false, Instant::now() + super::CALL_DEADLINE)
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
        .call(operation, policy == LaunchPolicy::RunningOnly, deadline)
        .await
}

/// Reads a live guest without starting or restarting it, for a background reading.
pub async fn request_if_running<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<Option<T>> {
    let Some(channel) = live_channel(spawner, place) else {
        return Ok(None);
    };
    channel
        .call(operation, true, Instant::now() + super::CALL_DEADLINE)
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
        let _launching = tokio::time::timeout_at(deadline, session.launching.lock()).await?;
        lock(&host.sessions).remove(&place);
        Ok::<_, io::Error>(())
    }))
    .await;
    results.into_iter().collect()
}

impl Session {
    fn live(&self) -> Option<Arc<Channel>> {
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
    let distribution = within_budget(deadline, distributions(spawner))
        .await?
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
    let session = {
        let mut sessions = lock(&host.sessions);
        if host.shutdown.is_cancelled() {
            return Err(stopping());
        }
        sessions.entry(place.clone()).or_default().clone()
    };
    let _launch = within_budget(deadline, async {
        tokio::select! {
            () = host.shutdown.cancelled() => Err(stopping()),
            guard = session.launching.lock() => Ok(guard),
        }
    })
    .await?;
    host.admit(Purpose::Work)?;
    if let Some(channel) = session.live() {
        return Ok(channel);
    }
    if let Some(failure) = lock(&session.restart_failure).as_ref() {
        return Err(io::Error::other(failure.clone()));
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
    let restarting = restarting && policy == LaunchPolicy::AllowBoot;
    let mut delays = BACKOFF_MS.into_iter();
    loop {
        host.admit(Purpose::Work)?;
        if restarting && let Some(delay) = delays.next() {
            tokio::select! {
                () = host.shutdown.cancelled() => return Err(stopping()),
                result = within_budget(deadline, async {
                    sleep(Duration::from_millis(delay)).await;
                    Ok(())
                }) => result?,
            }
        }
        if deadline.is_some_and(|end| end <= Instant::now()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let start = launch(spawner, &distribution, &host.storage, policy);
        let result = host.attempt(spawner, within_budget(deadline, start)).await;
        match result {
            Ok((channel, rollback)) => {
                let channel = Arc::new(channel);
                let mut slot = lock(&session.channel);
                if host.shutdown.is_cancelled() {
                    return Err(stopping());
                }
                *slot = Some(Arc::clone(&channel));
                drop(slot);
                channel.publish(place, running(spawner))?;
                if host.shutdown.is_cancelled() {
                    return Err(stopping());
                }
                *lock(&session.rollback) = rollback;
                return Ok(channel);
            }
            Err(error)
                if restarting
                    && deadline.is_none_or(|end| end > Instant::now())
                    && !host.shutdown.is_cancelled()
                    && unavailable_since(spawner).is_none() =>
            {
                if delays.len() == 0 {
                    let mut message = format!(
                        "{} stopped and could not start again. \
                         Restarting Windows usually brings it back.",
                        place.distro.as_str()
                    );
                    let detail = (error.kind() != io::ErrorKind::TimedOut)
                        .then(|| {
                            error
                                .to_string()
                                .replace('\0', "�")
                                .chars()
                                .take(ERROR_MESSAGE_MAX_LEN)
                                .collect::<String>()
                        })
                        .filter(|text| !is_blank(text))
                        .map(FreeFormText::new)
                        .transpose()
                        .map_err(io::Error::other)?;
                    if let Some(text) = &detail {
                        message.push('\n');
                        message.push_str(text.as_str());
                    }
                    host.storage
                        .store
                        .report(Availability::RestartFailed {
                            place: place.clone(),
                            error: detail,
                        })
                        .await?;
                    *lock(&session.restart_failure) = Some(message.clone());
                    return Err(io::Error::other(message));
                }
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the WSL server could not restart"
                );
            }
            Err(error) => return Err(error),
        }
    }
}

async fn launch(
    spawner: &Spawner,
    distribution: &Distribution,
    storage: &RuntimeConfig,
    policy: LaunchPolicy,
) -> io::Result<(Channel, Option<DaemonWslRollback>)> {
    let ready = |child, executable, version, marker| async move {
        timeout(
            READY_DEADLINE,
            handshake(child, executable, version, marker),
        )
        .await?
    };
    #[cfg(windows)]
    return super::windows::launch(spawner, distribution, storage, policy, ready).await;
    #[cfg(not(windows))]
    {
        let _ = (spawner, distribution, storage, policy, ready);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WSL requires Windows",
        ))
    }
}
