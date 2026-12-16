//! The daemon owns one lazily started channel per distribution. The launch lock covers only the
//! transition to ready. Concurrent requests use separate streams and never hold that lock.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::join_all;
use h2::client::{Builder, SendRequest};
use h2::{Ping, PingPong};
use http::Request;
use serde::de::DeserializeOwned;
use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_DRAIN_BOUND_MS;
use sidekicks_contracts::daemon::status::DaemonWslDistributionStatus as Status;
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::instant::WireInstant;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, join};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{
    CONNECTION_WINDOW, CONTROL, Control, Distribution, FRAME_BUDGET, OBSERVE, Operation,
    READY_PREFIX, Ready, RuntimeConfig, STREAM_WINDOW, WslStream, invalid_data,
};
use crate::{PipeChild, ProcessRecord, Spawner};

const LIST_DEADLINE: Duration = Duration::from_secs(5);
const READY_DEADLINE: Duration = Duration::from_secs(10);
const COLD_DEADLINE: Duration = Duration::from_secs(60);
const CALL_DEADLINE: Duration = Duration::from_secs(30);
const PING_DEADLINE: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
const BACKOFF_MS: [u64; 5] = [100, 300, 1000, 3000, 10_000];
const READY_LIMIT: u64 = 64 * 1024;
static WAKES: AtomicU64 = AtomicU64::new(0);

/// Allows a distribution launch after a wake even if repeated timeouts blocked earlier starts.
#[cfg(windows)]
pub(crate) fn woke() {
    WAKES.fetch_add(1, Ordering::Relaxed);
}

pub(super) struct Host {
    storage: RuntimeConfig,
    shutdown: CancellationToken,
    health: Mutex<Health>,
    sessions: Mutex<HashMap<WslPlace, Arc<Session>>>,
}

#[derive(Default)]
struct Health {
    has_timed_out: bool,
    blocked: Option<(Instant, WireInstant, u64)>,
}

#[derive(Default)]
struct Session {
    launching: AsyncMutex<()>,
    channel: Mutex<Option<Arc<Channel>>>,
    restart_failure: Mutex<Option<String>>,
}

struct Channel {
    sender: SendRequest<Bytes>,
    control: AsyncMutex<WslStream>,
    ping: AsyncMutex<PingPong>,
    driver: AbortOnDropHandle<()>,
    finished: CancellationToken,
    #[cfg(windows)]
    process: ProcessRecord,
    #[cfg(windows)]
    executable: String,
    clean_exit: Arc<AtomicBool>,
    running: Weak<Mutex<Option<Running>>>,
}

struct Running {
    place: WslPlace,
    changes: watch::Sender<Vec<WslPlace>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.changes
            .send_modify(|places| places.retain(|item| item != &self.place));
    }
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
            health: Mutex::default(),
            sessions: Mutex::default(),
        })
        .map_err(|_duplicate| io::Error::other("the WSL host is already configured"))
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

impl Host {
    fn admit(&self) -> io::Result<()> {
        let mut health = lock(&self.health);
        if self.shutdown.is_cancelled() {
            return Err(stopping());
        }
        if let Some((since, _, wakes)) = health.blocked.as_ref() {
            if since.elapsed() < RETRY_AFTER && WAKES.load(Ordering::Relaxed) == *wakes {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "WSL is not answering. Restarting Windows brings it back.",
                ));
            }
            health.blocked = None;
        }
        Ok(())
    }

    async fn within<T>(
        &self,
        bound: Duration,
        work: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        self.admit()?;
        let result = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(stopping()),
            result = timeout(bound, work) => result.map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed)).and_then(std::convert::identity),
        };
        let mut health = lock(&self.health);
        if result.is_ok() {
            health.has_timed_out = false;
            health.blocked = None;
        } else if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
        {
            if health.has_timed_out {
                health.blocked = Some((
                    Instant::now(),
                    WireInstant::now(),
                    WAKES.load(Ordering::Relaxed),
                ));
            }
            health.has_timed_out = true;
        }
        result
    }
}

