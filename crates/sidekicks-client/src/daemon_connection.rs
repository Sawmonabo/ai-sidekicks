//! A connection to the daemon, opened the one way every client opens it: open a stream to it,
//! checked as the daemon's own before any byte is written, read the session token the daemon wrote
//! at its current start, then `connection.initialize` with that token before any other call,
//! answered within [`HANDSHAKE_DEADLINE`]. The token is read at every connect, because each daemon
//! start writes a new one, and once more when the daemon refuses it; a caller the daemon admits by
//! its code signature presents none and reads no token file. A supervisor then watches the
//! link: after 5 s with no frame it sends `daemon.ping` and reports the link quiet, and after 20 s
//! with no frame it counts the link lost. A lost link is opened again on the client's own schedule,
//! [`LINK_REOPEN_BACKOFF_MS`], for [`LINK_REOPEN_WINDOW`], calls made meanwhile held for it; once
//! the window has passed with every attempt failed the connection is down, every call settles
//! `connection.unavailable` at once, and only `retry` starts the schedule again. A daemon repairing
//! its database file refuses the handshake as `daemon.repairing`; the repairing form of the connect
//! keeps that link, which serves the lifecycle verbs, so the repair can be stopped or restarted.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use sidekicks_contracts::daemon::lifecycle::{
    DaemonLifecycleAccepted, DaemonPing, DaemonRestart, DaemonStop,
};
use sidekicks_contracts::daemon::recovery::DaemonRepairingDetails;
use sidekicks_contracts::jsonrpc::negotiation::{
    CURRENT_PROTOCOL_VERSION, ConnectionInitializeRequest, ConnectionInitializeResponse,
    HANDSHAKE_DEADLINE_MS, LINK_REOPEN_WINDOW_MS, NEGOTIATION_FIELD_MAX_LEN, NegotiationText,
    ProtocolVersion, SUPPORTED_PROTOCOL_VERSIONS,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::{KEYED_CALL_RESEND_WINDOW, Method};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_platforms::service::{SelectedService, scheduled_service};
use sidekicks_platforms::{
    DaemonInstance, DaemonRunFolder, RunFolderRefused, ServiceOwner, check_private_run_folder,
    daemon_run_folder,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::run_blocking;
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use crate::daemon_ending::verify_responder_on;
use crate::error::{ClientError, LinkFault, RemoteError};
use crate::service_status::observe_manual_stop;
use crate::transport::json_rpc::calls::ClientShared;
use crate::transport::json_rpc::{HandshakeAnswer, JsonRpcClient};
use crate::transport::link::Link;
use crate::transport::local_socket::{LocalSocketStream, connect_local_socket};

pub mod handshake_wait;

/// The client's own schedule for a lost link: the wait before each attempt to open it again, in
/// milliseconds, the last one repeated between attempts until [`LINK_REOPEN_WINDOW`] has passed.
pub const LINK_REOPEN_BACKOFF_MS: [u64; 5] = [100, 300, 1_000, 3_000, 10_000];

/// How long after a loss, or after a `retry`, the client keeps opening the link again: an attempt
/// starts only within it, and the connection is down once it has passed with every attempt failed.
pub const LINK_REOPEN_WINDOW: Duration = Duration::from_millis(LINK_REOPEN_WINDOW_MS);

/// How long a connect waits for the daemon's answer to `connection.initialize`; a daemon that
/// accepts the stream and never answers fails the attempt as `connection.unavailable`.
pub const HANDSHAKE_DEADLINE: Duration = Duration::from_millis(HANDSHAKE_DEADLINE_MS);

/// How long the link may carry no frame before the supervisor sends `daemon.ping`.
const QUIET_AFTER: Duration = Duration::from_secs(5);

/// How long the link may carry no frame before it counts as lost.
const LOST_AFTER: Duration = Duration::from_secs(20);

// A keyed call lost with its link goes again on the next link, which opens after the loss is seen,
// within the reopen window and at most two handshakes, the second for a token the daemon refused;
// the daemon keeps its answer only that long, past these deadlines by a margin.
const _: () = assert!(
    LOST_AFTER.as_millis() + LINK_REOPEN_WINDOW.as_millis() + 2 * HANDSHAKE_DEADLINE.as_millis()
        < KEYED_CALL_RESEND_WINDOW.as_millis(),
    "a keyed call is sent again after the daemon stops keeping its answer",
);

/// Where the daemon on this machine is reached: its run folder, which holds its token file, and its
/// socket.
#[derive(Clone, Debug)]
pub struct DaemonEndpoint {
    run_folder: DaemonRunFolder,
    isolated: Option<DaemonInstance>,
    /// Whether the handshake presents the token file's token.
    presents_token: bool,
    scheduled_start: Option<ScheduledStart>,
}

/// One app instance's launch, shared with its initial handshake and every reconnect.
#[derive(Clone, Debug, Default)]
pub struct ScheduledStart {
    desktop: Option<ReleaseVersion>,
    selected: Arc<Mutex<Option<SelectedService>>>,
    link: Arc<std::sync::Mutex<AppLink>>,
    last_stop: Option<(DaemonInstance, String)>,
}

#[derive(Debug, Default)]
struct AppLink {
    cancel: CancellationToken,
    active: Weak<ClientShared>,
}

/// How a client reaches the daemon: a stream to it, checked as the daemon's own before any byte is
/// written, and the session token the daemon wrote at its current start.
pub trait DaemonConnector: Send + Sync + 'static {
    /// The stream a connection runs over.
    type Stream: AsyncRead + AsyncWrite + Send + 'static;

    /// Opens a stream to the daemon. Fails with `ClientError::Unavailable` when nothing answers,
    /// and `RunFolder` when the stream reaches no daemon of this account's alone.
    fn open_stream(&self) -> impl Future<Output = Result<Self::Stream, ClientError>> + Send;

    /// Reads the session token the daemon wrote at its current start, or answers `None` for a
    /// caller that presents none. Fails with `ClientError::Token` when it cannot be read.
    fn read_token(
        &self,
    ) -> impl Future<Output = Result<Option<NegotiationText>, ClientError>> + Send;

    /// The app launch to verify before releasing held calls, absent for independent clients.
    fn scheduled_start(&self) -> Option<&ScheduledStart> {
        None
    }
}

/// How the connection to the daemon stands, as the supervisor reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// The link is open and frames arrive.
    Open,
    /// The link is open but no frame came for a while; a `daemon.ping` is out.
    Quiet,
    /// The link was lost and is being opened again on the schedule, for the whole reopen window;
    /// calls are held for it. `was_silent` holds where the link was dropped because the daemon
    /// sent nothing for as long as the link watch allows, a daemon that is running but hung.
    Reconnecting {
        /// Whether the link ended for the daemon's silence rather than a closed socket.
        was_silent: bool,
    },
    /// The reopen window passed with every attempt failed; calls settle `connection.unavailable`
    /// at once until `retry`.
    Down,
    /// A different device answered. No calls cross to it, and a new client is required.
    DeviceChanged,
}

