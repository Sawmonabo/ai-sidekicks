//! What a test's Codex services run on: their shared dependencies, a program a test names, a
//! service whose connection a test scripts, a service of the daemon's own kind published as up and
//! holding a connection on a `ScriptedService`, its frames and asks routed as a dialed one's are, a
//! former daemon's service kept in a home's record, and the stand-in Codex service a test program
//! runs as itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
#[cfg(test)]
use futures::{SinkExt as _, StreamExt as _};
#[cfg(test)]
use interprocess::local_socket::tokio::Listener;
#[cfg(test)]
use serde_json::Value;
#[cfg(test)]
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::control::ProcessExit;
#[cfg(test)]
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::caller_process::provider_services::ProviderServiceProcesses;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
#[cfg(test)]
use sidekicks_platforms::{
    CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, PinnedUnixDomainStream, StandInAnswer,
    StandInProgram, bind_socket_listener, write_stand_in_program,
};
use sidekicks_platforms::{ProgramStart, Spawner};
use sidekicks_provider::command::askpass::command_askpass_program_path;
use sidekicks_provider::command::channel::command_channel_root;
use sidekicks_provider::command::waiting_checks::SystemInputWaitReader;
use sidekicks_provider::command::wrapper::command_wrapper_program_path;
use sidekicks_provider::driver::child_records::DaemonChildRecords;
#[cfg(test)]
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::DriverPorts;
#[cfg(test)]
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
#[cfg(test)]
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
#[cfg(test)]
use sidekicks_provider::spawned_version::{
    SpawnedProviderVersionReading, parse_cli_version_report,
};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::data_folder::program_link_folder;
#[cfg(test)]
use tempfile::TempDir;
#[cfg(test)]
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(test)]
use tokio::sync::mpsc;
use tokio::sync::watch;
#[cfg(test)]
use tokio_tungstenite::WebSocketStream;
#[cfg(test)]
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::exec_relay::CodexExecRelayDependencies;
use crate::lifecycle::CODEX_SERVICE_STARTUP_TIMEOUT;
use crate::pricing::compose_codex_live_pricing;
#[cfg(test)]
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::home::{CodexServiceHome, PersonalHome};
#[cfg(test)]
use crate::service::process::{
    CodexProcessLaunch, LastingCodexService, start_lasting_codex_service,
};
#[cfg(test)]
use crate::service::record::{LastingServiceRecord, LastingServiceRecordFile};
#[cfg(test)]
use crate::service::registry::switching_home;
#[cfg(test)]
use crate::service::supervisor::CodexServiceSocket;
use crate::service::supervisor::drain::LastingServiceDrains;
use crate::service::supervisor::events::{CodexServiceEvents, CodexServiceRecoveryCause};
#[cfg(test)]
use crate::service::supervisor::own_record::PublishedRecordFile;
#[cfg(test)]
use crate::service::supervisor::start::compose_exec_relay;
#[cfg(test)]
use crate::service::supervisor::start::lasting_launch::read_physical_socket;
#[cfg(test)]
use crate::service::supervisor::transition::CodexServiceAvailability;
#[cfg(test)]
use crate::service::supervisor::transition::event::SupervisorEvent;
#[cfg(test)]
use crate::service::supervisor::transition::state::SupervisorState;
use crate::service::supervisor::{CodexProgramResolver, CodexService, CodexServiceDependencies};
use crate::service::switching::CodexSwitchingAccount;
use crate::session::conversation_release::CodexConversationRelease;
use crate::session::errors::CodexError;
use crate::shells::CodexShellKind;
use crate::telemetry::exports::CodexExports;
#[cfg(test)]
use crate::transport::connection::CodexAppServerConnection;
#[cfg(test)]
use crate::transport::connection::scripted_service::{
    SCRIPTED_MESSAGE_LIMIT, ScriptedService, connect_scripted_service,
};

mod answers;
mod stand_in;

