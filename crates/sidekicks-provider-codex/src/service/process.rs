//! The Codex services the daemon starts: a service of the daemon's own that no session runs on
//! (the capability read's, a transient read's, an MCP sign-in's and a pasted key's status read's),
//! which ends with the daemon, and a lasting service, on the person's own Codex folder or an
//! account home, which outlives it, writes to one log per folder and is found again from its
//! record; their stops, a lasting service's drain and Codex's own shutdown request.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use futures::{FutureExt as _, SinkExt, StreamExt};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_platforms::{
    CAN_SIGNAL_A_STOP, ChildEnd, ChildExit, LastingChild, LastingCommand, PinnedProcess,
    PinnedUnixDomainStream, ProcessRecord, Spawner, UnixDomainStream, lasting_child_asked_end,
    leave_daemon_scope, read_child_exit, spawn_lasting_child,
};
use sidekicks_provider::account::read_folder::{PrivateSocket, ReadFolderSelection};
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::driver::child_records::UnconfirmedChild;
use sidekicks_provider::process_exit::compose_process_exit;
use sidekicks_provider::service_log::{
    RunningServiceLog, ServiceLog, open_provider_service_log, read_provider_service_log_tail,
};
use sidekicks_provider::wsl::{self, GuestChild, GuestHome};
use sidekicks_std::output_tail::{OUTPUT_CHUNK_BYTES, OutputTail};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;

use crate::service::record::{KeptLaunchTelemetry, LockedServiceRecord};
use crate::service::telemetry_switches::CodexLaunchTelemetry;

mod folders;
mod managed;

pub(in crate::service) use managed::start_managed_codex_service;

pub(crate) use folders::{LaunchFolders, PersonalLaunchCheck, ServiceLaunchCheck};

/// The variable that opens a lasting service's shutdown socket; Codex reads it only on Windows.
const CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_NAME: &str = "CODEX_DAEMON_SHUTDOWN_SOCKET";

/// The value that variable takes.
const CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_VALUE: &str = "1";

/// The address Codex answers a shutdown request at, over its control socket.
const CODEX_SHUTDOWN_ADDRESS: &str = "ws://localhost/daemon/shutdown";

/// How long the shutdown request waits for the control socket's answer, as Codex's own does.
const CODEX_CONTROL_SOCKET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

// Keep buffered output after the leader exits without waiting on a descendant's open pipe.
const OUTPUT_DRAIN: Duration = Duration::from_millis(250);

/// What one Codex process runs: a service start or a short command. Its debug form names each
/// environment variable but never its value, which may be a token.
pub(crate) struct CodexProcessLaunch {
    /// Recheck the service's selected program on the native spawner after queueing.
    pub(crate) selection: Option<sidekicks_provider::spawned_version::LaunchSelection>,
    /// The distribution that resolved the executable. None runs on the daemon's machine.
    pub(crate) distribution: Option<Arc<GuestHome>>,
    /// A supervised account launch keeps its original selection through dispatch.
    pub(crate) check: Option<ServiceLaunchCheck>,
    /// Native services also pin the settings source, even without an account folder.
    pub(crate) personal: Option<PersonalLaunchCheck>,
    /// The supervisor's pending start, even when no account folders are selected.
    pub(crate) cancel: Option<CancellationToken>,
    /// The absolute program selected by command discovery, including any native vendor binary.
    pub(crate) program: PathBuf,
    /// The arguments after the program.
    pub(crate) arguments: Vec<String>,
    /// The whole environment including the launcher's settings. Nothing is inherited.
    pub(crate) environment: Vec<(String, String)>,
    /// The folder the process starts in.
    pub(crate) working_folder: PathBuf,
}

/// How a Codex service the daemon started ended, answered once it has: its code or signal and the
/// tail of what it printed. Every clone answers the same exit, so the supervisor's exit watch and
/// a stop's wait both read it. Fails only if the exit cannot be established.
pub(crate) type CodexServiceExit = Shared<BoxFuture<'static, Result<ProcessExit, Arc<io::Error>>>>;

/// The launched service, verified on the machine that owns its listener.
#[derive(Clone)]
pub(crate) enum CodexListener {
    /// A local process, held from launch or re-pinned from its record.
    Native(PinnedProcess),
    /// The distribution's private key to the pin it took at launch.
    Guest(uuid::Uuid),
}

