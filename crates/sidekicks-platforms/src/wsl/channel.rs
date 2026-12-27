//! One HTTP/2 connection and the distinct lifetime of the relay process that carries it.

use std::io::{self, Seek as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use h2::client::{Builder, SendRequest};
use h2::{Ping, PingPong};
use http::Request;
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, join};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::stream::{PUBLISHER, PUBLISHER_VERSION};
use super::{
    CALL_DEADLINE, CONNECTION_WINDOW, CONTROL, Control, DRAIN, FRAME_BUDGET, MountChallenge,
    MountProof, OBSERVE, Operation, READY_PREFIX, Ready, STREAM_WINDOW, WslStream, invalid_data,
};
use crate::{PipeChild, ProcessRecord, Spawner};

const READY_LIMIT: u64 = 64 * 1024;
const PING_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamKind {
    Foreground,
    Observer,
    Publisher,
}

// The launch owner holds both guest scripts across the cancellable setup.
// Only a new mount has a pending decision. A verified existing one stays put.
#[derive(Default)]
pub(super) struct PendingSetup {
    #[cfg(windows)]
    pub(super) mount: Option<PendingScript>,
    #[cfg(windows)]
    pub(super) command: Option<PendingScript>,
    #[cfg(windows)]
    pub(super) parents: Option<Arc<Vec<std::fs::File>>>,
    pub(super) replacement: Option<super::InstalledRuntime>,
}

#[cfg(windows)]
pub(super) struct PendingScript {
    pub(super) child: PipeChild,
    pub(super) prefix: Vec<u8>,
}

pub(super) struct Channel {
    sender: SendRequest<Bytes>,
    control: AsyncMutex<WslStream>,
    ping: Arc<AsyncMutex<PingPong>>,
    driver: AbortOnDropHandle<()>,
    ready: AtomicBool,
    disconnected: CancellationToken,
    exited: CancellationToken,
    clean_exit: Arc<AtomicBool>,
    // An individual channel can be replaced after an unsuccessful relay exit.
    // Only a clean exit or a confirmed server stop settles unfinished writes.
    pub(super) retired: Arc<CancellationToken>,
    running: Weak<Mutex<Option<Running>>>,
    #[cfg(windows)]
    process: ProcessRecord,
    #[cfg(windows)]
    executable: String,
}

struct Running {
    place: WslPlace,
    changes: watch::Sender<Vec<WslPlace>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // A new registration may already have published the same name.
        self.changes.send_modify(|places| {
            if let Some(index) = places.iter().position(|item| item == &self.place) {
                places.remove(index);
            }
        });
    }
}