#[cfg(test)]
pub(crate) use self::answers::listed_daemon_hook_rows;
pub(crate) use self::answers::{StandInReplies, answer_as_codex_service};
#[cfg(test)]
pub(crate) use self::stand_in::{
    APP_SERVER_STAND_IN, CODEX_HOME_NAME, CONVERSATION_WRITERS_NAME, HANG_UP_GRACE_NAME,
    LAUNCH_ARGUMENTS_FILE, ProgramPerHome, SAVED_LOGIN_NAME, STOP_IGNORED_NAME, StandInLaunch,
    StandInLaunches, WRITER_LET_GO_NAME, read_tree,
};
pub use self::stand_in::{
    CodexServiceScript, CodexServiceStandIn, CodexServicesBeside, RESUMED_TURN_NAME,
    StandInConnection, serve_as_codex_service_stand_in, stand_in_codex_service,
    write_codex_service_script,
};

/// Whether the test services' daemon runs the hook mode a hook command starts: the tests' program
/// runs none, so a terminal service starts, and is answered, with no hooks.
pub(super) const TEST_DISPATCHES_HOOK_MODE: bool = false;

/// The kind of shell the test services' hooks are quoted for.
pub(super) const TEST_SESSION_SHELL_KIND: CodexShellKind = CodexShellKind::Sh;

/// The scripted connection's ticket, which routes its frames.
#[cfg(test)]
const SCRIPTED_DIAL: u64 = 1;

/// A service on a scripted connection, the folder its home names, and the script.
#[cfg(test)]
pub(crate) struct ScriptedCodexService {
    /// The service.
    pub(crate) service: Arc<CodexService>,
    /// What its connection sent, and what the service sends it.
    pub(crate) script: ScriptedService,
    /// What the service runs on, the conversations its sessions moved off among them.
    pub(crate) dependencies: Arc<CodexServiceDependencies>,
    _folder: TempDir,
}

/// The program a test names, run as the Codex build with `environment` its whole environment.
pub(crate) struct TestCodexProgram {
    /// The program.
    pub(crate) program: PathBuf,
    /// Its environment.
    pub(crate) environment: Vec<(String, String)>,
}

/// A program a scripted service never runs, so a start on its dependencies fails at the resolve;
/// it counts the starts that reached it.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct UnstartedProgram {
    /// The starts that reached the resolve.
    pub(crate) starts: AtomicUsize,
}

// A program whose resolve never answers, so a start on it stays starting.
#[cfg(test)]
struct WaitingProgram;

/// Events no test reads: a service that never ends or recovers, or one whose test reads what it
/// does elsewhere.
pub(crate) struct UnheardEvents;

/// Tells a test how each service process ended, and each time a service is back after a crash.
#[cfg(test)]
pub(crate) struct ExitsHeard {
    exits: mpsc::UnboundedSender<Option<ProcessExit>>,
    recoveries: mpsc::UnboundedSender<()>,
}

#[cfg(test)]
impl ScriptedCodexService {
    /// Installs the service's command relay with the session's environments already added.
    pub(crate) fn add_session_environments(&self, session_id: SessionId) {
        self.service
            .exec_relay_or_insert_with(|| compose_exec_relay(&self.service))
            .record_test_environments(session_id);
    }

    /// Publishes the service reconnecting, its connection set aside until [`Self::publish_up`]
    /// hands it back.
    pub(crate) fn publish_reconnecting(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.publish_disconnected(CodexServiceAvailability::Reconnecting)
    }

    /// Publishes the service down after a crash loop, its connection set aside as the reconnect
    /// sets it aside.
    pub(crate) fn publish_crash_loop(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.publish_disconnected(CodexServiceAvailability::CrashLoop(None))
    }

    /// Publishes the service stopped, as a service another took its home over from ends, its
    /// connection set aside.
    pub(crate) fn publish_stopped(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.publish_disconnected(CodexServiceAvailability::Stopped)
    }

