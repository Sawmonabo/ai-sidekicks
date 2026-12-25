//! One task per credential home redials dropped connections and restarts crashed processes.
//! Draining refuses new work while turns finish. A joined service owns its own process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::caller_process::provider_services::ProviderServiceProcesses;
use sidekicks_platforms::{ProcessRecord, Spawner};
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::child_records::DaemonChildRecords;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::mcp_server::private::PrivateMcpServers;
use sidekicks_provider::port::raw_provider_messages::RawProviderMessages;
use sidekicks_provider::pricing::receiver::TelemetryTarget;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app_server_protocol::CONFIG_WARNING_METHOD;
use crate::exec_relay::{CodexExecRelay, CodexExecRelayDependencies};
use crate::native_program::CodexNativeCommand;
use crate::server_requests::{CodexServerRequestResponder, CodexTokenRefresher};
use crate::service::asks::CodexServiceAsks;
use crate::service::command_line::CodexHookCommands;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::supervisor::connection_events::ServiceConnectionEvents;
use crate::service::supervisor::drain::LastingServiceDrains;
use crate::service::supervisor::events::CodexServiceEvents;
use crate::service::supervisor::own_record::OwnedServiceRecord;
use crate::service::supervisor::refusals::{crash_loop_refusal, shut_down_refusal, start_failure};
use crate::service::supervisor::routing::CodexServiceRouting;
use crate::service::supervisor::runner::{RunnerInput, ServiceRunner};
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::supervisor::transition::state::SupervisorState;
use crate::service::supervisor::transition::{CodexServiceAvailability, Supervision};
use crate::service::switching::CodexSwitchingAccount;
use crate::service::threads::{CODEX_HELD_FRAME_MAX_BYTES, CodexServiceThreads, ThreadClaim};
use crate::session::conversation_release::CodexConversationRelease;
use crate::session::errors::{CODEX_DRAINING_REASON, CODEX_INVALID_REQUEST_CODE, CodexError};
use crate::session::inbound::{CodexSessionInbound, CodexSessionInboundSender};
use crate::session::state::CODEX_THREAD_FRAME_ROUTER_CONFIG;
use crate::shells::CodexShellKind;
use crate::telemetry::exports::CodexExports;
use crate::terminal_session::conversations::CodexTerminalConversations;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexConnectionEvents,
    CodexConnectionHandlers, open_codex_connection,
};
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::{CodexSocketWait, dial_service};
use crate::version::CODEX_CLIENT_NAME;

mod timeline;
pub(crate) use timeline::CodexAccountTimeline;
pub(crate) mod away;
pub(crate) mod connection_events;
pub(crate) mod drain;
pub(crate) mod events;
mod launch;
mod loaded_threads;
pub(crate) mod own_record;
mod rate_limit_readings;
pub(crate) mod reconnect;
pub(crate) mod refusals;
pub(crate) mod routing;
mod runner;
pub(super) use runner::SERVICE_STOP_GRACE;
pub(crate) mod running_turns;
mod skill_packs;
pub(crate) mod start;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_service;
mod transition;
mod windows_sandbox;

/// How long a resume waits for the previous service to unload the conversation.
pub(crate) const CODEX_UNLOAD_TIMEOUT: Duration = CODEX_REQUEST_TIMEOUT;

// The next service id; ids never repeat within a daemon.
static NEXT_SERVICE_ID: AtomicU64 = AtomicU64::new(1);

/// Resolves the configured command again on each start.
pub(crate) trait CodexProgramResolver: Send + Sync {
    /// Returns the current build and its environment, or the driver's resolution error.
    fn resolve<'call>(
        &'call self,
        home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>>;
}