/// A Codex service of the daemon's own that no session runs on: a child of the daemon, prepared as
/// every one is and recorded in the daemon's child records until its reap, killed when this handle
/// drops, with the tail of what it printed kept for its exit.
pub(crate) struct ManagedCodexService {
    listener: CodexListener,
    ends: Arc<ChildEnds>,
    exit: CodexServiceExit,
}

/// A dispatched child whose exit the supervisor must still establish before cleanup.
pub(crate) enum UnconfirmedLaunch {
    /// A failed pin still has the child owner's original reap receipt.
    Native(CodexServiceExit),
    /// A failed child record write left the original tree awaiting reap.
    Unrecorded(UnconfirmedChild, Arc<PrivateSocket>),
    /// A lost reply leaves only the guest's private directory reservation, if any.
    Guest(Option<ReadFolderSelection>),
}

/// A failed start keeps any unresolved dispatch with its error.
pub(in crate::service) struct ChildLaunchFailure {
    /// The start error reported to the caller.
    pub(in crate::service) error: io::Error,
    /// Evidence retained until a stop can establish that the child is gone.
    pub(in crate::service) pending: Option<UnconfirmedLaunch>,
}

impl From<io::Error> for ChildLaunchFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            pending: None,
        }
    }
}

impl UnconfirmedLaunch {
    /// Retry the original receipt. A lost guest reply without a private hold proves no exit.
    pub(in crate::service) async fn settle(&self) -> io::Result<()> {
        match self {
            Self::Native(exit) => exit.clone().await.map(drop).map_err(io::Error::other),
            Self::Unrecorded(child, socket) => {
                child.retry().await?;
                socket.confirm_end();
                Ok(())
            }
            Self::Guest(Some(folder)) => folder.close_launch_admission().await,
            Self::Guest(None) => Err(io::Error::other("the guest launch was not confirmed")),
        }
    }
}

/// A lasting Codex service, on the person's own Codex folder or an account home: a process that
/// outlives the daemon, held by its pinned identity so a later daemon finds the same one again.
pub(crate) struct LastingCodexService {
    process: PinnedProcess,
    record: ProcessRecord,
    // Only for a service this daemon started, which is still its child.
    exit: Option<CodexServiceExit>,
    // The launch's place in the export register and its telemetry token, both let go with the
    // service, so its exports are taken only while it lives.
    telemetry: Option<Box<CodexLaunchTelemetry>>,
}

/// A lasting service that could not be started or pinned, with what its log holds.
#[derive(Debug, thiserror::Error)]
#[error("the started Codex service could not be recorded; its log reads: {output_tail}")]
struct UnrecordedServiceError {
    #[source]
    cause: io::Error,
    output_tail: String,
}