    /// Publishes the service shut down with the daemon, its connection set aside.
    pub(crate) fn publish_shut_down(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.publish_disconnected(CodexServiceAvailability::ShutDown)
    }

    /// Sets the service's connection aside while it still reads up, as a drop leaves it until the
    /// away state is published.
    pub(crate) fn take_connection(&self) -> Option<Arc<CodexAppServerConnection>> {
        self.service.lock_live().connection.take()
    }

    // Publishes the service as `availability`, one it is not up in, its connection set aside so
    // the script stays open.
    fn publish_disconnected(
        &self,
        availability: CodexServiceAvailability,
    ) -> Option<Arc<CodexAppServerConnection>> {
        let connection = self.take_connection();
        self.service.publish_availability(availability);
        connection
    }

    /// Records `raw` as the version the running service reported at its connect.
    pub(crate) fn report_version(&self, raw: &str) {
        self.service.lock_live().version = Some(SpawnedProviderVersionReading {
            resolved_executable_path: PathBuf::from("/opt/codex/bin/codex"),
            report: parse_cli_version_report(&DESCRIPTOR, Some(raw)),
        });
    }

    /// Records `process_id` as the process the daemon started for the service, its spawn
    /// sequence drawn now as a pin draws it.
    pub(crate) fn report_process(&self, process_id: u32) {
        self.service.lock_live().process = Some(ProviderProcessIdentity {
            process_id,
            spawn_sequence: self.dependencies.processes.mint_spawn_sequence(),
        });
    }

    /// The next request the service's connection sent, which must be `method`.
    pub(crate) async fn next_request(&mut self, method: &str) -> Value {
        let request = self.script.next_sent().await;
        assert_eq!(request["method"], method, "{request}");
        request
    }

    /// Moves the service's supervisor to up on the scripted connection, as a start the daemon
    /// made leaves it, so the silence watch and a crash's restart run on it.
    pub(crate) fn mark_started(&self) {
        let mut supervision = self.service.lock_supervision();
        let kind = supervision.kind();
        supervision.transition(SupervisorEvent::Start);
        supervision.transition(SupervisorEvent::Started {
            launch: SCRIPTED_DIAL,
            at: std::time::Instant::now(),
            kind,
        });
        let SupervisorState::Up { dial, launch, .. } = supervision.state() else {
            panic!("the started service is up");
        };
        assert_eq!(
            *dial, SCRIPTED_DIAL,
            "the scripted connection is the one up"
        );
        let ticket = *launch;
        drop(supervision);
        self.service.remember_settings(ticket, &Default::default());
    }

    /// Publishes the service up again on `connection`.
    pub(crate) fn publish_up(&self, connection: Option<Arc<CodexAppServerConnection>>) {
        self.service.lock_live().connection = connection;
        self.service
            .publish_availability(CodexServiceAvailability::Up);
    }

    /// Publishes the service up again on `connection` once its supervisor reads it starting, as a
    /// new process would come up under a start that never answers.
    pub(crate) async fn publish_up_once_starting(
        &self,
        connection: Option<Arc<CodexAppServerConnection>>,
    ) {
        self.service
            .wait_for(|availability| matches!(availability, CodexServiceAvailability::Starting))
            .await;
        self.publish_up(connection);
    }
}