pub(super) async fn handshake(
    child: PipeChild,
    executable: String,
    version: ReleaseVersion,
    marker: Arc<MountChallenge>,
) -> io::Result<Channel> {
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
    let Some(payload) = line
        .strip_prefix(READY_PREFIX.as_bytes())
        .filter(|line| line.ends_with(b"\n"))
    else {
        // wsl.exe writes launch failures to stdout. Read the whole bounded diagnostic.
        let room = READY_LIMIT - line.len() as u64;
        reader.take(room).read_to_end(&mut line).await?;
        #[cfg(windows)]
        let message = super::windows::decode(&line);
        #[cfg(not(windows))]
        let message = String::from_utf8_lossy(&line).into_owned();
        return Err(invalid_data(message));
    };
    let ready: Ready = serde_json::from_slice(payload).map_err(invalid_data)?;
    if ready.protocol_version != CURRENT_PROTOCOL_VERSION
        || ready.release != version
        || ready.pid == 0
    {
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
    let clean = Arc::clone(&clean_exit);
    let disconnected = CancellationToken::new();
    let disconnect = disconnected.clone().drop_guard();
    let close = disconnected.clone();
    let exited = CancellationToken::new();
    let child_exited = exited.clone();
    let retired = Arc::new(CancellationToken::new());
    let clean_retirement = Arc::clone(&retired);
    let driver = AbortOnDropHandle::new(tokio::spawn(async move {
        // The HTTP/2 peer may close stdout before exiting. Keep the Job handle and wait
        // alive until the relay really ends, even if the connection is already gone.
        let wait = process.wait();
        tokio::pin!(wait);
        let status = tokio::select! {
            status = &mut wait => Some(status),
            ended = connection => {
                if let Err(error) = ended {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error, "the WSL connection ended early"
                    );
                }
                None
            },
            () = close.cancelled() => None,
        };
        drop(disconnect);
        drop(active);
        let status = if let Some(status) = status {
            status
        } else {
            // A dead transport must not strand a relay job if no new request ever arrives.
            let Ok(status) = timeout(DRAIN + super::STOP_SERVER_BOUND, wait).await else {
                tracing::warn!("the WSL relay did not exit after its channel closed");
                return;
            };
            status
        };
        match status {
            Ok(status) => {
                clean.store(status.success(), Ordering::Release);
                if status.success() {
                    clean_retirement.cancel();
                }
                child_exited.cancel();
                if !status.success() {
                    tracing::warn!(%status, "the WSL server exited early");
                }
            }
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the WSL server's exit could not be read"
            ),
        }
    }));
    let mut control = open_stream(sender.clone(), CONTROL, StreamKind::Foreground).await?;
    // The guest now holds both roots. A copy made during installation or
    // an earlier launch attempt cannot answer this channel's fresh check.
    let selected = Arc::clone(&marker);
    let expected = tokio::task::spawn_blocking(move || {
        let mut expected = MountProof::default();
        getrandom::fill(&mut expected).map_err(io::Error::other)?;
        let mut file = selected.file.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        file.rewind()?;
        file.write_all(&expected)?;
        file.sync_all()?;
        Ok::<_, io::Error>(expected)
    })
    .await??;
    control.reply(marker.name()?).await?;
    let (process, proof): (ProcessRecord, MountProof) = control.read_reply().await?;
    if proof != expected {
        return Err(invalid_data(
            "the WSL server opened another Windows data folder",
        ));
    }
    if process.id() != ready.pid
        || process.job.is_some()
        || process.boot.is_empty()
        || process.started_at.is_some()
    {
        return Err(invalid_data(
            "the WSL server's process changed during startup",
        ));
    }
    Ok(Channel {
        sender,
        control: AsyncMutex::new(control),
        ping: Arc::new(AsyncMutex::new(ping)),
        driver,
        ready: AtomicBool::new(false),
        running,
        clean_exit,
        disconnected,
        exited,
        retired,
        #[cfg(windows)]
        process,
        #[cfg(windows)]
        executable,
    })
}