/// What every service of one driver starts, connects and reports through.
#[derive(Clone)]
pub(crate) struct CodexServiceDependencies {
    /// Stored provider installation readings for account commands with no session.
    pub(crate) pool: Arc<sidekicks_store::database::connection::read_pool::DatabaseReadPool>,
    /// The command override for the place that owns a launch.
    pub(crate) command_search: Arc<sidekicks_provider::command_search::ProviderCommandSearch>,
    /// The distribution that owns this service and its local configuration.
    pub(crate) guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
    /// The protected names used for launches in any place.
    pub(crate) reserved_names: Arc<sidekicks_provider::spawn_environment::ReservedEnvironmentNames>,
    /// Runs saved handlers Codex does not run itself.
    pub(crate) agent_hooks: sidekicks_provider::port::agent_hook::AgentHookPort,
    /// The shared project packs, including each account's newly installed plugin IDs.
    pub(crate) session_packs: sidekicks_provider::driver::session_pack::SessionPacks,
    /// The driver's shared model windows and measured compaction points.
    pub(crate) model_windows: Arc<crate::model_windows::CodexModelWindowCache>,
    /// The daemon's spawner thread.
    pub(crate) spawner: Spawner,
    /// The serving processes of the connections the daemon holds, for the caller check.
    pub(crate) provider_services: Arc<ProviderServiceProcesses>,
    /// The daemon's provider processes, whose one spawn count each process pinned draws from.
    pub(crate) processes: Arc<ProviderProcessRegistry>,
    /// Records short-lived children. Lasting services keep their own records.
    pub(crate) child_records: Arc<dyn DaemonChildRecords>,
    /// Resolves the Codex command at each start.
    pub(crate) program: Arc<dyn CodexProgramResolver>,
    /// The daemon's data folder, holding service records and the working folder.
    pub(crate) data_folder: PathBuf,
    /// The daemon's logs folder, where each lasting service writes its log.
    pub(crate) logs_folder: PathBuf,
    /// The person's own Codex folder, whose privacy choices each account service's start reads.
    pub(crate) personal_home: PathBuf,
    /// More `key=value` switches every service the daemon starts runs with.
    pub(crate) additional_config_overrides: Vec<String>,
    /// How long a start or redial has to dial and complete its handshake.
    pub(crate) startup_timeout: Duration,
    /// Whether the daemon can answer the terminal service's hook commands.
    pub(crate) dispatches_hook_mode: bool,
    /// The shell the daemon quotes its hook commands for.
    pub(crate) session_shell_kind: Arc<dyn Fn() -> CodexShellKind + Send + Sync>,
    /// The session's recovery, told of exits, recoveries, crash loops and planned restarts.
    pub(crate) events: Arc<dyn CodexServiceEvents>,
    /// The conversations sessions moved off, which see each of their frames first.
    pub(crate) release: Arc<CodexConversationRelease>,
    /// Drains of services that yielded the home's link, held until registry shutdown.
    pub(crate) drains: LastingServiceDrains,
    /// Retirements and join checks the driver waits for at shutdown.
    pub(crate) tasks: TaskTracker,
    /// What the account services' executor relays start and report through.
    pub(crate) exec_relay: Arc<CodexExecRelayDependencies>,
    /// The account the switching service carries and how its tokens are found and handed.
    pub(crate) switching: Arc<CodexSwitchingAccount>,
    /// The accounts reader, which an API-key account's key is read through at each start.
    pub(crate) provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Registers each local configuration folder used by account reads in a distribution.
    pub(crate) account_registry:
        Arc<PortRegistration<Arc<sidekicks_provider::account::registry::ProviderAccountRegistry>>>,
    /// Serializes commands that can refresh the same account on different installations.
    pub(crate) account_home_lock:
        Arc<PortRegistration<Arc<sidekicks_provider::account::home_lock::AccountHomeLock>>>,
    /// Private declarations live outside Codex's user and project files.
    pub(crate) private_mcp_servers: Arc<PortRegistration<Arc<dyn PrivateMcpServers>>>,
    /// Where the account and switching services export, read at each launch.
    pub(crate) telemetry_target: Arc<PortRegistration<Arc<TelemetryTarget>>>,
    /// The register each launch takes its tag from, which the driver's export reader reads.
    pub(crate) exports: Arc<CodexExports>,
    /// Where every message a service sends on a connection is recorded word for word.
    pub(crate) raw_messages: Arc<PortRegistration<Arc<dyn RawProviderMessages>>>,
}

/// The socket one service listens on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexServiceSocket {
    /// Where the daemon dials it.
    pub(crate) path: PathBuf,
    /// The home's own control socket, which a terminal joins: the same as `path`, or the link the
    /// home's terminal service is pointed at when this service listens on a socket of its own.
    pub(crate) home_socket: PathBuf,
}

/// One service's identity among a driver's services, for the conversation release's bookkeeping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodexServiceId(u64);

/// The connection, version and process of the service while it is up.
#[derive(Default)]
struct LiveService {
    connection: Option<Arc<CodexAppServerConnection>>,
    version: Option<SpawnedProviderVersionReading>,
    // Minted where the process is pinned, so a later process on a reused pid is another.
    process: Option<ProviderProcessIdentity>,
}