/// Lists distributions in the system's order with the default first. Does not boot a distribution.
pub async fn distributions(spawner: &Spawner) -> io::Result<Vec<Distribution>> {
    #[cfg(windows)]
    let read = super::windows::discover(spawner);
    #[cfg(not(windows))]
    let read = std::future::ready(Ok(Vec::new()));
    if let Some(host) = spawner.distributions.host.get() {
        host.within(LIST_DEADLINE, read).await
    } else {
        timeout(LIST_DEADLINE, read).await?
    }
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
            let status = if let Some((_, since, _)) = &health.blocked {
                Status::NotAnswering {
                    since: since.clone(),
                }
            } else if session.live().is_some() {
                Status::Running {}
            } else {
                Status::Stopped {}
            };
            (place.clone(), status)
        })
        .collect()
}

/// Whether background work can reach this distribution through an already running server.
pub fn is_live(spawner: &Spawner, place: &WslPlace) -> bool {
    spawner.distributions.host.get().is_some_and(|host| {
        lock(&host.sessions)
            .get(place)
            .and_then(|session| session.live())
            .is_some()
    })
}

/// Opens an independent duplex stream. A failed operation is never replayed on reconnect.
pub async fn open<R: Operation>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &R,
) -> io::Result<WslStream> {
    let channel = connect(spawner, place).await?;
    channel.checked(channel.open(operation, false)).await
}

/// Opens a background stream on a live guest. It neither starts that guest nor keeps it awake.
pub async fn observe<R: Operation>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &R,
) -> io::Result<Option<WslStream>> {
    let host = host(spawner)?;
    let Some(channel) = lock(&host.sessions)
        .get(place)
        .and_then(|session| session.live())
    else {
        return Ok(None);
    };
    channel
        .checked(channel.open(operation, true))
        .await
        .map(Some)
}

/// Sends a one-reply operation through the distribution's channel.
pub async fn request<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<T> {
    let channel = connect(spawner, place).await?;
    channel.checked(channel.call(operation)).await
}

/// Reads a live guest without starting or restarting it, for a background reading.
pub async fn request_if_running<T: DeserializeOwned>(
    spawner: &Spawner,
    place: &WslPlace,
    operation: &impl Operation,
) -> io::Result<Option<T>> {
    let Some(mut stream) = observe(spawner, place, operation).await? else {
        return Ok(None);
    };
    stream.shutdown().await?;
    stream.read_reply().await.map(Some)
}

/// Drains the live guests together. On timeout, only the pinned Linux server is stopped.
/// A failed stop never terminates the distribution or the person's other work.
pub async fn stop(spawner: &Spawner, remaining: Duration) -> io::Result<()> {
    let Some(host) = spawner.distributions.host.get() else {
        return Ok(());
    };
    host.shutdown.cancel();
    let sessions = std::mem::take(&mut *lock(&host.sessions));
    let deadline =
        Instant::now() + remaining.min(Duration::from_millis(DAEMON_STOP_DRAIN_BOUND_MS));
    let results = join_all(sessions.into_iter().map(|(place, session)| async move {
        // Canceling the host ends the discovery, backoff or launch before we take the channel.
        let _launch = session.launching.lock().await;
        let channel = lock(&session.channel).take();
        let Some(channel) = channel else {
            return Ok(());
        };
        if channel.finished.is_cancelled() {
            return Ok(());
        }
        let drained = tokio::time::timeout_at(deadline, channel.drain()).await;
        if let Ok(Ok(())) = drained {
            return Ok(());
        }
        if channel.finished.is_cancelled() {
            return Ok(());
        }
        #[cfg(windows)]
        let result =
            super::windows::stop_server(spawner, &place, &channel.executable, &channel.process)
                .await;
        #[cfg(not(windows))]
        let result = Err(io::Error::other(format!(
            "{} did not stop",
            place.distro.as_str()
        )));
        channel.driver.abort();
        result
    }))
    .await;
    results.into_iter().collect()
}