/// The dependencies a test's services share: their data and logs under `folder`, the build
/// `program` resolves, `events` told what happens to them and `child_records` recording the
/// daemon's own children. Must be called within a runtime.
pub(crate) fn test_codex_service_dependencies(
    folder: &Path,
    program: Arc<dyn CodexProgramResolver>,
    events: Arc<dyn CodexServiceEvents>,
    child_records: Arc<dyn DaemonChildRecords>,
) -> Arc<CodexServiceDependencies> {
    // The daemon makes both before any service starts.
    for made in ["data", "logs"] {
        std::fs::create_dir_all(folder.join(made)).expect("a service folder is made");
    }
    let spawner = Spawner::new(tokio::runtime::Handle::current()).expect("the spawner starts");
    let link_folder = program_link_folder(&folder.join("data"));
    let exec_relay = Arc::new(CodexExecRelayDependencies {
        shells: Arc::new(crate::shells::CodexShellLookup::new(
            sidekicks_platforms::LoginEnvironment::fixed([]),
        )),
        lead_routes: Arc::new(|_, _| None),
        spawner: spawner.clone(),
        command_channel_root: command_channel_root(&folder.join("data")),
        caller_processes: Arc::new(
            ProcessTableReader::for_this_program().expect("this program's reader builds"),
        ),
        input_waits: Arc::new(SystemInputWaitReader {
            spawner: spawner.clone(),
        }),
        command_output: Arc::new(PortRegistration::new("running commands")),
        command_capture: Arc::new(PortRegistration::new("command capture")),
        edit_checkpoint: Arc::new(PortRegistration::new("edit checkpoint")),
        wrapper_program: command_wrapper_program_path(&link_folder),
        askpass_program: command_askpass_program_path(&link_folder),
        tasks: TaskTracker::new(),
    });
    let provider_accounts = Arc::new(PortRegistration::new("provider accounts"));
    let pool = Arc::new(
        sidekicks_store::database::connection::read_pool::DatabaseReadPool::new(
            folder.join("daemon.db"),
            1,
        ),
    );
    let limits = crate::calibration::CodexCompactionLimits::new(
        Arc::clone(&pool),
        Arc::new(PortRegistration::new("database writer")),
        TaskTracker::new(),
    );
    let session_packs = Arc::new(PortRegistration::new("session packs"));
    sidekicks_provider::driver::test_registry::register_test_pack(
        &session_packs,
        sidekicks_provider::driver::session_pack::SkillPack::default(),
    );
    Arc::new(CodexServiceDependencies {
        reviewer_denials: Arc::new(PortRegistration::new("reviewer denial")),
        pool,
        command_search: Arc::new(
            sidekicks_provider::command_search::ProviderCommandSearch::new(
                spawner.clone(),
                folder.join("data"),
            ),
        ),
        guest: None,
        reserved_names: Arc::new(
            sidekicks_provider::spawn_environment::ReservedEnvironmentNames::of_providers(&[
                &crate::DESCRIPTOR,
            ]),
        ),
        agent_hooks: Arc::new(PortRegistration::new("saved agent hooks")),
        session_packs,
        price_list: Arc::new(PortRegistration::new("price list")),
        model_windows: Arc::new(crate::model_windows::CodexModelWindowCache::new(Arc::new(
            limits,
        ))),
        spawner,
        provider_services: Arc::new(ProviderServiceProcesses::default()),
        processes: Arc::new(ProviderProcessRegistry::default()),
        child_records,
        program,
        data_folder: folder.join("data"),
        logs_folder: folder.join("logs"),
        personal_home: PersonalHome::Selected(folder.join("personal")),
        additional_config_overrides: Vec::new(),
        startup_timeout: CODEX_SERVICE_STARTUP_TIMEOUT,
        dispatches_hook_mode: TEST_DISPATCHES_HOOK_MODE,
        session_shell_kind: Arc::new(|| TEST_SESSION_SHELL_KIND),
        events,
        release: Arc::new(CodexConversationRelease::default()),
        drains: LastingServiceDrains::default(),
        tasks: TaskTracker::new(),
        exec_relay,
        switching: Arc::new(CodexSwitchingAccount::new(Arc::clone(&provider_accounts))),
        provider_accounts,
        account_registry: Arc::new(PortRegistration::new("provider account registry")),
        account_home_lock: Arc::new(PortRegistration::new("account home lock")),
        private_mcp_servers: Arc::new(PortRegistration::new("private MCP servers")),
        telemetry_target: Arc::new(PortRegistration::new("telemetry target")),
        exports: Arc::new(CodexExports::new(
            Arc::new(Scheduler::start(
                Arc::new(TestWallClock::default()),
                None,
                watch::channel(0).1,
            )),
            &DriverPorts::new(),
            compose_codex_live_pricing(&DriverPorts::new()),
            TaskTracker::new(),
        )),
        raw_messages: Arc::new(PortRegistration::new("raw provider messages")),
    })
}