/// One Codex service and the daemon's connection on it.
pub(crate) struct CodexService {
    installed_skills: tokio::sync::Mutex<skill_packs::InstalledSkills>,
    id: CodexServiceId,
    home: CodexServiceHome,
    socket: CodexServiceSocket,
    dependencies: Arc<CodexServiceDependencies>,
    // The `-c` switches this service alone starts with, after the driver's.
    config_overrides: Vec<String>,
    supervision: Mutex<Supervision>,
    inputs: mpsc::UnboundedSender<RunnerInput>,
    availability: watch::Sender<CodexServiceAvailability>,
    // How many times it was reported answering nothing, for a service the daemon only joined.
    unanswered: watch::Sender<u64>,
    // Since when it has been anything but up; `None` while it is up or before its first publish.
    away_since: Mutex<Option<tokio::time::Instant>>,
    live: Mutex<LiveService>,
    // Where the socket of the process the last start brought up really is, which the home's link
    // is cleared against once that process ends.
    physical_socket: Mutex<Option<PathBuf>>,
    // The record file of the lasting process the last start brought up, which a former daemon's
    // service joined keeps under its own socket's name; a launch publishes it before writing it.
    owned_record: Mutex<Option<Arc<OwnedServiceRecord>>>,
    // The log of the lasting process a start named, which the diagnostic-log expiry leaves alone
    // while the service runs.
    lasting_log_file: Mutex<Option<PathBuf>>,
    // Codex's native command the last start launched or, for a service only joined, resolved.
    native_command: Mutex<Option<CodexNativeCommand>>,
    // The daemon's command hooks the last start ran the service with; `None` where it runs none.
    hook_commands: Mutex<Option<CodexHookCommands>>,
    /// Provider-reported hook identities, shared only within this service's launch.
    pub(super) hook_identities: crate::service::trust::HookCache,
    // An off switch may join a retained process solely to wait for its work to end.
    retiring_terminal: Mutex<Option<CancellationToken>>,
    // Whether the home's link was moved onto this service's own socket and it still holds it.
    holds_home_link: AtomicBool,
    // The ticket of the connection whose frames are routed; an older one's are not.
    routed_dial: AtomicU64,
    threads: Arc<Mutex<CodexServiceThreads>>,
    // Shared with the hook a complete rate-limit read's answer runs on the reader.
    routing: Arc<Mutex<CodexServiceRouting>>,
    // The executor relay its first account start made; a terminal service never has one.
    exec_relay: OnceLock<Arc<CodexExecRelay>>,
    // What the daemon last saw of the conversations people typed in a terminal on it.
    terminal_conversations: Arc<CodexTerminalConversations>,
}

impl CodexServiceSocket {
    /// Whether the service listens on the home's own control socket, which it names with a bare
    /// `unix://`.
    pub(crate) fn is_home_socket(&self) -> bool {
        self.path == self.home_socket
    }
}

impl CodexService {
    /// A stopped service of `kind` on `home` listening on `socket`, started with `config_overrides`
    /// after the driver's own switches; its runner runs until the service is let go of. Must be
    /// called within the daemon's runtime.
    pub(crate) fn new(
        home: CodexServiceHome,
        socket: CodexServiceSocket,
        kind: CodexServiceKind,
        dependencies: Arc<CodexServiceDependencies>,
        config_overrides: Vec<String>,
    ) -> Arc<Self> {
        let (inputs, received) = mpsc::unbounded_channel();
        let service = Arc::new(Self {
            id: CodexServiceId(NEXT_SERVICE_ID.fetch_add(1, Ordering::Relaxed)),
            home,
            socket,
            dependencies,
            config_overrides,
            supervision: Mutex::new(Supervision::new(kind)),
            inputs,
            availability: watch::Sender::new(CodexServiceAvailability::Stopped),
            unanswered: watch::Sender::new(0),
            away_since: Mutex::default(),
            live: Mutex::default(),
            installed_skills: tokio::sync::Mutex::default(),
            physical_socket: Mutex::default(),
            owned_record: Mutex::default(),
            lasting_log_file: Mutex::default(),
            native_command: Mutex::default(),
            hook_commands: Mutex::default(),
            hook_identities: Default::default(),
            retiring_terminal: Mutex::default(),
            holds_home_link: AtomicBool::new(false),
            routed_dial: AtomicU64::new(0),
            threads: Arc::new(Mutex::new(CodexServiceThreads::new(
                CODEX_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames,
                CODEX_HELD_FRAME_MAX_BYTES,
                CODEX_THREAD_FRAME_ROUTER_CONFIG.pending_registration_timeout,
                Arc::new(|unclaimed| {
                    for frame in unclaimed {
                        CodexTransportDiagnostic::UnroutedThreadFrame {
                            method: frame.method,
                            thread_id: frame.thread_id,
                        }
                        .report();
                    }
                }),
            ))),
            routing: Arc::default(),
            exec_relay: OnceLock::new(),
            terminal_conversations: Arc::default(),
        });
        let held_frame_expiry = service.lock_threads().watch_expiry();
        tokio::spawn(
            ServiceRunner::new(Arc::downgrade(&service), received, held_frame_expiry).run(),
        );
        service
    }