impl Session {
    fn live(&self) -> Option<Arc<Channel>> {
        lock(&self.channel)
            .as_ref()
            .filter(|channel| !channel.driver.is_finished())
            .cloned()
    }
}

async fn connect(spawner: &Spawner, place: &WslPlace) -> io::Result<Arc<Channel>> {
    let host = host(spawner)?;
    host.admit()?;
    let known = lock(&host.sessions).get(place).cloned();
    if let Some(channel) = known.as_ref().and_then(|session| session.live()) {
        return Ok(channel);
    }
    let distribution = distributions(spawner)
        .await?
        .into_iter()
        .find(|item| item.place == *place)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not installed.", place.distro.as_str()),
            )
        })?;
    if distribution.version != 2 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "Needs WSL 2"));
    }
    let session = lock(&host.sessions)
        .entry(place.clone())
        .or_default()
        .clone();
    let _launch = session.launching.lock().await;
    host.admit()?;
    if let Some(channel) = session.live() {
        return Ok(channel);
    }
    if let Some(failure) = lock(&session.restart_failure).as_ref() {
        return Err(io::Error::other(failure.clone()));
    }
    let restarting = lock(&session.channel)
        .take()
        .is_some_and(|channel| !channel.clean_exit.load(Ordering::Acquire));
    let mut delays = BACKOFF_MS.into_iter();
    loop {
        host.admit()?;
        if restarting && let Some(delay) = delays.next() {
            tokio::select! {
                () = host.shutdown.cancelled() => return Err(stopping()),
                () = sleep(Duration::from_millis(delay)) => {}
            }
        }
        let bound = if distribution.is_running {
            READY_DEADLINE
        } else {
            COLD_DEADLINE
        };
        let result = host
            .within(
                COLD_DEADLINE + bound,
                launch(spawner, &distribution, &host.storage, bound),
            )
            .await;
        match result {
            Ok(channel) => {
                let channel = Arc::new(channel);
                let active = channel.running.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
                *lock(&session.channel) = Some(Arc::clone(&channel));
                let changes = running(spawner);
                *lock(&active) = Some(Running {
                    place: place.clone(),
                    changes: changes.clone(),
                });
                changes.send_modify(|places| places.push(place.clone()));
                return Ok(channel);
            }
            Err(error) if restarting => {
                if delays.len() == 0 {
                    let mut message = format!(
                        "{} stopped and could not start again. Restarting Windows usually brings it back.",
                        place.distro.as_str()
                    );
                    if error.kind() != io::ErrorKind::TimedOut {
                        message.push('\n');
                        message.push_str(&error.to_string());
                    }
                    *lock(&session.restart_failure) = Some(message.clone());
                    return Err(io::Error::other(message));
                }
                tracing::warn!(%error, "the WSL server could not restart");
            }
            Err(error) => return Err(error),
        }
    }
}

async fn launch(
    spawner: &Spawner,
    distribution: &Distribution,
    storage: &RuntimeConfig,
    bound: Duration,
) -> io::Result<Channel> {
    let ready =
        |child, executable| async move { timeout(bound, handshake(child, executable)).await? };
    #[cfg(windows)]
    return super::windows::launch(spawner, distribution, storage, ready).await;
    #[cfg(not(windows))]
    {
        let _ = (spawner, distribution, storage, ready);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WSL requires Windows",
        ))
    }
}