/// Why Codex's shutdown request over a lasting service's control socket failed.
#[derive(Debug, thiserror::Error)]
enum CodexShutdownRequestError {
    /// The control socket could not be reached.
    #[error("the Codex service's control socket could not be reached")]
    Connect(#[source] io::Error),
    /// The listener changed or ended before the shutdown handshake.
    #[error("the shutdown socket no longer belongs to the recorded Codex service")]
    WrongListener,
    /// The control socket did not answer in time.
    #[error("the Codex service's shutdown socket did not answer in time")]
    TimedOut(#[source] tokio::time::error::Elapsed),
    /// The socket refused the handshake.
    #[error("the Codex service's shutdown socket refused the handshake")]
    Handshake(#[source] Box<tungstenite::Error>),
    /// The request could not be sent.
    #[error("the shutdown request could not be sent")]
    Send(#[source] Box<tungstenite::Error>),
    /// The socket closed before answering.
    #[error("the shutdown socket closed without an acknowledgment")]
    Closed,
    /// The answer could not be read.
    #[error("the shutdown socket's answer could not be read")]
    Read(#[source] Box<tungstenite::Error>),
    /// The answer was not the process's own id.
    #[error("the shutdown acknowledgment did not name process {process_id}")]
    NotAcknowledged {
        /// The process the request named.
        process_id: u32,
    },
}

/// The `NAME=value` entry every lasting service and what it starts carries, which marks what a
/// former daemon's service left running for `ProcessRecord::end_survivors`.
pub(crate) fn codex_lasting_service_environment_entry() -> String {
    [
        CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_NAME,
        CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_VALUE,
    ]
    .join("=")
}

impl CodexProcessLaunch {
    /// Launch a service or its executor only after the guest confirms the selected program.
    pub(crate) async fn launch_guest<'a>(
        mut self,
        source: impl Into<wsl::GuestLaunchSource<'a>>,
        guest: &GuestHome,
        mut progress: Option<&mut (dyn FnMut(wsl::GuestDispatch) + Send)>,
    ) -> io::Result<GuestChild> {
        let check = self.check.take();
        let cancel = self.cancel.take();
        let selection = check
            .as_ref()
            .map_or_default(|check| check.folders.guest_check());
        // Borrow the reporter for the same lifetime as the local selection.
        let progress = progress
            .as_mut()
            .map(|report| report as &mut (dyn FnMut(wsl::GuestDispatch) + Send));
        let selection = wsl::GuestLaunchCheck {
            progress,
            ..selection
        };
        let settings = self
            .personal
            .as_mut()
            .and_then(PersonalLaunchCheck::take_settings);
        let before_dispatch = async {
            if let Some(settings) = settings {
                settings.await?;
            }
            if let Some(check) = &check
                && matches!(
                    check.folders,
                    LaunchFolders::Account(_, None)
                        | LaunchFolders::Removed(_)
                        | LaunchFolders::MountedSignIn(..)
                )
            {
                check.folders.verify().await?;
            }
            check_admission(check.as_ref(), cancel.as_ref())
        };
        let cancelled = async {
            let admission = check.as_ref().and_then(|check| check.admission.as_deref());
            tokio::select! {
                () = cancelled_by(cancel.as_ref()) => (),
                () = cancelled_by(check.as_ref().map(|check| &check.withdrawing)) => (),
                () = cancelled_by(admission) => (),
            }
        };
        // Keep the guest handshake out of every command, executor and service future.
        Box::pin(wsl::launch_checked(
            source,
            guest,
            self.into_guest(),
            wsl::GuestLaunchInput::NoSecret,
            selection,
            before_dispatch,
            cancelled,
        ))
        .await
    }

    /// A distribution runs the same command and complete environment as the native service.
    pub(crate) fn into_guest(self) -> sidekicks_provider::wsl::GuestCommand {
        sidekicks_provider::wsl::GuestCommand {
            program: self.program,
            arguments: self.arguments,
            environment: self.environment,
            working_folder: self.working_folder,
            files: Vec::new(),
        }
    }

    /// The native command and the check to run on the spawner immediately before dispatch.
    pub(crate) fn into_command(
        self,
        spawner: &Spawner,
    ) -> (Command, impl FnOnce() -> io::Result<()> + use<>) {
        let worker = spawner.clone();
        let mut command = Command::new(&self.program);
        command
            .args(self.arguments)
            .env_clear()
            .envs(self.environment)
            .current_dir(self.working_folder);
        (command, move || {
            verify_native_launch(
                &worker,
                self.selection.as_ref(),
                &self.program,
                self.check.as_ref(),
                self.personal.as_ref(),
                self.cancel.as_ref(),
            )
        })
    }
}

/// Wait for a launch's cancellation, remaining pending when none was supplied.
pub(super) async fn cancelled_by(signal: Option<&CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending().await,
    }
}

fn verify_native_launch(
    spawner: &Spawner,
    selection: Option<&sidekicks_provider::spawned_version::LaunchSelection>,
    program: &Path,
    check: Option<&ServiceLaunchCheck>,
    personal: Option<&PersonalLaunchCheck>,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    if let Some(selection) = selection {
        selection.verify_native(spawner, &crate::DESCRIPTOR, program)?;
    }
    if let Some(check) = check {
        check.folders.verify_entry()?;
    }
    if let Some(personal) = personal {
        personal.verify()?;
    }
    check_admission(check, cancel)
}

fn check_admission(
    check: Option<&ServiceLaunchCheck>,
    cancel: Option<&CancellationToken>,
) -> io::Result<()> {
    if check.is_some_and(ServiceLaunchCheck::is_withdrawn)
        || cancel.is_some_and(CancellationToken::is_cancelled)
    {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

impl ManagedCodexService {
    /// A Linux service held and reaped by its distribution. A guest pid must never be
    /// mistaken for a local pid when the supervisor checks process identity.
    pub(crate) fn from_guest(
        child: sidekicks_provider::wsl::GuestChild,
        telemetry: Option<CodexLaunchTelemetry>,
    ) -> Self {
        let (exit, received) = oneshot::channel();
        tokio::spawn(async move {
            let waiting = async { child.exit.await.map_err(io::Error::other)? };
            let result = wait_with_output_tail(waiting, child.output, child.error).await;
            drop(telemetry);
            if exit.send(result).is_err() {
                tracing::debug!("the Codex service's handle dropped before its exit");
            }
        });
        Self {
            listener: CodexListener::Guest(child.key),
            ends: child.ends,
            exit: share_service_exit(received),
        }
    }

    /// The original launch identity required by every dial.
    pub(crate) fn listener(&self) -> CodexListener {
        self.listener.clone()
    }

    /// The process's id on this host. Guest ids have no meaning here.
    pub(crate) fn process_id(&self) -> Option<u32> {
        match &self.listener {
            CodexListener::Native(process) => Some(process.id()),
            CodexListener::Guest(_) => None,
        }
    }

    /// Asks the service to stop and kills it once `kill_at` passes with it still running. Answers
    /// how it ended, or `None` once the kill was asked, its end then read from `exited`.
    pub(crate) async fn stop_until(
        &self,
        kill_at: Instant,
    ) -> Option<Result<ProcessExit, Arc<io::Error>>> {
        self.ends.stop_until(self.exited(), kill_at).await
    }

    /// How the service ended, with its output through the bounded final read.
    pub(crate) fn exited(&self) -> CodexServiceExit {
        self.exit.clone()
    }
}

impl LastingCodexService {
    /// The original launch or restored pin required on each connection.
    pub(crate) fn listener(&self) -> CodexListener {
        CodexListener::Native(self.process.clone())
    }

    /// The token and tag of the launch's export to the daemon, which the service's record keeps
    /// for a later daemon to admit again; `None` where it exports nowhere.
    pub(crate) fn kept_telemetry(&self) -> Option<KeptLaunchTelemetry> {
        self.telemetry.as_deref().map(CodexLaunchTelemetry::kept)
    }

    /// Keeps `telemetry`, a joined service's export admitted again, for as long as the service.
    pub(crate) fn keep_telemetry(&mut self, telemetry: Option<CodexLaunchTelemetry>) {
        self.telemetry = telemetry.map(Box::new);
    }

    /// What a later daemon re-pins this service from, which the daemon keeps in the service's
    /// record file.
    pub(crate) fn record(&self) -> &ProcessRecord {
        &self.record
    }

    /// How a service this daemon started ended: its code or signal and the tail of its log's
    /// current start, or `None` for one a former daemon started, whose end reads as its
    /// connection's end and its log's tail. The exit arrives once the process ends, which can be
    /// while a `stop` is still under way, since one exit wakes both.
    pub(crate) fn exited(&self) -> Option<CodexServiceExit> {
        self.exit.clone()
    }

    /// Whether the process has ended, read from the system through its pin; for a service a former
    /// daemon started, whose exit no wait answers. Fails with the system's error.
    pub(crate) async fn has_ended(&self) -> io::Result<bool> {
        let process = self.process.clone();
        tokio::task::spawn_blocking(move || process.record().map(|record| record.is_none())).await?
    }

    /// Stops the pinned service within `grace`. Windows first asks through the verified
    /// control socket. A failed request still leaves the explicit stop its bounded wait
    /// and forced end. Fails if the process cannot be stopped.
    pub(crate) async fn stop(
        &self,
        grace: Duration,
        locked: &Arc<LockedServiceRecord>,
    ) -> io::Result<ChildEnd> {
        let started_at = Instant::now();
        if !CAN_SIGNAL_A_STOP
            && let Err(error) = self.ask_to_drain(locked, Some(started_at + grace)).await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                process_id = self.process.id(),
                "the Codex service's shutdown request failed before its stop"
            );
        }
        let rest_of_grace = grace.saturating_sub(started_at.elapsed());
        let process = self.process.clone();
        let hold = Arc::clone(locked);
        tokio::task::spawn_blocking(move || {
            let _hold = hold;
            process.stop(rest_of_grace)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Asks a recorded service to finish its replies and exit. A second request can force an
    /// immediate end, so retain the marker whenever delivery is possible, including a lost
    /// acknowledgment. Only a failed preparation or a definitely undelivered signal is retried.
    pub(crate) async fn ask_to_drain(
        &self,
        locked: &Arc<LockedServiceRecord>,
        stop_deadline: Option<Instant>,
    ) -> io::Result<()> {
        let held = Arc::clone(locked);
        let expected = self.record.clone();
        let mut record =
            tokio::task::spawn_blocking(move || held.read_for_drain(&expected)).await??;
        if record.is_draining || self.has_ended().await? {
            return Ok(());
        }
        let held = Arc::clone(locked);
        record.is_draining = true;
        if CAN_SIGNAL_A_STOP {
            let process = self.process.clone();
            // Keep both the signal and any rollback under the lock even if our caller leaves.
            return tokio::task::spawn_blocking(move || {
                held.write(&record)?;
                let sent = process.hang_up();
                if !matches!(sent, Ok(true)) {
                    record.is_draining = false;
                    held.write(&record)?;
                }
                sent.map(|_delivered| ())
            })
            .await?;
        }

        let socket = locked.control_socket(&record)?;
        let deadline = Instant::now() + CODEX_CONTROL_SOCKET_RESPONSE_TIMEOUT;
        let deadline = stop_deadline.map_or(deadline, |stop| stop.min(deadline));
        let prepared = timeout_at(deadline, self.shutdown_connection(&socket))
            .await
            .map_err(CodexShutdownRequestError::TimedOut)
            .and_then(|opened| opened);
        let websocket = match prepared {
            Ok(websocket) => websocket,
            Err(_error) if self.has_ended().await? => return Ok(()),
            Err(error) => return Err(io::Error::other(error)),
        };
        // The bounded send owns the lock through delivery. Cancellation of a startup or stop
        // cannot leave a marked request between the record write and the first send.
        let process = self.process.clone();
        tokio::spawn(async move {
            let process_id = process.id();
            let writing = Arc::clone(&held);
            tokio::task::spawn_blocking(move || {
                writing.write(&record)?;
                if Instant::now() >= deadline {
                    record.is_draining = false;
                    writing.write(&record)?;
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok::<_, io::Error>(())
            })
            .await??;
            let request = send_shutdown(websocket, process_id);
            let delivery = timeout_at(deadline, request)
                .await
                .map_err(CodexShutdownRequestError::TimedOut)
                .and_then(|sent| sent);
            if let Err(error) = delivery {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    process_id,
                    "Codex shutdown delivery is uncertain, so it will not be repeated"
                );
            }
            drop((held, process));
            Ok::<_, io::Error>(())
        })
        .await?
    }

    // Prepare the socket before marking the record. A refused dial never reserves a request.
    async fn shutdown_connection(
        &self,
        control_socket: &Path,
    ) -> Result<WebSocketStream<UnixDomainStream>, CodexShutdownRequestError> {
        let connection = PinnedUnixDomainStream::connect(control_socket)
            .await
            .map_err(CodexShutdownRequestError::Connect)?
            .ok_or(CodexShutdownRequestError::WrongListener)?;
        let (stream, peer) = connection.into_parts();
        // The listener pin lacks the launcher's job handle. Compare its process identity
        // and independently reread the original pin against the complete launch record.
        let expected = self.record.clone();
        let original = self.process.clone();
        let same = tokio::task::spawn_blocking(move || {
            let Some(listener) = peer.record()? else {
                return Ok::<_, io::Error>(false);
            };
            Ok(listener.same_process(&expected) && original.record()?.as_ref() == Some(&expected))
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(CodexShutdownRequestError::Connect)?;
        if !same {
            return Err(CodexShutdownRequestError::WrongListener);
        }
        let (websocket, _response) =
            tokio_tungstenite::client_async(CODEX_SHUTDOWN_ADDRESS, stream)
                .await
                .map_err(Box::new)
                .map_err(CodexShutdownRequestError::Handshake)?;
        Ok(websocket)
    }

    /// Kills the service at once, through its pin, for a test that ends a kept service it started,
    /// so none outlives it; answers whether it still ran. Fails with the system's error.
    #[cfg(test)]
    pub(crate) fn kill(&self) -> io::Result<bool> {
        self.process.kill()
    }

    /// Waits with no bound and no thread for the service's end, for one asked to drain. Dropping
    /// the wait calls it off. Fails with the system's error.
    pub(crate) async fn wait_for_end(&self) -> io::Result<()> {
        self.process.wait_for_end().await
    }
}

// The matching acknowledgment completes delivery. Dropping the socket lets Codex continue
// even if its close handshake stalls or fails.
async fn send_shutdown(
    mut websocket: WebSocketStream<UnixDomainStream>,
    process_id: u32,
) -> Result<(), CodexShutdownRequestError> {
    let expected = process_id.to_string();
    websocket
        .send(Message::Text(expected.clone().into()))
        .await
        .map_err(Box::new)
        .map_err(CodexShutdownRequestError::Send)?;
    let reply = websocket
        .next()
        .await
        .ok_or(CodexShutdownRequestError::Closed)?
        .map_err(Box::new)
        .map_err(CodexShutdownRequestError::Read)?;
    if !matches!(reply, Message::Text(answer) if answer.as_str() == expected) {
        return Err(CodexShutdownRequestError::NotAcknowledged { process_id });
    }
    Ok(())
}

/// Starts a lasting Codex service, on the person's own Codex folder or an account home, on
/// `spawner`'s thread: its log begun again at `log_file`, the former start's tail kept beside it,
/// taking the service's error output; a session or job of its own apart from the daemon's, pinned,
/// then moved out of the daemon's scope where the system has one, keeping `telemetry`, the
/// launch's export tag and own token, until the service is dropped. The caller keeps its record in
/// the folder's record file. Fails when the log cannot be opened, or the start cannot be spawned or
/// pinned (on Windows a refused breakaway from the daemon's job among them), with the log's tail
/// beside the cause.
pub(crate) async fn start_lasting_codex_service(
    spawner: &Spawner,
    mut launch: CodexProcessLaunch,
    telemetry: Option<CodexLaunchTelemetry>,
    log_file: &RunningServiceLog,
    cancel: &CancellationToken,
) -> io::Result<LastingCodexService> {
    // Finish the cut before releasing this start's record lock. A canceled
    // blocking write must not outlive the start and empty its successor's log.
    check_admission(launch.check.as_ref(), Some(cancel))?;
    let (log, error_output) = open_provider_service_log(log_file).await?;
    check_admission(launch.check.as_ref(), Some(cancel))?;
    launch.environment.push((
        CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_NAME.to_owned(),
        CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_VALUE.to_owned(),
    ));
    let command = LastingCommand {
        program: launch.program,
        arguments: launch.arguments,
        environment: launch
            .environment
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
        working_folder: launch.working_folder,
        error_output,
    };
    // After dispatch the caller must take ownership even if cancellation wins
    // during the OS spawn. A queued job can still stand down without launching.
    let cancel = cancel.clone();
    let worker = spawner.clone();
    let selected_log = Arc::clone(&log);
    let settings = launch
        .personal
        .as_mut()
        .and_then(PersonalLaunchCheck::take_settings);
    let started = spawner
        .run_checked(settings, move || {
            selected_log.verify()?;
            verify_native_launch(
                &worker,
                launch.selection.as_ref(),
                &command.program,
                launch.check.as_ref(),
                launch.personal.as_ref(),
                Some(&cancel),
            )?;
            spawn_lasting_child(command)
        })
        .await
        .and_then(|spawned| spawned);
    let LastingChild {
        process,
        record,
        exit,
    } = match started {
        Ok(started) => started,
        Err(cause) => {
            let output_tail = match read_provider_service_log_tail(log).await {
                Ok(output_tail) => output_tail.into_text(),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        log_file = %log_file.path().display(),
                        "the unrecorded Codex service's log could not be read"
                    );
                    "(the log could not be read)".to_owned()
                }
            };
            return Err(io::Error::other(UnrecordedServiceError {
                cause,
                output_tail,
            }));
        }
    };
    if let Err(error) = leave_daemon_scope(process.id()).await {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            process_id = process.id(),
            "the Codex service could not leave the daemon's scope"
        );
    }
    let (exit_sender, exit_received) = oneshot::channel();
    tokio::spawn(wait_for_lasting_child(exit, log, exit_sender));
    Ok(LastingCodexService {
        process,
        record,
        exit: Some(share_service_exit(exit_received)),
        telemetry: telemetry.map(Box::new),
    })
}

/// Finds again the lasting service a former daemon started, from the record it kept: `None` when
/// that process has ended or another now holds its id. Fails when the system's process read
/// fails.
pub(crate) fn repin_lasting_codex_service(
    record: ProcessRecord,
) -> io::Result<Option<LastingCodexService>> {
    Ok(record.pin()?.map(|process| LastingCodexService {
        process,
        record,
        exit: None,
        telemetry: None,
    }))
}

impl fmt::Debug for CodexProcessLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variables: Vec<&str> = self
            .environment
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        formatter
            .debug_struct("CodexProcessLaunch")
            .field(
                "distribution",
                &self.distribution.as_ref().map(|guest| &guest.place),
            )
            .field("program", &self.program)
            .field("arguments", &self.arguments)
            .field("environment", &variables)
            .field("working_folder", &self.working_folder)
            .finish_non_exhaustive()
    }
}

// The exit the task waiting on the process answers, shared by every reader.
fn share_service_exit(answer: oneshot::Receiver<io::Result<ProcessExit>>) -> CodexServiceExit {
    async move {
        answer
            .await
            .map_err(io::Error::other)
            .and_then(|exit| exit)
            .map_err(Arc::new)
    }
    .boxed()
    .shared()
}

// A failed read must not release a running process. A child that exited can
// leave a descriptor open elsewhere, so bound the last read and keep its tail.
async fn wait_with_output_tail(
    waiting: impl Future<Output = io::Result<ChildExit>>,
    standard_output: impl AsyncRead + Unpin,
    standard_error: impl AsyncRead + Unpin,
) -> io::Result<ProcessExit> {
    let mut tail = OutputTail::<PROVIDER_FAILURE_DETAIL_MAX_LEN>::new();
    let (status, read) = {
        let reading = read_output_tail(standard_output, standard_error, &mut tail);
        tokio::pin!(reading, waiting);
        tokio::select! {
            status = &mut waiting => {
                (status, tokio::time::timeout(OUTPUT_DRAIN, reading).await.ok())
            }
            read = &mut reading => (waiting.await, Some(read)),
        }
    };
    if let Some(Err(error)) = read {
        report_unread_output(&error);
    }
    Ok(compose_process_exit(status?, tail))
}

fn report_unread_output(error: &io::Error) {
    tracing::warn!(
        error = error as &(dyn Error + 'static),
        "the Codex service's final output could not be read"
    );
}

// Reads both outputs to their ends into one tail, chunk by chunk as each arrives.
async fn read_output_tail(
    mut standard_output: impl AsyncRead + Unpin,
    mut standard_error: impl AsyncRead + Unpin,
    tail: &mut OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
) -> io::Result<()> {
    let mut output_chunk = vec![0; OUTPUT_CHUNK_BYTES];
    let mut error_chunk = vec![0; OUTPUT_CHUNK_BYTES];
    let mut is_output_open = true;
    let mut is_error_open = true;
    while is_output_open || is_error_open {
        tokio::select! {
            read = standard_output.read(&mut output_chunk), if is_output_open => match read? {
                0 => is_output_open = false,
                length => tail.push(&output_chunk[..length]),
            },
            read = standard_error.read(&mut error_chunk), if is_error_open => match read? {
                0 => is_error_open = false,
                length => tail.push(&error_chunk[..length]),
            },
        }
    }
    Ok(())
}

// Waits for the exit of a lasting service this daemon started and answers it, with its log's
// tail; a kill by this daemon reads from the exit itself.
async fn wait_for_lasting_child(
    exit: impl Future<Output = io::Result<ExitStatus>>,
    log: Arc<ServiceLog>,
    exit_sender: oneshot::Sender<io::Result<ProcessExit>>,
) {
    let composed = async {
        let status = exit.await?;
        let tail = read_provider_service_log_tail(log)
            .await
            .unwrap_or_else(|error| {
                report_unread_output(&error);
                OutputTail::new()
            });
        Ok::<_, io::Error>(compose_process_exit(
            read_child_exit(&status, lasting_child_asked_end(&status)),
            tail,
        ))
    }
    .await;
    if exit_sender.send(composed).is_err() {
        tracing::debug!("the lasting Codex service's handle dropped before its exit");
    }
}
