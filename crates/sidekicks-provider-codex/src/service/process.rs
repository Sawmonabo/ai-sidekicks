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
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, Shared};
use futures::{FutureExt as _, SinkExt, StreamExt};
use process_wrap::tokio::ChildWrapper;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_platforms::{
    CAN_SIGNAL_A_STOP, ChildEnd, LastingChild, LastingCommand, PinnedProcess, ProcessRecord,
    Spawner, ask_child_tree_to_stop, connect_unix_domain_socket, end_child_tree,
    lasting_child_asked_end, leave_daemon_scope, read_child_exit, spawn_lasting_child,
};
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::driver::child_records::{
    ChildRecord, DaemonChildRecords, RecordedChild, spawn_recorded_child,
};
use sidekicks_provider::process_exit::compose_process_exit;
use sidekicks_provider::service_log::{open_provider_service_log, read_provider_service_log_tail};
use sidekicks_std::output_tail::{OUTPUT_CHUNK_BYTES, OutputTail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::{self, Message};

use crate::service::record::KeptLaunchTelemetry;
use crate::service::telemetry_switches::CodexLaunchTelemetry;

/// The variable that opens a lasting service's shutdown socket; Codex reads it only on Windows.
const CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_NAME: &str = "CODEX_DAEMON_SHUTDOWN_SOCKET";

/// The value that variable takes.
const CODEX_DAEMON_SHUTDOWN_SOCKET_ENVIRONMENT_VALUE: &str = "1";

/// The address Codex answers a shutdown request at, over its control socket.
const CODEX_SHUTDOWN_ADDRESS: &str = "ws://localhost/daemon/shutdown";

/// How long the shutdown request waits for the control socket's answer, as Codex's own does.
const CODEX_CONTROL_SOCKET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

/// What one Codex process runs: a service start or a short command. Its debug form names each
/// environment variable but never its value, which may be a token.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CodexProcessLaunch {
    /// The distribution that resolved the executable. None runs on the daemon's machine.
    pub(crate) distribution: Option<sidekicks_contracts::place::WslPlace>,
    /// The native Codex program, absolute, never the npm launcher, which would leave its native
    /// child unpinned: `resolve_codex_native_program` gives it.
    pub(crate) program: PathBuf,
    /// The arguments after the program.
    pub(crate) arguments: Vec<String>,
    /// The whole environment, the launcher's variables set over it by
    /// `CodexNativeProgram::set_launcher_environment`; nothing is inherited from the daemon.
    pub(crate) environment: Vec<(String, String)>,
    /// The folder the process starts in.
    pub(crate) working_folder: PathBuf,
}

/// How a Codex service the daemon started ended, answered once it has: its code or signal and the
/// tail of what it printed. Every clone answers the same exit, so the supervisor's exit watch and
/// a stop's wait both read it. Fails when the wait or a read failed.
pub(crate) type CodexServiceExit = Shared<BoxFuture<'static, Result<ProcessExit, Arc<io::Error>>>>;

/// A Codex service of the daemon's own that no session runs on: a child of the daemon, prepared as
/// every one is and recorded in the daemon's child records until its reap, killed when this handle
/// drops, with the tail of what it printed kept for its exit.
pub(crate) struct ManagedCodexService {
    process_id: Option<u32>,
    ends: Arc<ChildEnds>,
    exit: CodexServiceExit,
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
pub(crate) enum CodexShutdownRequestError {
    /// The control socket could not be reached.
    #[error("the Codex service's control socket could not be reached")]
    Connect(#[source] io::Error),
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
    /// The socket could not be closed after the acknowledgment.
    #[error("the shutdown socket could not be closed")]
    Close(#[source] Box<tungstenite::Error>),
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

    /// The command that runs the launch, on its own environment alone.
    pub(crate) fn into_command(self) -> Command {
        let mut command = Command::new(self.program);
        command
            .args(self.arguments)
            .env_clear()
            .envs(self.environment)
            .current_dir(self.working_folder);
        command
    }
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
            let (waited, read) =
                tokio::join!(child.exit, read_output_tail(child.output, child.error));
            let result = waited
                .map_err(io::Error::other)
                .and_then(|result| result)
                .and_then(|status| read.map(|tail| compose_process_exit(status, tail)));
            drop(telemetry);
            if exit.send(result).is_err() {
                tracing::debug!("the Codex service's handle dropped before its exit");
            }
        });
        Self {
            process_id: None,
            ends: child.ends,
            exit: share_service_exit(received),
        }
    }

    /// The process's id, or `None` when the system gave it none.
    pub(crate) fn process_id(&self) -> Option<u32> {
        self.process_id
    }

