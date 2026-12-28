//! The crash monitor: the `minidump` child the daemon starts beside itself without waiting for it,
//! the handler that asks it for a dump when the daemon crashes, and the watch that reaches it
//! however long its start takes and starts a new one when one ends or cannot be started or
//! reached, so a later crash still leaves a dump.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::{EntryIdentity, HeldFolder, PathRules, Spawner};
use sidekicks_std::helper_mode::child::start_helper_mode_child;
use sidekicks_store::data_folder::removal::RemovalRoot;
use tokio::process::{Child, Command};
#[cfg(test)]
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::daemon::crash::monitor::{
    CRASH_MONITOR_MODE, CrashMonitorError, MonitorRun, MonitorSocket, attach_crash_handler,
    connect_crash_monitor, is_crashing,
};
use crate::daemon::panic_hook::{PanicMonitor, send_panics_to_monitor};
use crate::daemon::process::stop::{CrashMonitorEndFailure, DaemonStopFailure, TaskStopFailure};

// The longest the crash monitor's end waits for the killed monitor to exit, apart from the drain,
// since a kill is sent before the wait begins.
const CRASH_MONITOR_END_BOUND: Duration = Duration::from_secs(1);

/// The shortest gap the watch leaves between two attempts to start a monitor.
pub(super) const RESTART_GAP_MIN: Duration = Duration::from_secs(10);

// The longest gap the watch leaves between two attempts to start a monitor.
const RESTART_GAP_MAX: Duration = Duration::from_mins(10);

/// The crash monitor: the watch that starts the `minidump` child, reaches it, attaches the handler
/// that asks it for a dump on a crash, and replaces it when it ends.
pub(crate) struct CrashMonitor {
    end: CancellationToken,
    // Answers the child running when the watch ended, connected or still starting, its handler
    // already dropped.
    task: JoinHandle<Option<MonitorChild>>,
    #[cfg(test)]
    progress: watch::Receiver<MonitorProgress>,
}

/// What the watch has done so far, as the tests read it.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(super) struct MonitorProgress {
    /// The process id of the newest child the watch spawned.
    pub(super) newest_child_id: Option<u32>,
    /// The socket reserved for that child.
    pub(super) socket_path: PathBuf,
    /// The count of monitors the watch has connected to, the first included.
    pub(super) connected: usize,
}

// How a monitor starts: the program and the spawner it runs through, and the socket it serves.
struct MonitorStart {
    spawner: Spawner,
    program: PathBuf,
    run: Arc<MonitorRun>,
    home_folder: PathBuf,
    data: RemovalRoot,
    #[cfg(test)]
    progress: watch::Sender<MonitorProgress>,
}

// A monitor the service is connected to; its handler is dropped before the next one attaches,
// since one crash handler is attached at a time.
struct ConnectedMonitor {
    child: MonitorChild,
    handler: PanicMonitor,
}

// Retain both the original pid (Child forgets it after wait) and the
// directory reserved for that spawn until its cleanup completes.
struct MonitorChild {
    process: Child,
    pid: u32,
    socket: Arc<MonitorSocket>,
}

// How an attempt to start and reach a monitor ended, short of a failure.
enum MonitorAttempt {
    // The monitor answered, and the crash handler is attached to it.
    Connected(ConnectedMonitor),
    // The stop came while the monitor was starting; its child, once spawned, is still running.
    Stopped(Option<MonitorChild>),
}