/// Starts a service on an account's home whose connection the test scripts. Must be called within
/// a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_codex_service() -> ScriptedCodexService {
    start_scripted_account_service_reporting_to(Arc::new(UnheardEvents))
}

/// Starts a service on an account's home whose connection the test scripts, telling `events` what
/// happens to it. Must be called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_account_service_reporting_to(
    events: Arc<dyn CodexServiceEvents>,
) -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::Account(test_provider_account_id()),
        CodexServiceKind::Account,
        Arc::new(UnstartedProgram::default()),
        events,
    )
}

/// Starts a service on `provider_account_id`'s home whose connection the test scripts. Must be
/// called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_account_service_for(
    provider_account_id: ProviderAccountId,
) -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::Account(provider_account_id),
        CodexServiceKind::Account,
        Arc::new(UnstartedProgram::default()),
        Arc::new(UnheardEvents),
    )
}

/// Starts the key service on the home of `provider_account_id`, an account signed in with a pasted
/// API key, whose connection the test scripts. Must be called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_api_key_service_for(
    provider_account_id: ProviderAccountId,
) -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::ApiKeyAccount(provider_account_id),
        CodexServiceKind::Account,
        Arc::new(UnstartedProgram::default()),
        Arc::new(UnheardEvents),
    )
}

/// Starts a service on an account's home whose connection the test scripts and whose own start,
/// once its supervisor begins one, never answers, so the test publishes the new process up. Must
/// be called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_codex_service_whose_start_waits() -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::Account(test_provider_account_id()),
        CodexServiceKind::Account,
        Arc::new(WaitingProgram),
        Arc::new(UnheardEvents),
    )
}

/// Starts a scripted terminal service on the person's own folder within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_terminal_service() -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::PersonalFolder,
        CodexServiceKind::Terminal,
        Arc::new(UnstartedProgram::default()),
        Arc::new(UnheardEvents),
    )
}

/// Joins a service on the named account or, without an account, the person's terminal folder.
/// The test scripts its connection. Must be called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_joined_service(
    account: Option<ProviderAccountId>,
) -> ScriptedCodexService {
    start_scripted_codex_service_on(
        account.map_or(CodexHomeKind::PersonalFolder, CodexHomeKind::Account),
        CodexServiceKind::Joined,
        Arc::new(UnstartedProgram::default()),
        Arc::new(UnheardEvents),
    )
}

/// Starts the switching service, on the switching home under its data folder, whose connection
/// the test scripts. Must be called within a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_switching_service() -> ScriptedCodexService {
    start_scripted_codex_service_on(
        CodexHomeKind::Switching,
        CodexServiceKind::Account,
        Arc::new(UnstartedProgram::default()),
        Arc::new(UnheardEvents),
    )
}

/// Starts a service on an account's home, `home` under `folder`, whose connection the test
/// scripts, its start and a second one's beside it running `program`. Must be called in a runtime.
#[cfg(test)]
pub(crate) fn start_scripted_account_service_in(
    folder: TempDir,
    program: Arc<dyn CodexProgramResolver>,
) -> ScriptedCodexService {
    start_scripted_codex_service_in(
        folder,
        CodexHomeKind::Account(test_provider_account_id()),
        CodexServiceKind::Account,
        program,
        Arc::new(UnheardEvents),
    )
}

// A service of `kind` on a home of `home_kind` whose connection the test scripts, a start of its
// own running `program`, telling `events` what happens to it.
#[cfg(test)]
fn start_scripted_codex_service_on(
    home_kind: CodexHomeKind,
    kind: CodexServiceKind,
    program: Arc<dyn CodexProgramResolver>,
    events: Arc<dyn CodexServiceEvents>,
) -> ScriptedCodexService {
    start_scripted_codex_service_in(
        tempfile::tempdir().expect("a scratch folder is made"),
        home_kind,
        kind,
        program,
        events,
    )
}