    /// Asks the service to stop and kills it once `kill_at` passes with it still running. Answers
    /// how it ended, or `None` once the kill was asked, its end then read from `exited`.
    pub(crate) async fn stop_until(
        &self,
        kill_at: Instant,
    ) -> Option<Result<ProcessExit, Arc<io::Error>>> {
        self.ends.stop_until(self.exited(), kill_at).await
    }

    /// How the service ended, answered once it has exited and both its outputs have ended.
    pub(crate) fn exited(&self) -> CodexServiceExit {
        self.exit.clone()
    }
}

/// Starts a Codex service of the daemon's own that no session runs on, on `spawner`'s thread,
/// prepared as every child of the daemon is and recorded in `child_records` until its reap, its
/// standard input closed and both outputs kept in one tail. Fails with the record's error, the
/// spawn's, or the spawner's when its thread has ended.
pub(crate) async fn start_managed_codex_service(
    spawner: &Spawner,
    child_records: &Arc<dyn DaemonChildRecords>,
    launch: CodexProcessLaunch,
) -> io::Result<ManagedCodexService> {
    let mut command = launch.into_command();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let RecordedChild { child, record } =
        spawn_recorded_child(spawner, child_records, command, None, |_, _| Ok(())).await?;
    let process_id = child.id();
    let (ends, ends_received) = ChildEnds::new();
    let (exit, exit_received) = oneshot::channel();
    tokio::spawn(own_managed_child(child, record, ends_received, exit));
    Ok(ManagedCodexService {
        process_id,
        ends: Arc::new(ends),
        exit: share_service_exit(exit_received),
    })
}

impl LastingCodexService {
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
    pub(crate) fn has_ended(&self) -> io::Result<bool> {
        Ok(self.process.record()?.is_none())
    }

    /// Stops the service within `grace`, the bound of the whole stop, and answers how it ended:
    /// on macOS and Linux `SIGTERM`, then `SIGKILL` once `grace` passes; on Windows first Codex's
    /// own shutdown request over the service's control socket at `control_socket`, inside the
    /// grace, so a running reply finishes, then the forced end once what is left of it passes. A
    /// failed or cut shutdown request is logged and the stop goes on. Fails when the process could
    /// not be ended or its blocking stop failed to run.
    pub(crate) async fn stop(
        &self,
        grace: Duration,
        control_socket: &Path,
    ) -> io::Result<ChildEnd> {
        let started_at = Instant::now();
        if !CAN_SIGNAL_A_STOP {
            match timeout_at(started_at + grace, self.request_shutdown(control_socket)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    process_id = self.process.id(),
                    "the Codex service's shutdown request failed; it is ended after the grace"
                ),
                Err(cut) => tracing::warn!(
                    error = &cut as &(dyn Error + 'static),
                    process_id = self.process.id(),
                    "the Codex service's shutdown request ran past the grace; it is ended now"
                ),
            }
        }
        let rest_of_grace = grace.saturating_sub(started_at.elapsed());
        let process = self.process.clone();
        tokio::task::spawn_blocking(move || process.stop(rest_of_grace))
            .await
            .map_err(io::Error::other)?
    }