/// A link's state together with its latest accepted handshake, published in one update.
#[derive(Clone, Debug)]
pub struct ConnectionStatus {
    /// How the link stands now.
    pub state: ConnectionState,
    /// Replaced only when a new socket opens, never when a quiet socket answers a ping.
    pub initialize_response: Arc<ConnectionInitializeResponse>,
    /// The process verified before replay on the socket that answered the handshake.
    pub verified_process: Option<ProcessIdentity>,
    /// The desktop can use only lifecycle requests until this process restarts.
    pub restart_only: bool,
    /// This handshake consumed a pending scheduled launch after checking its process.
    pub verified_launch: bool,
}

enum OpenedLink {
    Open(ConnectionStatus, Link),
    Repairing(RemoteError, Link),
}

/// An open daemon connection: the client past its handshake, the daemon's answer to the
/// handshake, and the supervisor that watches the link and opens it again.
pub struct DaemonConnection {
    client: JsonRpcClient,
    state: Arc<watch::Sender<ConnectionStatus>>,
    retry: Arc<Notify>,
    supervisor: JoinHandle<()>,
}

/// What the repairing form of the connect opened.
pub enum OpenedConnection {
    /// The daemon answered the handshake: an open connection, as `connect` answers it.
    Open(DaemonConnection),
    /// The daemon is repairing its database file.
    Repairing(RepairingConnection),
}