    /// The service's identity among the driver's services.
    pub(crate) fn id(&self) -> CodexServiceId {
        self.id
    }

    /// The home the service runs on.
    pub(crate) fn home(&self) -> &CodexServiceHome {
        &self.home
    }

    /// The socket the daemon dials.
    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket.path
    }

    /// Where the socket of the process the last start brought up really is: the target of the link
    /// it was dialed through, or the path itself where that is no link; `None` before any start.
    pub(crate) fn physical_socket(&self) -> Option<PathBuf> {
        self.lock_physical_socket().clone()
    }

    /// Whether the home's link was moved onto this service's own socket and still belongs to it, so
    /// its restart after a crash points the link back at it.
    pub(crate) fn holds_home_link(&self) -> bool {
        self.holds_home_link.load(Ordering::Acquire)
    }

    /// Records whether the home's link belongs to this service, as the registry moves it on.
    pub(crate) fn set_holds_home_link(&self, is_held: bool) {
        self.holds_home_link.store(is_held, Ordering::Release);
    }

    /// A terminal awaiting retirement needs no replacement, even if its hooks changed.
    pub(crate) fn retire_terminal(&self) -> CancellationToken {
        lock(&self.retiring_terminal)
            .get_or_insert_default()
            .clone()
    }

    /// Withdraw the wait for its last user before reusing the same process and connection.
    pub(crate) fn resume_terminal(&self) {
        if let Some(retiring) = lock(&self.retiring_terminal).take() {
            retiring.cancel();
        }
    }

    /// Whether this terminal connection is now only waiting for its existing users to leave.
    pub(crate) fn is_retiring_terminal(&self) -> bool {
        lock(&self.retiring_terminal).is_some()
    }

    /// Tells the service a second service started beside it took its place on its home, so it is
    /// never started again and its record goes once its process ends.
    pub(crate) fn mark_replaced(&self) {
        self.send(SupervisorEvent::Replaced);
    }

    /// The kind of service it is, as its last start found it; a session's recovery and a
    /// conversation's purge read it.
    pub(crate) fn kind(&self) -> CodexServiceKind {
        self.lock_supervision().kind()
    }

    /// The process the daemon started or re-pinned, while it runs.
    #[cfg(test)]
    pub(crate) fn process_id(&self) -> Option<u32> {
        self.process_identity().map(|identity| identity.process_id)
    }

    /// The identity of the process the daemon started or re-pinned, while it runs: its pid and
    /// the spawn sequence drawn when it was pinned.
    pub(crate) fn process_identity(&self) -> Option<ProviderProcessIdentity> {
        self.lock_live().process
    }

    /// The last reported version paired with the build resolved at startup.
    pub(crate) fn version_reading(&self) -> Option<SpawnedProviderVersionReading> {
        self.lock_live().version.clone()
    }

    /// The queue of every session attached to the service.
    pub(crate) fn attached_sessions(&self) -> Vec<CodexSessionInboundSender> {
        self.lock_routing().attached()
    }

    /// The `--listen` address a launch on `socket` starts with: a bare `unix://` on the home's own
    /// control socket, the path otherwise.
    pub(crate) fn listen_address(&self, socket: &Path) -> String {
        if socket == self.socket.home_socket && self.dependencies.guest.is_none() {
            "unix://".to_owned()
        } else {
            format!("unix://{}", socket.display())
        }
    }

    /// Starts the service, or joins it, waiting at most `bound`; callers meanwhile share the
    /// start, and a restart or redial under way is waited for. Fails with `CodexError::Transport`
    /// while the service is down after a crash loop or shut down, while it is still reconnecting
    /// at the bound, and with the start's failure as its cause.
    pub(crate) async fn ensure_started(&self, bound: Duration) -> Result<(), CodexError> {
        let mut availability = self.availability.subscribe();
        let current = availability.borrow_and_update().clone();
        match current {
            CodexServiceAvailability::Up => return Ok(()),
            CodexServiceAvailability::CrashLoop => return Err(crash_loop_refusal()),
            CodexServiceAvailability::ShutDown => return Err(shut_down_refusal()),
            CodexServiceAvailability::Stopped
            | CodexServiceAvailability::Starting
            | CodexServiceAvailability::Reconnecting
            | CodexServiceAvailability::Restarting
            | CodexServiceAvailability::StartFailed(_)
            | CodexServiceAvailability::Stopping => {}
        }
        self.send(SupervisorEvent::Start);
        Self::wait_for_start(availability, bound).await
    }

    /// Joins a start or recovery another caller already requested. A passive reader must
    /// never send a fresh start through a service that could wake its distribution.
    pub(super) async fn join_start(&self, bound: Duration) -> Result<(), CodexError> {
        let mut availability = self.availability.subscribe();
        // A new transient is visible before its creator's Start reaches the supervisor.
        // Only a later transition back to Stopped proves that start was abandoned.
        if !matches!(
            &*availability.borrow_and_update(),
            CodexServiceAvailability::Stopped
        ) {
            availability.mark_changed();
        }
        Self::wait_for_start(availability, bound).await
    }

    async fn wait_for_start(
        mut availability: watch::Receiver<CodexServiceAvailability>,
        bound: Duration,
    ) -> Result<(), CodexError> {
        let waited = tokio::time::timeout(bound, async {
            loop {
                if availability.changed().await.is_err() {
                    return Err(shut_down_refusal());
                }
                let current = availability.borrow_and_update().clone();
                match current {
                    CodexServiceAvailability::Up => return Ok(()),
                    CodexServiceAvailability::StartFailed(failure) => {
                        return Err(start_failure(failure));
                    }
                    CodexServiceAvailability::CrashLoop => return Err(crash_loop_refusal()),
                    CodexServiceAvailability::ShutDown => return Err(shut_down_refusal()),
                    CodexServiceAvailability::Stopped => {
                        return Err(CodexError::Transport {
                            detail: "The Codex service was stopped while it was starting."
                                .to_owned(),
                            cause: None,
                        });
                    }
                    CodexServiceAvailability::Starting
                    | CodexServiceAvailability::Reconnecting
                    | CodexServiceAvailability::Restarting
                    | CodexServiceAvailability::Stopping => {}
                }
            }
        })
        .await;
        waited.unwrap_or_else(|_elapsed| {
            let is_reconnecting = matches!(
                &*availability.borrow(),
                CodexServiceAvailability::Reconnecting
            );
            let detail = if is_reconnecting {
                "The Codex service is reconnecting.".to_owned()
            } else {
                format!(
                    "The Codex service did not start within {} seconds.",
                    bound.as_secs()
                )
            };
            Err(CodexError::Transport {
                detail,
                cause: None,
            })
        })
    }

    /// The connection while the service is up. Fails with `CodexError::Transport` otherwise.
    pub(crate) fn connection(&self) -> Result<Arc<CodexAppServerConnection>, CodexError> {
        self.lock_live()
            .connection
            .clone()
            .ok_or_else(|| CodexError::Transport {
                detail: "The Codex service is not running.".to_owned(),
                cause: None,
            })
    }

    /// Whether the service takes new work: one draining toward its exit refuses it with Codex's
    /// own words, which refuse `provider.unavailable`, while reads and interrupts go on.
    pub(crate) fn check_takes_new_work(&self, method: &str) -> Result<(), CodexError> {
        if let SupervisorState::Up {
            draining: Some(message),
            ..
        } = self.lock_supervision().state()
        {
            return Err(CodexError::ProviderRequest {
                method: method.to_owned(),
                code: CODEX_INVALID_REQUEST_CODE,
                message: message.clone(),
                reason: Some(CODEX_DRAINING_REASON.to_owned()),
                data: None,
            });
        }
        Ok(())
    }

    /// Opens a second connection on the running service that belongs to no session, for a read
    /// that must not touch one, such as the capability probe, or a conversation of the driver's
    /// own, such as a title's; its notifications and close go to `events`. Fails as a start or a
    /// dial fails.
    pub(crate) async fn open_detached_connection(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> Result<CodexAppServerConnection, CodexError> {
        self.ensure_started(self.dependencies.startup_timeout)
            .await?;
        let socket = self.physical_socket();
        self.dial_detached_connection(
            socket.as_deref().unwrap_or(self.socket_path()),
            events,
            self.dependencies.startup_timeout,
        )
        .await
    }

    /// Dials a connection that belongs to no session on whatever listens at `socket`, with no
    /// start, its handshake answered within `bound`; its notifications and close go to `events`.
    /// Fails as the dial or the handshake fails.
    pub(crate) async fn dial_detached_connection(
        &self,
        socket: &Path,
        events: Arc<dyn CodexConnectionEvents>,
        bound: Duration,
    ) -> Result<CodexAppServerConnection, CodexError> {
        let (sender, receiver) = dial_service(
            socket,
            CodexSocketWait::Never,
            &self.dependencies,
            &CancellationToken::new(),
        )
        .await?;
        let (connection, _reply) = open_codex_connection(
            sender,
            receiver,
            self.detached_connection_handlers(events),
            CODEX_CLIENT_NAME,
            bound,
        )
        .await?;
        Ok(connection)
    }

    /// The handlers of a connection on the service that belongs to no session: its notifications
    /// and close to `events`, no ask routed, and the switching service's token refreshes answered
    /// as on its main connection, since Codex sends one to every connection and takes the first
    /// answer.
    pub(crate) fn detached_connection_handlers(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> CodexConnectionHandlers {
        CodexConnectionHandlers {
            events,
            responder: None,
            token_refresher: self.token_refresher(),
            raw_messages: Arc::clone(&self.dependencies.raw_messages),
        }
    }

    // Only services running on handed tokens ask the daemon for a refresh.
    fn token_refresher(&self) -> Option<Arc<dyn CodexTokenRefresher>> {
        (matches!(self.home.kind, CodexHomeKind::Switching)
            || self.dependencies.guest.is_some()
                && !self.uses_mounted_home()
                && self.home.provider_account_id().is_some())
        .then(|| Arc::clone(&self.dependencies.switching) as Arc<dyn CodexTokenRefresher>)
    }

    /// Whether the service is up or on its way back up: starting, reconnecting or restarting.
    pub(crate) fn is_serving(&self) -> bool {
        let is_up = matches!(*self.availability.borrow(), CodexServiceAvailability::Up);
        is_up || self.is_coming_back()
    }

    /// Whether the service stays down after its crash loop, until a restart starts it again.
    pub(crate) fn is_crash_looped(&self) -> bool {
        matches!(
            *self.availability.borrow(),
            CodexServiceAvailability::CrashLoop
        )
    }

    /// Whether the service is on its way back up: starting, reconnecting or restarting, after which
    /// its conversations resume at the settings their records hold.
    pub(crate) fn is_coming_back(&self) -> bool {
        self.availability.borrow().is_coming_back()
    }

    /// Answers once the service is no longer on its way back up: up, or ended, stopped or down.
    pub(crate) async fn when_back(&self) {
        self.wait_for(|availability| !availability.is_coming_back())
            .await;
    }

    /// Answers once the service is shut down for good with the daemon.
    pub(crate) async fn when_shut_down(&self) {
        self.wait_for(|availability| matches!(availability, CodexServiceAvailability::ShutDown))
            .await;
    }

    /// Stops the service and answers once it is stopped: the daemon's own process ends, a joined
    /// one is only disconnected.
    pub(crate) async fn stop(&self) {
        self.send(SupervisorEvent::Stop);
        self.wait_for(|availability| {
            matches!(
                availability,
                CodexServiceAvailability::Stopped | CodexServiceAvailability::ShutDown
            )
        })
        .await;
    }

    /// Shuts the service down for good as the daemon stops or restarts, every stop of it ending by
    /// `deadline`, and answers once it has or the deadline passed; under a restart a lasting
    /// service is only disconnected and keeps running in its record.
    pub(crate) async fn shutdown(&self, intent: DaemonStopIntent, deadline: tokio::time::Instant) {
        self.send_input(RunnerInput::shutdown(intent, deadline));
        if tokio::time::timeout_at(deadline, self.when_shut_down())
            .await
            .is_err()
        {
            tracing::debug!("a Codex service's shutdown was cut at the daemon's stop deadline");
        }
    }

    /// Restarts a service left down after its crash loop, forgetting the crash window, and answers
    /// once it is up again, the restart and the start together bounded by `bound`; a service not
    /// down after a crash loop is only started or joined. Fails as [`Self::ensure_started`] fails,
    /// and with the crash loop's refusal when the service never left it within `bound`.
    pub(crate) async fn restart_after_crash_loop(&self, bound: Duration) -> Result<(), CodexError> {
        let deadline = tokio::time::Instant::now() + bound;
        let mut availability = self.availability.subscribe();
        let is_crash_looped = matches!(
            *availability.borrow_and_update(),
            CodexServiceAvailability::CrashLoop
        );
        if is_crash_looped {
            self.send(SupervisorEvent::Restart);
            // Started only once it left the crash loop, so the loop's own state is never read as
            // the restart's answer; a replaced service that stays in it is answered at the bound.
            let has_left = availability
                .wait_for(|current| !matches!(current, CodexServiceAvailability::CrashLoop));
            match tokio::time::timeout_at(deadline, has_left).await {
                Ok(Ok(_left)) => {}
                Ok(Err(_closed)) => return Err(shut_down_refusal()),
                Err(_elapsed) => return Err(crash_loop_refusal()),
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.ensure_started(remaining).await
    }

    /// A start on the program as it is now: an account service stops and starts, a terminal
    /// service hands its planned restart to the session's recovery, a joined one is redialed.
    pub(crate) fn request_planned_restart(&self) {
        self.send(SupervisorEvent::PlannedRestart);
    }

    /// Restarts an account's service on the program as it is now, or dials a joined one again, and
    /// answers once it is up again, the start bounded as [`Self::ensure_started`] bounds it. Fails
    /// as that start fails.
    pub(crate) async fn restart_planned(&self) -> Result<(), CodexError> {
        let mut availability = self.availability.subscribe();
        availability.borrow_and_update();
        self.send(SupervisorEvent::PlannedRestart);
        // Up again only once it left Up, so the old process is never taken for the new one.
        if availability
            .wait_for(|current| !matches!(current, CodexServiceAvailability::Up))
            .await
            .is_err()
        {
            return Err(shut_down_refusal());
        }
        self.ensure_started(self.dependencies.startup_timeout).await
    }

    // On a joined service the daemon holds no session on any more, Codex's managed daemon it
    // joined may be free to take over, so the service checks; any other is told nothing.
    fn last_conversation_closed(&self) {
        if self.kind() == CodexServiceKind::Joined && self.lock_routing().is_empty() {
            self.send(SupervisorEvent::LastConversationClosed);
        }
    }

    /// Sends a session's frames and asks to `sender` from now on, and first the config warnings
    /// the service sent that the session has not heard.
    pub(crate) fn attach_session(&self, sender: CodexSessionInboundSender) {
        let session_id = sender.session_id();
        let mut routing = self.lock_routing();
        let warnings = routing.config_warnings.attach(session_id);
        // A start's own warnings follow the service's, which its reading began from.
        let start_warnings = self.lock_threads().take_start_warnings(session_id);
        for warning in warnings.into_iter().chain(start_warnings) {
            // A queue whose task ended takes nothing more; its session is closing.
            let _unheard = sender
                .push(CodexSessionInbound::Frame {
                    method: CONFIG_WARNING_METHOD.to_owned(),
                    params: warning,
                })
                .is_ok();
        }
        routing.attach(sender);
    }

    /// Forgets a closed session's reading, so a later session under its id begins it again.
    pub(crate) fn forget_session_reading(&self, session_id: &SessionId) {
        self.lock_routing()
            .config_warnings
            .forget_session(session_id);
    }

    /// Stops sending a session its frames; the last session the daemon held on a joined service
    /// leaving has it check whether Codex's managed daemon it joined is free.
    pub(crate) fn detach_session(&self, session_id: &SessionId) {
        if self.lock_routing().detach(session_id) {
            self.last_conversation_closed();
        }
    }

    /// Queues `item` for one session; hands it back where no attached session's queue took it.
    pub(crate) fn push_session_item(
        &self,
        session_id: &SessionId,
        item: CodexSessionInbound,
    ) -> Result<(), Box<CodexSessionInbound>> {
        match self.lock_routing().session(session_id) {
            Some(session) => session.push(item),
            None => Err(Box::new(item)),
        }
    }

    /// Records a conversation as a session's and delivers the frames held for it, in order.
    pub(crate) fn register_thread(&self, thread_id: String, session_id: SessionId) {
        self.register_routed_thread(&self.lock_routing(), thread_id, session_id);
    }

    /// Records a side question's read-only copy as the session's, marked so its commands are
    /// given no way to ask the person anything.
    pub(crate) fn register_side_question_thread(&self, thread_id: String, session_id: SessionId) {
        self.lock_threads().mark_side_question(thread_id.clone());
        self.register_thread(thread_id, session_id);
    }

    /// Forgets one conversation, remembering the session it was bound to until it is registered
    /// again; a side question's copy's session is told, since the copy's turn now never ends.
    pub(crate) fn release_thread(&self, thread_id: &str) {
        if let Some(session_id) = self.unregister_thread(thread_id) {
            let thread_id = thread_id.to_owned();
            // A session already let go holds no turn of the copy.
            let _is_taken = self
                .push_session_item(
                    &session_id,
                    CodexSessionInbound::SideQuestionReleased { thread_id },
                )
                .is_ok();
        }
    }

    /// Whether `thread_id` is a live side question's copy, whose spend is its session's own.
    pub(crate) fn is_side_question_thread(&self, thread_id: &str) -> bool {
        self.lock_threads().is_side_question(thread_id)
    }

    /// Every conversation one session holds here: its own and its helpers'.
    pub(crate) fn threads_of(&self, session_id: &SessionId) -> Vec<String> {
        self.lock_threads().threads_of(session_id)
    }

    /// Opens a claim on the conversation a start or fork in flight is about to name, so its
    /// frames are held until it is registered.
    pub(crate) fn begin_thread_claim(&self) -> ThreadClaim {
        CodexServiceThreads::begin_claim(&self.threads, None)
    }

    /// Opens the claim of `session_id`'s own `thread/start`, which also takes the config warnings
    /// Codex sends while that start is in flight.
    pub(crate) fn begin_thread_start_claim(&self, session_id: SessionId) -> ThreadClaim {
        CodexServiceThreads::begin_claim(&self.threads, Some(session_id))
    }

    /// Answers once Codex sends `thread_id`'s `thread/closed`, or once the connection ends, which
    /// unloads it too. Armed before the step that leads to the close, so the notice cannot come
    /// first; dropping it stops the wait.
    pub(crate) fn wait_for_thread_closed(&self, thread_id: String) -> oneshot::Receiver<()> {
        self.lock_routing().wait_for_closed(thread_id)
    }

    /// The handlers of the connection the ticket `dial` opens: its frames routed on its reader,
    /// its asks to their sessions, its drop and drain to the runner.
    fn connection_handlers(self: &Arc<Self>, dial: u64) -> CodexConnectionHandlers {
        CodexConnectionHandlers {
            events: Arc::new(ServiceConnectionEvents {
                service: Arc::downgrade(self),
                dial,
            }),
            responder: Some(Arc::new(CodexServiceAsks::new(Arc::downgrade(self)))
                as Arc<dyn CodexServerRequestResponder>),
            token_refresher: self.token_refresher(),
            raw_messages: Arc::clone(&self.dependencies.raw_messages),
        }
    }

    /// Starts a connection to the service's `process`: a redial of the process the reading is of
    /// keeps the reading whole, so no session hears its warnings again, and any other begins its
    /// reports and config warnings again.
    fn start_connection(&self, process: Option<ProcessRecord>) {
        self.lock_routing().start_connection(process);
    }

    /// What the service starts, connects and reports through.
    pub(crate) fn dependencies(&self) -> &CodexServiceDependencies {
        &self.dependencies
    }

    /// What the daemon last saw of the conversations people typed in a terminal on this service,
    /// and which of them a seat holds.
    pub(crate) fn terminal_conversations(&self) -> &Arc<CodexTerminalConversations> {
        &self.terminal_conversations
    }

    /// The service's executor relay, once its first account start made it.
    pub(crate) fn exec_relay(&self) -> Option<Arc<CodexExecRelay>> {
        self.exec_relay.get().cloned()
    }

    /// The service's executor relay, made by `make` at the first ask.
    pub(crate) fn exec_relay_or_insert_with(
        &self,
        make: impl FnOnce() -> Arc<CodexExecRelay>,
    ) -> Arc<CodexExecRelay> {
        Arc::clone(self.exec_relay.get_or_init(make))
    }

    fn is_routed_dial(&self, dial: u64) -> bool {
        self.routed_dial.load(Ordering::Acquire) == dial
    }

    fn lock_routing(&self) -> MutexGuard<'_, CodexServiceRouting> {
        lock(&self.routing)
    }

    pub(super) fn lock_threads(&self) -> MutexGuard<'_, CodexServiceThreads> {
        lock(&self.threads)
    }

    fn lock_live(&self) -> MutexGuard<'_, LiveService> {
        lock(&self.live)
    }

    fn lock_physical_socket(&self) -> MutexGuard<'_, Option<PathBuf>> {
        lock(&self.physical_socket)
    }

    fn lock_lasting_log_file(&self) -> MutexGuard<'_, Option<PathBuf>> {
        lock(&self.lasting_log_file)
    }

    fn lock_supervision(&self) -> MutexGuard<'_, Supervision> {
        lock(&self.supervision)
    }

    fn send(&self, event: SupervisorEvent) {
        self.send_input(RunnerInput::event(event));
    }

    fn send_input(&self, input: RunnerInput) {
        // The runner holds no sender, so it runs while the service lives.
        if self.inputs.send(input).is_err() {
            tracing::error!("a Codex service's runner ended while the service lives");
        }
    }

    async fn wait_for(&self, is_reached: impl Fn(&CodexServiceAvailability) -> bool) {
        let mut availability = self.availability.subscribe();
        // The sender lives in the service, which outlives this wait.
        let _reached = availability.wait_for(is_reached).await;
    }
}

#[cfg(test)]
mod tests;