impl Channel {
    // Reserve the session slot after both guest acknowledgments. Readers stay
    // on the launch lock until the accepted setup finishes draining.
    pub(super) async fn publish(
        self: &Arc<Self>,
        place: &WslPlace,
        slot: &Mutex<Option<Arc<Self>>>,
        store: &dyn super::RuntimeStore,
        replacement: Option<super::InstalledRuntime>,
        admit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let previous = {
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            admit()?;
            if !self.connected() || self.running.upgrade().is_none() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            slot.replace(Arc::clone(self))
        };
        // The store write is the acceptance point. It must finish even if
        // shutdown or a removal races it. Both wait for this launch guard.
        if let Some(runtime) = replacement
            && let Err(error) = store.record(place.clone(), runtime).await
        {
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.as_ref().is_some_and(|held| Arc::ptr_eq(held, self)) {
                *slot = previous;
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn advertise(
        &self,
        place: &WslPlace,
        changes: &watch::Sender<Vec<WslPlace>>,
    ) -> io::Result<()> {
        let active = self.running.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut running = active.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.connected() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.ready.store(true, Ordering::Release);
        *running = Some(Running {
            place: place.clone(),
            changes: changes.clone(),
        });
        changes.send_modify(|places| places.push(place.clone()));
        Ok(())
    }

    pub(super) fn is_live(&self) -> bool {
        self.ready.load(Ordering::Acquire) && self.connected()
    }

    fn connected(&self) -> bool {
        !self.disconnected.is_cancelled() && !self.driver.is_finished()
    }

    pub(super) fn disconnect_token(&self) -> CancellationToken {
        self.disconnected.child_token()
    }

    pub(super) fn exited_cleanly(&self) -> bool {
        self.clean_exit.load(Ordering::Acquire)
    }

    fn withdraw(&self) {
        self.disconnected.cancel();
        if let Some(active) = self.running.upgrade() {
            let publication = active.lock().unwrap_or_else(PoisonError::into_inner).take();
            drop(publication);
        }
    }

    // Unregistration and conversion end the previous Linux processes. This
    // proves retirement, never the outcome of a request with a lost reply.
    pub(super) fn distribution_removed(&self) {
        self.withdraw();
        self.retired.cancel();
        self.driver.abort();
    }

    pub(super) async fn retire(
        &self,
        spawner: &Spawner,
        place: &WslPlace,
        deadline: Instant,
    ) -> io::Result<()> {
        tokio::select! {
            biased;
            () = self.retired.cancelled() => Ok(()),
            result = self.stop(spawner, place, deadline) => result,
        }
    }

    async fn stop(&self, spawner: &Spawner, place: &WslPlace, deadline: Instant) -> io::Result<()> {
        if self.connected() {
            let drain = async {
                let mut control = self.control.lock().await;
                control.reply(&Control::Stop).await?;
                control.shutdown().await
            };
            if let Ok(Err(error)) = timeout_at(deadline, drain).await {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the WSL stop could not be sent"
                );
                self.disconnected.cancel();
            }
        }
        if self.retired.is_cancelled()
            || (timeout_at(deadline, self.exited.cancelled()).await.is_ok()
                && !super::client::has_pending(spawner, self, None))
        {
            return Ok(());
        }
        self.withdraw();
        #[cfg(windows)]
        let result = super::windows::stop_server(
            spawner,
            place,
            &self.executable,
            &self.process,
            &self.retired,
        )
        .await;
        #[cfg(not(windows))]
        let result = {
            let _ = (spawner, place);
            Err(io::ErrorKind::TimedOut.into())
        };
        self.driver.abort();
        if result.is_ok() {
            self.retired.cancel();
        }
        result
    }

    pub(super) async fn checked<T>(
        &self,
        deadline: Instant,
        work: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let result = tokio::select! {
            result = timeout_at(deadline, work) => result
                .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))
                .and_then(|result| result),
            () = self.disconnected.cancelled() => Err(io::ErrorKind::BrokenPipe.into()),
        };
        // A frame timeout can win the same wake as the call deadline. Keep one
        // probe alive across cancellations since h2 allows one outstanding ping.
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
            && Instant::now() >= deadline
            && let Ok(mut ping) = Arc::clone(&self.ping).try_lock_owned()
        {
            let disconnect = self.disconnected.clone();
            tokio::spawn(async move {
                let limit = deadline + PING_DEADLINE;
                let probe = timeout_at(limit, ping.ping(Ping::opaque()));
                if !matches!(probe.await, Ok(Ok(_))) {
                    disconnect.cancel();
                }
            });
        }
        result
    }

    pub(super) async fn open<R: Operation>(
        &self,
        operation: &R,
        kind: StreamKind,
    ) -> io::Result<WslStream> {
        self.checked(Instant::now() + CALL_DEADLINE, self.send(operation, kind))
            .await
    }

    async fn send<R: Operation>(&self, operation: &R, kind: StreamKind) -> io::Result<WslStream> {
        let mut stream = open_stream(self.sender.clone(), R::SERVICE, kind).await?;
        stream.reply(operation).await?;
        Ok(stream)
    }

    pub(super) async fn call<T>(
        &self,
        operation: &impl Operation,
        kind: StreamKind,
        deadline: Instant,
        read: impl AsyncFnOnce(&mut WslStream) -> io::Result<T>,
    ) -> io::Result<T> {
        self.checked(deadline, async {
            let mut stream = self.send(operation, kind).await?;
            stream.shutdown().await?;
            read(&mut stream).await
        })
        .await
    }
}

async fn open_stream(
    sender: SendRequest<Bytes>,
    service: &str,
    kind: StreamKind,
) -> io::Result<WslStream> {
    let mut sender = sender.ready().await.map_err(io::Error::other)?;
    let query = if kind == StreamKind::Observer {
        format!("?{OBSERVE}")
    } else {
        String::new()
    };
    let mut request = Request::post(format!("http://wsl/{service}{query}"));
    if kind == StreamKind::Publisher {
        request = request.header(PUBLISHER, PUBLISHER_VERSION);
    }
    let request = request.body(()).map_err(invalid_data)?;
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
    if kind == StreamKind::Publisher
        && response
            .headers()
            .get(PUBLISHER)
            .is_none_or(|value| value != PUBLISHER_VERSION)
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "The WSL runtime cannot confirm file restoration.",
        ));
    }
    Ok(WslStream::new(response.into_body(), output))
}