/// A link to a daemon repairing its database file, which serves only the lifecycle verbs on it;
/// dropped, it closes the link. It is never opened again.
pub struct RepairingConnection {
    details: DaemonRepairingDetails,
    client: JsonRpcClient,
    link: Link,
}

impl DaemonEndpoint {
    /// The endpoint in `run_folder`, presenting the token.
    pub fn new(run_folder: DaemonRunFolder) -> Self {
        Self {
            run_folder,
            isolated: None,
            presents_token: true,
            scheduled_start: None,
        }
    }

    /// Resolves an instance, retaining its private home identity through every reconnect.
    /// Fails when the instance's run folder is unavailable or unsafe.
    pub fn for_instance(instance: &DaemonInstance) -> io::Result<Self> {
        Ok(Self {
            isolated: instance.isolated_home().map(|_| instance.clone()),
            ..Self::new(instance.run_folder()?)
        })
    }

    /// Shares this app's launch and first observation of Stop across dial attempts.
    #[must_use]
    pub fn with_scheduled_start(mut self, start: &ScheduledStart) -> Self {
        self.scheduled_start = Some(start.clone());
        self
    }

    /// Only an account daemon may admit a signed app without a token.
    #[must_use]
    pub fn presenting_token(self, presents_token: bool) -> Self {
        Self {
            presents_token: presents_token || self.isolated.is_some(),
            ..self
        }
    }

    /// The endpoint of the daemon this account runs on this machine. Fails with the system's error
    /// when the run folder cannot be resolved: on Windows, when the account's local application
    /// data folder or its id cannot be read.
    pub fn this_machine() -> io::Result<Self> {
        daemon_run_folder().map(Self::new)
    }

    /// Recheck the private home after a wait before using an address or file in it.
    pub(crate) fn checked_folder(&self) -> Result<&DaemonRunFolder, RunFolderRefused> {
        if let Some(instance) = &self.isolated {
            instance
                .run_folder()
                .map_err(|source| self.folder_read_error(source))?;
        }
        Ok(&self.run_folder)
    }

    fn folder_read_error(&self, source: io::Error) -> RunFolderRefused {
        RunFolderRefused::Read {
            folder: self.run_folder.folder_path.clone(),
            source,
        }
    }

    /// Run filesystem checks and their dependent reads off the connection's async worker.
    async fn read_run_folder<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Self) -> Result<T, ClientError> + Send + 'static,
    ) -> Result<T, ClientError> {
        let endpoint = self.clone();
        run_blocking(move || read(&endpoint))
            .await
            .map_err(|error| self.folder_read_error(io::Error::other(error)))?
    }
}

impl ScheduledStart {
    /// Require the desktop release before sending any application traffic on this link.
    pub fn for_desktop(release: ReleaseVersion) -> Self {
        Self {
            desktop: Some(release),
            ..Self::default()
        }
    }

    /// Tie this attempt to the last Stop seen when the app opened or the person
    /// chose Start. This copy also guards the native client's reconnects.
    pub fn observe_manual_stop(&mut self, instance: DaemonInstance, last_stop: String) {
        self.last_stop = Some((instance, last_stop));
    }

    fn stopped(&self) -> io::Result<bool> {
        let Some((instance, previous)) = &self.last_stop else {
            return Ok(false);
        };
        Ok(observe_manual_stop(&instance.run_folder()?, Some(previous))?.is_none())
    }

    /// Ends this app link and its outstanding waits. Only the next link may
    /// verify a still pending launch.
    pub fn close_link(&mut self) {
        lock(&self.link).cancel.cancel();
        self.link = Arc::default();
    }

    /// The lifetime shared by one link's handshake, repair wait and reconnects.
    pub fn cancellation(&self) -> CancellationToken {
        lock(&self.link).cancel.clone()
    }