    /// Asks the service to drain, Codex's own graceful end, after which it refuses new turns,
    /// finishes its running replies, disconnects every client and exits by itself, with no kill
    /// after it: on macOS and Linux a hang-up through its pin, on Windows Codex's own shutdown
    /// request over its control socket at `control_socket`, a second of which would force a
    /// running reply, so a service is asked once. Answers whether the ask was delivered, `false`
    /// for a service already ended. Fails with the signal's error or the request's.
    pub(crate) async fn ask_to_drain(&self, control_socket: &Path) -> io::Result<bool> {
        if CAN_SIGNAL_A_STOP {
            return self.process.hang_up();
        }
        match self.request_shutdown(control_socket).await {
            Ok(()) => Ok(true),
            Err(_unreached) if self.has_ended()? => Ok(false),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    // Sends Codex's own shutdown request to the service over its control socket.
    async fn request_shutdown(
        &self,
        control_socket: &Path,
    ) -> Result<(), CodexShutdownRequestError> {
        let connection = connect_unix_domain_socket(control_socket)
            .await
            .map_err(CodexShutdownRequestError::Connect)?;
        request_codex_service_shutdown(connection, self.process.id()).await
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
    log_file: &Path,
) -> io::Result<LastingCodexService> {
    let error_output = open_provider_service_log(log_file).await?;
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
    let started = spawner
        .run(move || spawn_lasting_child(command))
        .await
        .and_then(|spawned| spawned);
    let LastingChild {
        process,
        record,
        exit,
    } = match started {
        Ok(started) => started,
        Err(cause) => {
            let output_tail = match read_provider_service_log_tail(log_file).await {
                Ok(output_tail) => output_tail.into_text(),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        log_file = %log_file.display(),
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
    tokio::spawn(wait_for_lasting_child(
        exit,
        log_file.to_owned(),
        exit_sender,
    ));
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

/// Sends Codex's shutdown request for `process_id` over `stream`, a connection to the service's
/// control socket, and waits for Codex to echo the id back, all within two seconds. Fails with
/// [`CodexShutdownRequestError`] naming the step that failed.
pub(crate) async fn request_codex_service_shutdown<Stream>(
    stream: Stream,
    process_id: u32,
) -> Result<(), CodexShutdownRequestError>
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(CODEX_CONTROL_SOCKET_RESPONSE_TIMEOUT, async {
        let (mut websocket, _response) =
            tokio_tungstenite::client_async(CODEX_SHUTDOWN_ADDRESS, stream)
                .await
                .map_err(Box::new)
                .map_err(CodexShutdownRequestError::Handshake)?;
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
        let is_acknowledged = if let Message::Text(acknowledgment) = &reply {
            acknowledgment.as_str() == expected
        } else {
            false
        };
        if !is_acknowledged {
            return Err(CodexShutdownRequestError::NotAcknowledged { process_id });
        }
        websocket
            .close(None)
            .await
            .map_err(Box::new)
            .map_err(CodexShutdownRequestError::Close)
    })
    .await
    .map_err(CodexShutdownRequestError::TimedOut)?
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
            .field("distribution", &self.distribution)
            .field("program", &self.program)
            .field("arguments", &self.arguments)
            .field("environment", &variables)
            .field("working_folder", &self.working_folder)
            .finish()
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

// Owns a managed service's child: ends it as asked, with everything it started, since it leads a
// group of its own, a dropped handle as a kill; retires its record once its reap saw it end, and
// answers its exit once it has exited and both its outputs have ended.
async fn own_managed_child(
    mut child: Box<dyn ChildWrapper>,
    record: ChildRecord,
    mut ends: watch::Receiver<Option<ChildEnd>>,
    exit: oneshot::Sender<io::Result<ProcessExit>>,
) {
    let standard_output = child
        .stdout()
        .take()
        .expect("the service's standard output is piped");
    let standard_error = child
        .stderr()
        .take()
        .expect("the service's standard error is piped");
    let waiting = async {
        let mut asked_end = None;
        let mut is_handle_held = true;
        let waited = loop {
            tokio::select! {
                biased;
                status = child.wait() => break status.map(|status| (status, asked_end)),
                changed = ends.changed(), if is_handle_held => {
                    let end = if changed.is_ok() {
                        let Some(end) = *ends.borrow_and_update() else {
                            continue;
                        };
                        end
                    } else {
                        is_handle_held = false;
                        ChildEnd::Kill
                    };
                    // A stop asked after a kill changes nothing.
                    if matches!(asked_end, Some(ChildEnd::Kill)) {
                        continue;
                    }
                    let asked = match end {
                        ChildEnd::Stop => ask_child_tree_to_stop(&mut *child).await,
                        ChildEnd::Kill => end_child_tree(&mut *child).await,
                    };
                    if let Err(error) = asked {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the Codex service could not be asked to end"
                        );
                    }
                    asked_end = Some(end);
                }
            }
        };
        // A wait that failed leaves the record for the next start's sweep.
        if waited.is_ok() {
            record.retire().await;
        }
        waited
    };
    let (waited, read) = tokio::join!(waiting, read_output_tail(standard_output, standard_error));
    let composed = match (waited, read) {
        (Ok((status, asked_end)), Ok(tail)) => Ok(compose_process_exit(
            read_child_exit(&status, asked_end),
            tail,
        )),
        (Err(error), _) | (_, Err(error)) => Err(error),
    };
    if exit.send(composed).is_err() {
        tracing::debug!("the Codex service's handle dropped before its exit");
    }
}

// Reads both outputs to their ends into one tail, chunk by chunk as each arrives.
async fn read_output_tail(
    mut standard_output: impl AsyncRead + Unpin,
    mut standard_error: impl AsyncRead + Unpin,
) -> io::Result<OutputTail<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    let mut tail = OutputTail::new();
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
    Ok(tail)
}

// Waits for the exit of a lasting service this daemon started and answers it, with its log's
// tail; a kill by this daemon reads from the exit itself.
async fn wait_for_lasting_child(
    exit: impl Future<Output = io::Result<ExitStatus>>,
    log_file: PathBuf,
    exit_sender: oneshot::Sender<io::Result<ProcessExit>>,
) {
    let composed = async {
        let status = exit.await?;
        let tail = read_provider_service_log_tail(&log_file).await?;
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