// A service as `start_scripted_codex_service_on` makes it, under `folder`.
#[cfg(test)]
fn start_scripted_codex_service_in(
    folder: TempDir,
    home_kind: CodexHomeKind,
    kind: CodexServiceKind,
    program: Arc<dyn CodexProgramResolver>,
    events: Arc<dyn CodexServiceEvents>,
) -> ScriptedCodexService {
    let mut dependencies = test_codex_service_dependencies(
        folder.path(),
        program,
        events,
        Arc::new(UnrecordedChildren),
    );
    let socket: PathBuf = folder.path().join("codex.sock");
    let codex_home = if home_kind == CodexHomeKind::Switching {
        switching_home(&dependencies.data_folder)
    } else {
        folder.path().join("home")
    };
    if home_kind == CodexHomeKind::PersonalFolder {
        std::fs::create_dir(&codex_home).expect("the scripted personal folder is made");
    }
    // The OneHome registry sends both account and personal reads to this service.
    if matches!(
        home_kind,
        CodexHomeKind::Account(_) | CodexHomeKind::PersonalFolder
    ) {
        Arc::get_mut(&mut dependencies)
            .expect("the scripted service has not shared its dependencies")
            .personal_home = PersonalHome::Selected(codex_home.clone());
    }
    let home = CodexServiceHome {
        codex_home,
        kind: home_kind,
    };
    let socket = CodexServiceSocket {
        path: socket.clone(),
        home_socket: socket,
    };
    let (service, script) = script_codex_service(home, socket, kind, dependencies);
    ScriptedCodexService {
        dependencies: Arc::clone(&service.dependencies),
        service,
        script,
        _folder: folder,
    }
}

/// Binds the account the fixture selected before its first connection.
#[cfg(test)]
pub(crate) fn bind_test_account(service: &CodexService) {
    let home = &service.home().codex_home;
    let folders = sidekicks_provider::driver::ProviderAccountFolders::existing(home, home)
        .expect("the test account's home is identified");
    service
        .bind_account_folders(Arc::new(folders), None)
        .expect("the test account is bound");
}

/// A service of `kind` on `home` and `socket`, published as up on a connection the test scripts,
/// with the script. Must be called within a runtime.
#[cfg(test)]
pub(crate) fn script_codex_service(
    home: CodexServiceHome,
    socket: CodexServiceSocket,
    kind: CodexServiceKind,
    dependencies: Arc<CodexServiceDependencies>,
) -> (Arc<CodexService>, ScriptedService) {
    let service = CodexService::new(home, socket, kind, dependencies, Vec::new());
    if service.home().provider_account_id().is_some() {
        let home = &service.home().codex_home;
        std::fs::create_dir_all(home).expect("the scripted service owns its account home");
        bind_test_account(&service);
    }
    let hooks = listed_daemon_hook_rows().collect::<Vec<_>>();
    service.hook_identities.seed(
        &serde_json::from_value(serde_json::json!({"data": [{"hooks": hooks}]}))
            .expect("the scripted hook listing reads"),
    );
    let (connection, script) = connect_scripted_service(
        SCRIPTED_MESSAGE_LIMIT,
        service.connection_handlers(SCRIPTED_DIAL),
    );
    service.routed_dial.store(SCRIPTED_DIAL, Ordering::Release);
    service.start_connection(None);
    service.lock_live().connection = Some(Arc::new(connection));
    service.publish_availability(CodexServiceAvailability::Up);
    (service, script)
}

#[cfg(test)]
impl CodexProgramResolver for UnstartedProgram {
    fn resolve<'call>(
        &'call self,
        _home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(DriverError::Internal(
                "a scripted service runs no program".into(),
            ))
        })
    }
}

#[cfg(test)]
impl CodexProgramResolver for WaitingProgram {
    fn resolve<'call>(
        &'call self,
        _home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        Box::pin(std::future::pending())
    }
}