    /// Starts the app's account service unless its link already reopened. Returns false
    /// for a detached launch and fails if the scheduler refuses the registration or start.
    pub async fn start_if_disconnected(&self, program: PathBuf) -> io::Result<bool> {
        let Some(schedule) = scheduled_service() else {
            return Ok(false);
        };
        let mut selected = Arc::clone(&self.selected).lock_owned().await;
        // A reconnect can finish while main's replacement request is on its way.
        let (active, cancel) = {
            let link = lock(&self.link);
            if link.cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            (link.active.upgrade(), link.cancel.clone())
        };
        if active
            .as_ref()
            .is_some_and(|client| client.open_link().is_some())
        {
            return Ok(true);
        }
        let reconnecting = active.is_some_and(|client| client.is_waiting());
        let start = self.clone();
        run_blocking(move || {
            let current = schedule.service.read()?;
            if start.stopped()? || cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // Only a fresh start after the previous client ended can select again.
            // A refusal before dispatch leaves even the previous selection intact.
            let previous = selected.take_if(|_| !reconnecting);
            if let Err(error) = schedule.start(&current, ServiceOwner::App, &program, &mut selected)
            {
                if selected.is_none() {
                    *selected = previous;
                }
                return Err(error);
            }
            Ok(selected.is_some())
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl DaemonConnection {
    /// Connects to the daemon through `connector` and completes `connection.initialize`. Fails
    /// as the connector does, with `ClientError::Unavailable` when the handshake passes
    /// [`HANDSHAKE_DEADLINE`], and with `Remote` and `auth.token.invalid` when the daemon refuses
    /// the token and the connector still reads the one presented.
    pub async fn connect<C: DaemonConnector>(connector: C) -> Result<Self, ClientError> {
        let client = JsonRpcClient::new();
        let (status, link) = open_link(&client, &connector).await?;
        Ok(Self::supervised(client, connector, status, link))
    }

    /// `connect`, except that a daemon repairing its database file answers the link it refused
    /// beside the refusal's details rather than failing, so the repair can be stopped or restarted
    /// on it. Fails as `connect` does on every other failure.
    pub async fn connect_or_repairing<C: DaemonConnector>(
        connector: C,
    ) -> Result<OpenedConnection, ClientError> {
        let client = JsonRpcClient::new();
        match open_link_answering_repair(&client, &connector).await? {
            OpenedLink::Open(status, link) => Ok(OpenedConnection::Open(Self::supervised(
                client, connector, status, link,
            ))),
            OpenedLink::Repairing(refusal, link) => {
                // A fresh client holds no call, so installing the link sends nothing on it.
                client.install(&link)?;
                Ok(OpenedConnection::Repairing(RepairingConnection {
                    details: refusal.read_repairing_details(),
                    client,
                    link,
                }))
            }
        }
    }

    /// The connection over `link`, just opened on `client`, with its supervisor started.
    fn supervised<C: DaemonConnector>(
        client: JsonRpcClient,
        connector: C,
        status: ConnectionStatus,
        link: Link,
    ) -> Self {
        let state = Arc::new(watch::Sender::new(status));
        let retry = Arc::new(Notify::new());
        let supervisor = tokio::spawn(supervise(
            client.clone(),
            connector,
            link,
            Arc::clone(&state),
            Arc::clone(&retry),
        ));
        Self {
            client,
            state,
            retry,
            supervisor,
        }
    }

    /// The client every call and subscription goes through.
    pub fn client(&self) -> &JsonRpcClient {
        &self.client
    }

    /// The daemon's latest accepted handshake. When `compatible` is false the daemon refuses
    /// every mutating call and read calls still work.
    pub fn initialize_response(&self) -> Arc<ConnectionInitializeResponse> {
        Arc::clone(&self.state.borrow().initialize_response)
    }

    /// How the connection stands now.
    pub fn state(&self) -> ConnectionState {
        self.state.borrow().state
    }

    /// The connection's state as it changes.
    pub fn state_changes(&self) -> watch::Receiver<ConnectionStatus> {
        self.state.subscribe()
    }

    /// Starts the reconnect schedule again from its first wait once the connection is down,
    /// holding calls for it again; does nothing in any other state, so a second press while the
    /// schedule runs starts nothing more.
    pub fn retry(&self) {
        let is_restarted = self.state.send_if_modified(|status| {
            if status.state != ConnectionState::Down {
                return false;
            }
            status.state = ConnectionState::Reconnecting { was_silent: false };
            self.client.hold_calls();
            true
        });
        if is_restarted {
            self.retry.notify_one();
        }
    }

    /// Stops the supervisor, waiting until it has stopped so no reopen lands after, then closes
    /// the link; every call still waiting settles `ClientError::Unavailable`.
    pub async fn close(mut self) {
        self.supervisor.abort();
        match (&mut self.supervisor).await {
            Err(error) if error.is_panic() => tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "The connection's supervisor failed"
            ),
            Ok(()) | Err(_) => {}
        }
        self.client.close().await;
    }
}

impl Drop for DaemonConnection {
    fn drop(&mut self) {
        self.supervisor.abort();
    }
}

impl RepairingConnection {
    /// The repair's progress, as the refusal carried it.
    pub fn details(&self) -> DaemonRepairingDetails {
        self.details
    }

    /// Sends `daemon.stop`, which ends the repair and the daemon, waits once the daemon took it
    /// for the daemon to close the link as it ends, then closes it. Fails with the link's fault
    /// where it ended before the answer.
    pub async fn stop(self) -> Result<(), ClientError> {
        self.send::<DaemonStop>().await
    }

    /// Sends `daemon.restart`, which ends the repair and the daemon as a stop does, and waits for
    /// the link as [`Self::stop`] does. Fails with the link's fault where it ended before the
    /// answer.
    pub async fn restart(self) -> Result<(), ClientError> {
        self.send::<DaemonRestart>().await
    }

    async fn send<M>(self) -> Result<(), ClientError>
    where
        M: Method<Params = EmptyPayload, Result = DaemonLifecycleAccepted> + 'static,
    {
        let answer = self.client.call::<M>(&EmptyPayload {}).await;
        if answer.is_ok() {
            // The daemon closes the link only as it ends; the fault is the end itself.
            let _fault = self.link.ended().await;
        }
        self.client.close().await;
        answer.map(|DaemonLifecycleAccepted { accepted: _ }| ())
    }
}

/// The daemon on this machine through its run folder: its socket, and its token file. Connecting
/// first makes a daemon that is not running read as `Unavailable` rather than a missing folder or
/// token file.
impl DaemonConnector for DaemonEndpoint {
    type Stream = LocalSocketStream;

    fn scheduled_start(&self) -> Option<&ScheduledStart> {
        self.scheduled_start.as_ref()
    }

    async fn open_stream(&self) -> Result<LocalSocketStream, ClientError> {
        if self.isolated.is_some() || self.scheduled_start.is_some() {
            self.read_run_folder(|endpoint| {
                endpoint.checked_folder()?;
                if let Some(start) = &endpoint.scheduled_start
                    && start
                        .stopped()
                        .map_err(|error| endpoint.folder_read_error(error))?
                {
                    return Err(ClientError::Canceled);
                }
                Ok(())
            })
            .await?;
        }
        let stream = match connect_local_socket(&self.run_folder.socket_path).await {
            Ok(stream) => stream,
            Err(error) if error.is_not_listening() && self.isolated.is_none() => {
                // An absent socket can lead to a launch or offline work. Refuse an
                // unsafe existing folder even when there is no token to present.
                self.read_run_folder(|endpoint| {
                    drop(endpoint.run_folder.hold_private_if_present()?);
                    Ok(())
                })
                .await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        // A folder another account made or can write could hold a token of its own, and on macOS
        // and Linux a socket of its own, which would then prove nothing.
        self.read_run_folder(|endpoint| {
            check_private_run_folder(&endpoint.run_folder.folder_path)?;
            Ok(())
        })
        .await?;
        Ok(stream)
    }

    /// Reads the token file unless the endpoint presents no token; a file whose text is no token
    /// is refused as invalid data.
    async fn read_token(&self) -> Result<Option<NegotiationText>, ClientError> {
        if !self.presents_token {
            return Ok(None);
        }
        self.read_run_folder(|endpoint| {
            let run = endpoint.checked_folder()?;
            let path = &run.token_path;
            let token_error = |source: io::Error| ClientError::Token {
                path: path.clone(),
                source,
            };
            if path != &run.folder_path.join(DaemonRunFolder::TOKEN_FILE_NAME) {
                return Err(token_error(io::ErrorKind::InvalidInput.into()));
            }
            let parent = run
                .hold_private_if_present()?
                .ok_or_else(|| endpoint.folder_read_error(io::ErrorKind::NotFound.into()))?;
            // Bound the bytes before decoding a negotiation field counted in code points.
            let token = FileSnapshot::read_isolated_checked(
                &parent,
                path,
                NEGOTIATION_FIELD_MAX_LEN * 4,
                |file| run.verify_file(&parent, path, file),
            )
            .map_err(|source| {
                // Only a missing child returns None. A lost name during a checked
                // read must not be reported as a daemon still writing its token.
                if source.kind() == io::ErrorKind::NotFound {
                    token_error(io::Error::new(io::ErrorKind::InvalidData, source))
                } else {
                    token_error(source)
                }
            })?
            .ok_or_else(|| token_error(io::ErrorKind::NotFound.into()))?;
            String::from_utf8(token.bytes)
                .ok()
                .and_then(NegotiationText::new)
                .map(Some)
                .ok_or_else(|| {
                    token_error(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the token file holds no session token",
                    ))
                })
        })
        .await
    }
}

/// Watches each link until it ends, then opens it again on the schedule; once the reopen window
/// passed it takes the client down and waits for a `retry`, which holds calls again and starts the
/// schedule again.
async fn supervise<C: DaemonConnector>(
    client: JsonRpcClient,
    connector: C,
    first_link: Link,
    state: Arc<watch::Sender<ConnectionStatus>>,
    retry: Arc<Notify>,
) {
    let mut link = first_link;
    loop {
        let fault = watch_link(&client, &link, &state).await;
        state.send_modify(|status| {
            status.state = ConnectionState::Reconnecting {
                was_silent: matches!(fault, LinkFault::Silent),
            };
        });
        let (status, reopened) = loop {
            match reopen_on_schedule(&client, &connector, &fault).await {
                Ok(opened) => break opened,
                Err(LinkFault::DeviceChanged) => {
                    client.abandon(LinkFault::DeviceChanged);
                    state.send_modify(|status| status.state = ConnectionState::DeviceChanged);
                    return;
                }
                Err(cause) => {
                    client.abandon(cause);
                    state.send_modify(|status| status.state = ConnectionState::Down);
                    retry.notified().await;
                }
            }
        };
        link = reopened;
        state.send_replace(status);
    }
}

/// Tries to open the link after each wait of [`LINK_REOPEN_BACKOFF_MS`], then after its last wait
/// again and again, while the attempt starts within [`LINK_REOPEN_WINDOW`]; answers the first link
/// that opens. A changed device ends the wait immediately. Expiry keeps the original fault.
async fn reopen_on_schedule<C: DaemonConnector>(
    client: &JsonRpcClient,
    connector: &C,
    fault: &LinkFault,
) -> Result<(ConnectionStatus, Link), LinkFault> {
    let gives_up_at = Instant::now() + LINK_REOPEN_WINDOW;
    let mut waits = LINK_REOPEN_BACKOFF_MS.iter().copied();
    let last_wait = LINK_REOPEN_BACKOFF_MS[LINK_REOPEN_BACKOFF_MS.len() - 1];
    loop {
        let wait = waits.next().unwrap_or(last_wait);
        let attempt_at = Instant::now() + Duration::from_millis(wait);
        if attempt_at >= gives_up_at {
            sleep_until(gives_up_at).await;
            return Err(fault.clone());
        }
        sleep_until(attempt_at).await;
        match open_link(client, connector).await {
            Ok(opened) => return Ok(opened),
            Err(ClientError::Canceled) if connector.scheduled_start().is_some() => {
                return Err(fault.clone());
            }
            Err(ClientError::Unavailable {
                cause: LinkFault::DeviceChanged,
                ..
            }) => return Err(LinkFault::DeviceChanged),
            Err(error) => tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "The connection to the background service could not be opened again"
            ),
        }
    }
}

/// Watches one link until it ends, answering why: after [`QUIET_AFTER`] with no frame it reports
/// the link quiet and sends `daemon.ping`, which takes no call slot; a frame, the ping's answer or
/// the daemon's refusal of it reports it open again, and once [`LOST_AFTER`] has passed with no
/// frame it closes the link as silent.
async fn watch_link(
    client: &JsonRpcClient,
    link: &Link,
    state: &watch::Sender<ConnectionStatus>,
) -> LinkFault {
    loop {
        tokio::select! {
            fault = link.ended() => return fault,
            () = sleep_until(link.last_frame_at() + QUIET_AFTER) => {}
        }
        // A frame that came while the timer ran moves the deadline on, and shows the link live.
        if Instant::now() < link.last_frame_at() + QUIET_AFTER {
            state.send_if_modified(|status| {
                let changed = status.state != ConnectionState::Open;
                status.state = ConnectionState::Open;
                changed
            });
            continue;
        }
        state.send_modify(|status| status.state = ConnectionState::Quiet);
        let ping = pin!(client.call_on::<DaemonPing>(&EmptyPayload {}, link.shared()));
        tokio::select! {
            fault = link.ended() => return fault,
            answer = ping => {
                match answer {
                    // A refusal is the daemon's own frame, so the link is live too.
                    Ok(EmptyPayload {}) | Err(ClientError::Remote(_)) => {
                        state.send_modify(|status| status.state = ConnectionState::Open);
                    }
                    // The link's end, which the next round reads, is the failure that counts.
                    Err(error) => tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "The link watch's ping failed"
                    ),
                }
            }
            () = sleep_until(link.last_frame_at() + LOST_AFTER) => {
                if Instant::now() >= link.last_frame_at() + LOST_AFTER {
                    link.close(LinkFault::Silent);
                    return LinkFault::Silent;
                }
                // A frame came while the timer ran: the link is live, and watched afresh.
                state.send_modify(|status| status.state = ConnectionState::Open);
            }
        }
    }
}

/// Opens one link the client takes; a daemon repairing its database file fails it as
/// `ClientError::Remote` with the `daemon.repairing` refusal, its link closed.
async fn open_link<C: DaemonConnector>(
    client: &JsonRpcClient,
    connector: &C,
) -> Result<(ConnectionStatus, Link), ClientError> {
    match open_link_answering_repair(client, connector).await? {
        OpenedLink::Open(status, link) => Ok((status, link)),
        OpenedLink::Repairing(refusal, link) => {
            link.close(LinkFault::Closed);
            Err(ClientError::Remote(refusal))
        }
    }
}

/// Opens one link, answering a repairing daemon's refusal with the link it refused, not yet the
/// client's: a refused token is read again, and when it has changed since it was presented the
/// link is opened once more on a new stream with the new token, since a daemon writes its token
/// just after it binds and the refused connection serves nothing more. A caller that presents no
/// token takes the refusal as it came.
async fn open_link_answering_repair<C: DaemonConnector>(
    client: &JsonRpcClient,
    connector: &C,
) -> Result<OpenedLink, ClientError> {
    let (presented_token, outcome) = open_link_with_token(client, connector, None).await;
    match outcome {
        Err(ClientError::Remote(refusal)) if refusal.is_refusal(RefusalCode::AuthTokenInvalid) => {
            let Some(current_token) = connector.read_token().await? else {
                return Err(ClientError::Remote(refusal));
            };
            let is_unchanged = presented_token.as_ref().is_some_and(|presented| {
                bool::from(
                    presented
                        .as_str()
                        .as_bytes()
                        .ct_eq(current_token.as_str().as_bytes()),
                )
            });
            if is_unchanged {
                return Err(ClientError::Remote(refusal));
            }
            // A refusal proves a listener answered. Losing it during token rotation
            // cannot authorize a second service or an offline operation.
            match open_link_with_token(client, connector, Some(current_token))
                .await
                .1
            {
                Err(error) if error.is_not_listening() => Err(ClientError::Remote(refusal)),
                other => other,
            }
        }
        outcome => outcome,
    }
}

/// Opens a stream, reads the token unless one is given, and opens the link with it, or with none
/// where the connector presents none, the handshake held to [`HANDSHAKE_DEADLINE`]; answers the
/// token presented beside the outcome.
async fn open_link_with_token<C: DaemonConnector>(
    client: &JsonRpcClient,
    connector: &C,
    token: Option<NegotiationText>,
) -> (Option<NegotiationText>, Result<OpenedLink, ClientError>) {
    let stream = match connector.open_stream().await {
        Ok(stream) => stream,
        Err(error) => return (None, Err(error)),
    };
    let token = match token {
        Some(token) => Some(token),
        None => match connector.read_token().await {
            Ok(token) => token,
            Err(error) => return (None, Err(error)),
        },
    };
    let request = initialize_request(token.as_ref());
    let handshake = async {
        let (answer, opening) = client.initialize_link(stream, &request).await?;
        // Serialize launch with installation, including replay. Refusals, cancellation
        // and lost links leave the selection for the next attempt.
        let mut verified_process = None;
        let mut restart_only = false;
        let launch = if let HandshakeAnswer::Initialized(response) = &answer
            && let Some(start) = connector.scheduled_start()
        {
            let pending = start.selected.lock().await;
            if start.cancellation().is_cancelled() {
                return Err(ClientError::Canceled);
            }
            if pending.is_some() || start.desktop.is_some() {
                let link = opening.for_verification(response)?;
                let (process, mismatch) =
                    verify_responder_on(client, pending.clone(), start.desktop.as_ref(), link)
                        .await
                        .map_err(ClientError::ScheduledService)?;
                verified_process = Some(process);
                restart_only = start.desktop.is_some() && (mismatch || !response.compatible);
            }
            let check = start.clone();
            if run_blocking(move || check.stopped())
                .await
                .map_err(|error| ClientError::ScheduledService(io::Error::other(error)))?
                .map_err(ClientError::ScheduledService)?
            {
                return Err(ClientError::Canceled);
            }
            // Close may have overtaken the status read. Hold the lifetime lock only
            // over the synchronous install and consumption of this link's proof.
            let current = lock(&start.link);
            if current.cancel.is_cancelled() {
                return Err(ClientError::Canceled);
            }
            Some((pending, current))
        } else {
            None
        };
        let link = opening.accept(&answer, restart_only)?;
        match answer {
            HandshakeAnswer::Initialized(response) => {
                let verified_launch = if let Some((mut pending, mut current)) = launch {
                    current.active = client.downgrade();
                    pending.take().is_some()
                } else {
                    false
                };
                let status = ConnectionStatus {
                    state: ConnectionState::Open,
                    initialize_response: Arc::new(response),
                    verified_process,
                    restart_only,
                    verified_launch,
                };
                Ok(OpenedLink::Open(status, link))
            }
            HandshakeAnswer::Repairing(refusal) => Ok(OpenedLink::Repairing(refusal, link)),
        }
    };
    let outcome = match timeout(HANDSHAKE_DEADLINE, handshake).await {
        Ok(outcome) => outcome,
        // The handshake's link ends as its future is dropped.
        Err(_elapsed) => Err(ClientError::not_connected(LinkFault::Silent)),
    };
    (token, outcome)
}

/// The handshake: this build's version, every version it speaks, and the session token, if any.
pub(crate) fn initialize_request(token: Option<&NegotiationText>) -> ConnectionInitializeRequest {
    let versions = SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .map(|version| {
            ProtocolVersion::new((*version).to_owned()).expect("this build's versions are dates")
        })
        .collect();
    ConnectionInitializeRequest {
        protocol_version: ProtocolVersion::new(CURRENT_PROTOCOL_VERSION.to_owned())
            .expect("this build's version is a date"),
        supported_protocols: Some(
            BoundedVec::new(versions).expect("this build speaks one to 32 versions"),
        ),
        client_id: None,
        session_token: token.cloned(),
        capabilities: None,
    }
}