// Why an attempt to start and reach a crash monitor failed; the watch tries again after its gap.
#[derive(Debug, thiserror::Error)]
enum MonitorAttemptError {
    #[error("the crash monitor's socket check ended before it finished")]
    SocketCheckEnded(#[source] JoinError),
    #[error("the crash monitor could not start")]
    Start(#[source] io::Error),
    #[error(transparent)]
    Connect(#[from] CrashMonitorError),
    #[error("the connect to the crash monitor ended before it finished")]
    ConnectEnded(#[source] JoinError),
    #[error("the crash handler could not be attached")]
    Handler(#[source] crash_handler::Error),
    #[error("the crash monitor ended before it answered, {0}")]
    Ended(ExitStatus),
    #[error("the wait for the crash monitor failed")]
    Wait(#[source] io::Error),
}

// The gap the watch leaves between two attempts to start a monitor: it doubles, up to
// `RESTART_GAP_MAX`, after each monitor that ends before it has lived the gap and after each
// failed attempt, and goes back to `RESTART_GAP_MIN` once a monitor has lived a full gap.
struct RestartGap {
    gap: Duration,
    attempted_at: Instant,
    connected_at: Instant,
}

impl CrashMonitor {
    /// Starts the watch, which starts the monitor through `program` on `spawner`, serving
    /// a fresh socket in `run_folder` with dumps under `home_folder`. The watch connects in the
    /// background.
    pub(super) fn start(
        spawner: &Spawner,
        program: &Path,
        run_folder: PathBuf,
        home_folder: &Path,
        data: &RemovalRoot,
    ) -> Self {
        #[cfg(test)]
        let (progress_sender, progress) = watch::channel(MonitorProgress::default());
        let start = MonitorStart {
            spawner: spawner.clone(),
            program: program.to_path_buf(),
            run: MonitorRun::new(run_folder),
            home_folder: home_folder.to_path_buf(),
            data: data.clone(),
            #[cfg(test)]
            progress: progress_sender,
        };
        let end = CancellationToken::new();
        let task = tokio::spawn(watch_monitor(start, end.clone()));
        Self {
            end,
            task,
            #[cfg(test)]
            progress,
        }
    }

    /// What the watch has done so far.
    #[cfg(test)]
    pub(super) fn progress(&self) -> watch::Receiver<MonitorProgress> {
        self.progress.clone()
    }

    /// Ends the watch, which detaches the crash handler, ends the monitor, connected or still
    /// starting, waiting at most its own bound for its exit, and removes its socket from the run
    /// folder. Answers each step's failure.
    pub(super) async fn end(self) -> Vec<DaemonStopFailure> {
        let mut failures = Vec::new();
        self.end.cancel();
        let child = match self.task.await {
            Ok(child) => child,
            Err(error) => {
                failures.push(
                    TaskStopFailure {
                        task: "crash monitor's watch",
                        error,
                    }
                    .into(),
                );
                None
            }
        };
        if let Some(child) = child
            && let Err(failure) = stop_monitor_child(child).await
        {
            failures.push(failure.into());
        }
        failures
    }
}

impl MonitorStart {
    // Starts a monitor's child, which is killed if its handle drops. Fails with the spawn's error.
    async fn spawn_child(
        &self,
        path: &Path,
        identity: EntryIdentity,
        socket_folder: EntryIdentity,
    ) -> io::Result<Child> {
        let mut command = Command::new(&self.program);
        command
            .arg(CRASH_MONITOR_MODE)
            .arg(path)
            .arg(identity.to_string())
            .arg(socket_folder.to_string())
            .env(PathRules::NATIVE.home_environment_name(), &self.home_folder)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        start_helper_mode_child(&self.spawner, command).await
    }

    // Starts a monitor on a free socket and connects until it answers, its child ends or `end`
    // fires. A failed attempt ends the child and retires only its own socket.
    // A child still unreached `RESTART_GAP_MIN` after its start is
    // warned of once, the attempt kept open, since the service runs with no crash monitor until
    // it answers. Fails naming the step.
    async fn start_connected(
        &self,
        end: &CancellationToken,
    ) -> Result<MonitorAttempt, MonitorAttemptError> {
        let run = Arc::clone(&self.run);
        let stop = end.clone();
        // The data lock outlives the watch and every child. A replacement at
        // the same path must never become a restarted monitor's destination.
        let data = self.data.clone();
        let (identity, socket, socket_folder) = tokio::task::spawn_blocking(move || {
            let identity = data
                .held()
                .and_then(HeldFolder::identity)
                .map_err(|source| CrashMonitorError::Folder {
                    path: data.path().to_owned(),
                    source,
                })?;
            let socket = run.create(&stop)?;
            let socket_folder = socket.identity().map_err(|error| socket.error(error))?;
            Ok::<_, CrashMonitorError>((identity, Arc::new(socket), socket_folder))
        })
        .await
        .map_err(MonitorAttemptError::SocketCheckEnded)??;
        // Do not submit after stop. Once submitted, prefer a ready child
        // over concurrent cancellation so shutdown reaps it and its socket.
        let spawned = tokio::select! {
            biased;
            spawned = self.spawn_child(socket.path(), identity, socket_folder),
                if !end.is_cancelled() => spawned,
            () = end.cancelled() => {
                socket.abandon().await;
                return Ok(MonitorAttempt::Stopped(None));
            }
        };
        let process = match spawned {
            Ok(process) => process,
            Err(error) => {
                socket.abandon().await;
                return Err(MonitorAttemptError::Start(error));
            }
        };
        let pid = process.id().expect("the spawned child has not been reaped");
        let mut child = MonitorChild {
            process,
            pid,
            socket,
        };
        let spawned_at = Instant::now();
        #[cfg(test)]
        self.progress.send_modify(|progress| {
            progress.newest_child_id = Some(pid);
            progress.socket_path = child.socket.path().to_owned();
        });
        // Canceled however the attempt ends, so the blocking connect stops trying.
        let connect_stop = end.child_token();
        let _connect_stop_on_drop = connect_stop.clone().drop_guard();
        let mut connecting = std::pin::pin!(connect_handler(
            Arc::clone(&child.socket),
            pid,
            &connect_stop
        ));
        let mut unreached = std::pin::pin!(tokio::time::sleep(RESTART_GAP_MIN));
        let mut is_unreached_told = false;
        let reached = loop {
            tokio::select! {
                biased;
                () = end.cancelled() => return Ok(MonitorAttempt::Stopped(Some(child))),
                exit = child.process.wait() => return Err(match exit {
                    Ok(status) => {
                        connect_stop.cancel();
                        child.clear_socket().await;
                        MonitorAttemptError::Ended(status)
                    }
                    Err(error) => MonitorAttemptError::Wait(error),
                }),
                handler = &mut connecting => break handler,
                () = &mut unreached, if !is_unreached_told => {
                    is_unreached_told = true;
                    tracing::warn!(
                        waited_seconds = RESTART_GAP_MIN.as_secs(),
                        "the crash monitor started but has not answered, so the service runs \
                         without one until it does"
                    );
                }
            }
        };
        let handler = match reached {
            Ok(handler) => handler,
            Err(failure) => {
                if let Err(stop_failure) = stop_monitor_child(child).await {
                    tracing::warn!(
                        error = &stop_failure as &(dyn Error + 'static),
                        "the failed crash monitor could not be stopped"
                    );
                }
                return Err(failure);
            }
        };
        tracing::info!(
            elapsed_milliseconds =
                u64::try_from(spawned_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            "the crash monitor was reached"
        );
        Ok(MonitorAttempt::Connected(ConnectedMonitor {
            child,
            handler,
        }))
    }
}

// Connects to the selected monitor until it answers or `stop` fires, trying every
// `CONNECT_RETRY_INTERVAL` (100 ms) on one blocking thread, attaches the crash handler to it and
// sends later panics to it. Fails naming the step.
async fn connect_handler(
    socket: Arc<MonitorSocket>,
    monitor: u32,
    stop: &CancellationToken,
) -> Result<PanicMonitor, MonitorAttemptError> {
    let connect_stop = stop.clone();
    let client = Arc::new(
        tokio::task::spawn_blocking(move || connect_crash_monitor(&socket, monitor, &connect_stop))
            .await
            .map_err(MonitorAttemptError::ConnectEnded)??,
    );
    let handler =
        attach_crash_handler(Arc::clone(&client), monitor).map_err(MonitorAttemptError::Handler)?;
    Ok(send_panics_to_monitor(handler, client))
}

impl RestartGap {
    // A gap of `RESTART_GAP_MIN` from now.
    fn new() -> Self {
        let now = Instant::now();
        Self {
            gap: RESTART_GAP_MIN,
            attempted_at: now,
            connected_at: now,
        }
    }

    // When the next attempt starts, after the connected monitor ended (`has_failed` false) or the
    // last attempt failed: at once for a monitor that lived a full gap, which resets the gap, and
    // otherwise a gap after the last attempt, which doubles the gap for the attempt after it.
    fn next_attempt_at(&mut self, has_failed: bool) -> Instant {
        if !has_failed && self.connected_at.elapsed() >= self.gap {
            self.gap = RESTART_GAP_MIN;
            return Instant::now();
        }
        let next_attempt_at = self.attempted_at + self.gap;
        self.gap = self.gap.saturating_mul(2).min(RESTART_GAP_MAX);
        next_attempt_at
    }
}

// Starts a monitor at once and, whenever one ends or an attempt fails, a new one in its place,
// until `end` fires, answering the child running then, its handler dropped. The attempts never
// stop: each after the first waits the `RestartGap` after the last, and a stop ends any wait at
// once. Once the service is going down after a panic it starts none, answering none.
async fn watch_monitor(start: MonitorStart, end: CancellationToken) -> Option<MonitorChild> {
    let mut gap = RestartGap::new();
    let mut next_attempt_at = Instant::now();
    loop {
        tokio::select! {
            biased;
            () = end.cancelled() => return None,
            () = tokio::time::sleep_until(next_attempt_at) => {}
        }
        // A panic's abort ends the monitor once it has written the dump; the process is ending.
        if is_crashing() {
            return None;
        }
        gap.attempted_at = Instant::now();
        let mut monitor = match start.start_connected(&end).await {
            Ok(MonitorAttempt::Connected(monitor)) => monitor,
            Ok(MonitorAttempt::Stopped(child)) => return child,
            Err(MonitorAttemptError::Connect(CrashMonitorError::ConnectStopped))
                if end.is_cancelled() =>
            {
                return None;
            }
            Err(error) => {
                next_attempt_at = gap.next_attempt_at(true);
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    next_attempt_seconds = next_attempt_at
                        .saturating_duration_since(Instant::now())
                        .as_secs(),
                    "the crash monitor could not be started or reached"
                );
                continue;
            }
        };
        gap.connected_at = Instant::now();
        #[cfg(test)]
        start
            .progress
            .send_modify(|progress| progress.connected += 1);
        let exit = tokio::select! {
            biased;
            () = end.cancelled() => {
                drop(monitor.handler);
                return Some(monitor.child);
            }
            exit = monitor.child.process.wait() => exit,
        };
        drop(monitor.handler);
        if exit.is_ok() {
            monitor.child.clear_socket().await;
        }
        next_attempt_at = gap.next_attempt_at(false);
        let next_attempt_seconds = next_attempt_at
            .saturating_duration_since(Instant::now())
            .as_secs();
        match exit {
            Ok(status) => tracing::warn!(%status, next_attempt_seconds, "the crash monitor ended"),
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                next_attempt_seconds,
                "the wait for the crash monitor failed"
            ),
        }
    }
}

async fn stop_monitor_child(mut child: MonitorChild) -> Result<(), CrashMonitorEndFailure> {
    tokio::time::timeout(CRASH_MONITOR_END_BOUND, child.process.kill())
        .await
        .map_err(|_elapsed| CrashMonitorEndFailure::StillRunning(CRASH_MONITOR_END_BOUND))?
        .map_err(CrashMonitorEndFailure::Kill)?;
    Arc::clone(&child.socket)
        .remove(child.pid)
        .await
        .map_err(|source| CrashMonitorEndFailure::Socket {
            path: child.socket.path().to_owned(),
            source,
        })
}

impl MonitorChild {
    async fn clear_socket(self) {
        if let Err(failure) = Arc::clone(&self.socket).remove(self.pid).await {
            tracing::warn!(
                path = %self.socket.path().display(),
                error = &failure as &(dyn Error + 'static),
                "the ended crash monitor's socket could not be removed"
            );
        }
    }
}