impl CodexServiceEvents for UnheardEvents {
    fn process_exited(&self, _service: &Arc<CodexService>, _exit: Option<&ProcessExit>) {}

    fn recovered(&self, _service: &Arc<CodexService>, _cause: CodexServiceRecoveryCause) {}

    fn crash_loop(&self, _service: &Arc<CodexService>, _start_failure: Option<Arc<CodexError>>) {}

    fn start_failed(&self, _service: &Arc<CodexService>) {}

    fn rate_limits_observed(&self, _service: &Arc<CodexService>) {}

    fn planned_restart_requested(&self, _service: &Arc<CodexService>) {}

    fn restart_in_place_requested(&self, _service: &Arc<CodexService>) {}

    fn retired(&self, _service: &Arc<CodexService>) {}
}

#[cfg(test)]
impl ExitsHeard {
    /// The events, with the receivers of each exit and of each recovery.
    pub(crate) fn new() -> (
        Self,
        mpsc::UnboundedReceiver<Option<ProcessExit>>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let (exits, exits_heard) = mpsc::unbounded_channel();
        let (recoveries, recoveries_heard) = mpsc::unbounded_channel();
        (Self { exits, recoveries }, exits_heard, recoveries_heard)
    }
}

impl CodexProgramResolver for TestCodexProgram {
    fn resolve<'call>(
        &'call self,
        home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        let mut environment = self.environment.clone();
        if home.kind == crate::service::home::CodexHomeKind::CapabilityRead {
            environment.retain(|(name, _)| name != stand_in::CODEX_HOME_NAME);
            environment.push((
                stand_in::CODEX_HOME_NAME.to_owned(),
                home.codex_home.display().to_string(),
            ));
        }
        let resolved = ResolvedProviderExecutable {
            selection: None,
            guest: None,
            requested_command: "codex".to_owned(),
            resolved_executable_path: self.program.clone(),
            start: ProgramStart {
                program: self.program.clone(),
                leading_arguments: Vec::new(),
            },
            environment,
        };
        Box::pin(async move { Ok(resolved) })
    }
}

#[cfg(test)]
impl CodexServiceEvents for ExitsHeard {
    fn process_exited(&self, _service: &Arc<CodexService>, exit: Option<&ProcessExit>) {
        let _heard = self.exits.send(exit.cloned());
    }

    fn recovered(&self, _service: &Arc<CodexService>, _cause: CodexServiceRecoveryCause) {
        let _heard = self.recoveries.send(());
    }

    fn crash_loop(&self, _service: &Arc<CodexService>, _start_failure: Option<Arc<CodexError>>) {}

    fn start_failed(&self, _service: &Arc<CodexService>) {}

    fn rate_limits_observed(&self, _service: &Arc<CodexService>) {}

    fn planned_restart_requested(&self, _service: &Arc<CodexService>) {}

    fn restart_in_place_requested(&self, _service: &Arc<CodexService>) {}

    fn retired(&self, _service: &Arc<CodexService>) {}
}

/// Writes in `folder` a Codex command that prints nothing and exits 1 at every call, which the
/// search path finds as `codex`, and answers its path. Panics where it cannot be written.
#[cfg(test)]
pub(crate) fn write_failing_codex(folder: &Path) -> PathBuf {
    write_stand_in_program(
        folder,
        "codex",
        &StandInProgram {
            answers_by_argument: Vec::new(),
            otherwise: StandInAnswer {
                standard_output: String::new(),
                exit_code: 1,
                argument_record: None,
                ..StandInAnswer::default()
            },
            first_call_wait: None,
        },
    )
    .expect("the failing Codex command is written")
}

/// A listener at `socket`, or `None` where the system binds no local socket listener. Panics
/// where a bind the system offers fails.
#[cfg(test)]
pub(crate) fn bind_test_listener(socket: &Path) -> Option<Listener> {
    CAN_BIND_A_SOCKET_LISTENER
        .then(|| bind_socket_listener(socket).expect("the test's socket listens"))
}