async fn handshake(child: PipeChild, executable: String) -> io::Result<Channel> {
    #[cfg(not(windows))]
    let _ = executable;
    let PipeChild {
        mut process,
        reader,
        writer,
    } = child;
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    (&mut reader)
        .take(READY_LIMIT)
        .read_until(b'\n', &mut line)
        .await?;
    let Some(payload) = line.strip_prefix(READY_PREFIX.as_bytes()) else {
        return Err(invalid_data(String::from_utf8_lossy(&line).into_owned()));
    };
    let ready: Ready = serde_json::from_slice(payload).map_err(invalid_data)?;
    if ready.protocol_version != CURRENT_PROTOCOL_VERSION || ready.pid == 0 {
        return Err(invalid_data("unexpected WSL server version or process"));
    }
    let (sender, mut connection) = Builder::new()
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .data_frame_budget(FRAME_BUDGET)
        .max_local_error_reset_streams(None)
        .handshake(join(reader, writer))
        .await
        .map_err(io::Error::other)?;
    let ping = connection
        .ping_pong()
        .ok_or_else(|| invalid_data("no WSL ping channel"))?;
    let active = Arc::new(Mutex::new(None));
    let running = Arc::downgrade(&active);
    let clean_exit = Arc::new(AtomicBool::new(false));
    let exited = Arc::clone(&clean_exit);
    let finished = CancellationToken::new();
    let until_exit = finished.clone().drop_guard();
    let driver = AbortOnDropHandle::new(tokio::spawn(async move {
        let _until_exit = until_exit;
        let _active = active;
        tokio::select! {
            ended = process.wait() => match ended {
                Ok(status) if status.success() => exited.store(true, Ordering::Release),
                Ok(status) => tracing::warn!(%status, "the WSL server exited early"),
                Err(error) => tracing::warn!(%error, "the WSL server's exit could not be read"),
            },
            ended = connection => match ended {
                Ok(()) => exited.store(true, Ordering::Release),
                Err(error) => tracing::warn!(%error, "the WSL connection ended early"),
            },
        }
    }));
    let mut control = open_stream(sender.clone(), CONTROL, false).await?;
    let process: ProcessRecord = control.read_reply().await?;
    if process.id() != ready.pid {
        return Err(invalid_data(
            "the WSL server's process changed during startup",
        ));
    }
    Ok(Channel {
        sender,
        control: AsyncMutex::new(control),
        ping: AsyncMutex::new(ping),
        driver,
        running,
        clean_exit,
        finished,
        #[cfg(windows)]
        process,
        #[cfg(windows)]
        executable,
    })
}

impl Channel {
    async fn drain(&self) -> io::Result<()> {
        let mut control = self.control.lock().await;
        control.reply(&Control::Stop).await?;
        control.shutdown().await?;
        tokio::io::copy(&mut *control, &mut tokio::io::sink()).await?;
        self.finished.cancelled().await;
        Ok(())
    }

    async fn checked<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => return result,
            () = sleep(CALL_DEADLINE) => {}
        }
        let mut ping = self.ping.lock().await;
        match timeout(PING_DEADLINE, ping.ping(Ping::opaque())).await {
            Ok(result) => result.map_err(io::Error::other)?,
            Err(elapsed) => {
                self.driver.abort();
                return Err(io::Error::new(io::ErrorKind::TimedOut, elapsed));
            }
        };
        drop(ping);
        work.await
    }

    async fn open<R: Operation>(&self, operation: &R, observing: bool) -> io::Result<WslStream> {
        let mut stream = open_stream(self.sender.clone(), R::SERVICE, observing).await?;
        stream.reply(operation).await?;
        Ok(stream)
    }

    async fn call<T: DeserializeOwned>(&self, operation: &impl Operation) -> io::Result<T> {
        let mut stream = self.open(operation, false).await?;
        stream.shutdown().await?;
        stream.read_reply().await
    }
}

async fn open_stream(
    sender: SendRequest<Bytes>,
    service: &str,
    observing: bool,
) -> io::Result<WslStream> {
    let mut sender = sender.ready().await.map_err(io::Error::other)?;
    let query = if observing {
        format!("?{OBSERVE}")
    } else {
        String::new()
    };
    let request = Request::post(format!("http://wsl/{service}{query}"))
        .body(())
        .map_err(invalid_data)?;
    let (response, output) = sender
        .send_request(request, false)
        .map_err(io::Error::other)?;
    let response = response.await.map_err(io::Error::other)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "WSL returned {}",
            response.status()
        )));
    }
    Ok(WslStream::new(response.into_body(), output))
}