/// Runs the existing stand-in on its own socket and records its process. The caller retains
/// the launch guard. The non-draining case also publishes this as the active process.
/// Returns None on platforms that cannot link and bind a local test socket.
#[cfg(test)]
pub(crate) async fn keep_former_service(
    service: &CodexService,
    folder: &Path,
    socket: &Path,
    is_draining: bool,
) -> Option<(LastingCodexService, CodexServiceScript)> {
    if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
        return None;
    }
    let script = write_codex_service_script(folder, APP_SERVER_STAND_IN, None);
    let kept = start_lasting_codex_service(
        &service.dependencies().spawner,
        CodexProcessLaunch {
            selection: None,
            personal: None,
            check: None,
            cancel: None,
            distribution: None,
            program: script.path().to_owned(),
            arguments: vec![
                "--listen".to_owned(),
                format!("unix://{}", socket.display()),
            ],
            environment: vec![
                (CODEX_HOME_NAME.to_owned(), folder.display().to_string()),
                (
                    stand_in::REQUEST_RECORD_NAME.to_owned(),
                    stand_in::request_record(folder, folder)
                        .display()
                        .to_string(),
                ),
            ],
            working_folder: folder.to_owned(),
        },
        None,
        &sidekicks_provider::service_log::RunningServiceLog::starting(folder.join("kept.log")),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("the kept service starts");
    let listener = tokio::time::timeout(
        service.dependencies().startup_timeout,
        PinnedUnixDomainStream::connect_when_listening(socket),
    )
    .await
    .expect("the stand-in listens in time")
    .expect("its socket connects")
    .expect("the stand-in holds its socket");
    drop(listener);
    let physical_socket = read_physical_socket(socket)
        .await
        .expect("the socket is named");
    std::fs::create_dir_all(&service.home().codex_home).expect("the home is made");
    let file = LastingServiceRecordFile::of_socket(
        &service.dependencies().data_folder,
        &service.home().codex_home,
        service.socket_path(),
    )
    .expect("the record file is named");
    file.lock()
        .expect("the record is locked")
        .write(&LastingServiceRecord {
            physical_socket: Some(physical_socket),
            personal_home_key: Some(sidekicks_provider::service_log::provider_home_key(
                &service.launch_personal_home(),
            )),
            is_draining,
            ..LastingServiceRecord::launched(
                kept.record().clone(),
                service.socket.home_socket.clone(),
                None,
            )
        })
        .expect("the record is written");
    if !is_draining {
        let _former = PublishedRecordFile::publish(service, file, kept.record()).hand_back();
    }
    Some((kept, script))
}

/// The next request the daemon sent on `socket`, its notifications skipped.
#[cfg(test)]
pub(crate) async fn next_socket_request<Stream>(socket: &mut WebSocketStream<Stream>) -> Value
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let message = socket
            .next()
            .await
            .expect("the daemon keeps the connection")
            .expect("the daemon's message reads");
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).expect("the daemon sends JSON");
        if request.get("id").is_some() {
            return request;
        }
    }
}

/// Sends `message` to the daemon on `socket`.
#[cfg(test)]
pub(crate) async fn send_on_socket<Stream>(socket: &mut WebSocketStream<Stream>, message: Value)
where
    Stream: AsyncRead + AsyncWrite + Unpin,
{
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .expect("the daemon reads");
}

// The environment a daemon's providers start in to take `codex_home` as the person's own Codex
// folder and `programs_folder`, alone on the search path, as where their `codex` is.
fn codex_folder_environment(codex_home: &Path, programs_folder: &Path) -> Vec<(String, String)> {
    DESCRIPTOR
        .credential_home_environment_names
        .iter()
        .map(|name| ((*name).to_owned(), codex_home.display().to_string()))
        .chain([("PATH".to_owned(), programs_folder.display().to_string())])
        .collect()
}
