use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::{FutureExt as _, SinkExt as _, StreamExt as _};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sidekicks_artifact::payload_store::ContentHash;
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint};
use sidekicks_client::transport::local_socket::connect_local_socket;
use sidekicks_contracts::daemon::config::{DaemonConfigUpdate, DaemonConfigUpdateRequest};
use sidekicks_contracts::daemon::data::DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME;
use sidekicks_contracts::daemon::lifecycle::DaemonRestart;
use sidekicks_contracts::daemon::service_status::{DaemonCannotStart, ServiceStatusFile};
use sidekicks_contracts::daemon::status::{DaemonProcessState, DaemonStatusRead};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::framing::frame::{Frame, FrameCodec, LaneId};
use sidekicks_contracts::jsonrpc::framing::incoming::IncomingLanes;
use sidekicks_contracts::jsonrpc::framing::{MAX_CHUNK_BYTES, MessageBody};
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::{
    CAN_BIND_A_SOCKET_LISTENER, CredentialStore, DaemonRunFolder, LeftoverSweep, SocketPathRefused,
    check_socket_path, create_missing_private_folders, pin_running_process, process_identity,
    replace_file_atomically, short_socket_folder,
};
use sidekicks_provider::account::credential_home::HomesSignOut;
use sidekicks_provider::driver::ProviderRegistration;
use sidekicks_provider::driver::contract::{MockProviderDriver, ProviderDriver};
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::{
    registry_of_first_providers, test_driver_services,
};
use sidekicks_provider::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWriteSettled,
};
use sidekicks_recovery::database_file::repair::DatabaseFileRepairFailure;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::items::{SecretItems, SecretItemsStart};
use sidekicks_store::credential_store::os::TestStoreAccess;
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::test_session_id;
use sidekicks_workspace::managed::service::managed_workspaces_folder;
use sidekicks_workspace::test_rows::insert_held_managed_mount;
use tempfile::TempDir;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;

use super::DaemonProcess;
use super::database::DatabaseFileOpenError;
use super::start::error::{DaemonStartError, DaemonStartFailure};
use super::stop::DaemonStopReason;
use crate::daemon::crash::monitor::{
    CRASH_MONITOR_MODE, crash_monitor_socket_path, run_crash_monitor,
};
use crate::daemon::process::start::options::{DaemonStartOptions, ProviderBaseEnvironment};
use crate::daemon::release_version::this_build_release_version;
use crate::daemon::service_log::open_service_log;
use crate::daemon::service_status::record_start_failure;
use crate::data_acts::erase::{DataErase, DataEraseDeps};
use crate::provider_table::PROVIDER_REGISTRATIONS;

mod crash_monitor;
mod diagnostic_recorders;
mod provider_accounts;
mod restart;
mod status_record;
mod stop_intent;
mod tool_servers;

// Forward the actual helper arguments through the test harness.
const MONITOR_SOCKET_VARIABLE: &str = "SIDEKICKS_TEST_CRASH_MONITOR_SOCKET";
const MONITOR_DATA_ID: &str = "SIDEKICKS_TEST_CRASH_MONITOR_DATA_ID";
const MONITOR_FOLDER_ID: &str = "SIDEKICKS_TEST_CRASH_MONITOR_FOLDER_ID";

// The longest a started daemon's test waits for the erase to end the process.
const ERASE_WAIT: Duration = Duration::from_secs(30);

// The longest a test waits for an asked stop to reach the process and for the stop to run: the
// caller's wait for the service to exit.
const STOP_WAIT: Duration = Duration::from_secs(10);

// The longest a test waits for a start, or for the watch to reach its crash monitor, whose start
// the daemon's does not wait for: short of the test runner's two-minute end of a hung test.
const MONITOR_WAIT: Duration = Duration::from_secs(60);

// The daemon's own table cut to the Codex driver, which a test's stand-in service answers, so no
// other provider the machine has is started, and none reads its registry through the network.
static CODEX_REGISTRATION: LazyLock<[ProviderRegistration; 1]> = LazyLock::new(|| {
    let codex = PROVIDER_REGISTRATIONS
        .iter()
        .find(|registration| registration.descriptor.id == sidekicks_provider_codex::DESCRIPTOR.id)
        .expect("the table holds Codex");
    [ProviderRegistration {
        guest_steps: codex.guest_steps,
        descriptor: codex.descriptor,
        build: codex.build,
        helper_mode_account_legs: codex.helper_mode_account_legs,
        rule_files: codex.rule_files,
        agent_command: codex.agent_command,
        recorded_services: codex.recorded_services,
    }]
});

// The longest a test waits for the watch to spawn a monitor, which it does at once.
const SPAWN_WAIT: Duration = Duration::from_secs(5);

// A temporary home the daemon starts on, its run folder at `run_folder_path`, beside the data
// folder as a runtime folder sits, the script that runs the stand-in monitor, and the providers it
// registers with the environment they start in: none by default, so no provider the machine has
// is started.
struct TestHome {
    home: TempDir,
    run_folder: DaemonRunFolder,
    daemon_program: PathBuf,
    provider_registrations: &'static [ProviderRegistration],
    provider_environment: Arc<[(String, String)]>,
}

// The crash monitor the daemon starts in these tests: this test binary, run through a script as
// the daemon's own program, serving the socket the mode's argument names; the script fails every
// other mode, the search index's build among them. Run only that way.
#[test]
#[ignore = "the started daemon's crash monitor, run through its script"]
fn crash_monitor_stand_in() -> std::process::ExitCode {
    let Some(socket_path) = std::env::var_os(MONITOR_SOCKET_VARIABLE) else {
        return std::process::ExitCode::SUCCESS;
    };
    run_crash_monitor(&[
        socket_path,
        std::env::var_os(MONITOR_DATA_ID).expect("the fixture data identity is passed"),
        std::env::var_os(MONITOR_FOLDER_ID).expect("the socket folder identity is passed"),
    ])
}

impl TestHome {
    fn new() -> Self {
        let home = short_socket_folder().expect("a home with room for account sockets");
        let run_folder_path = home.path().join("run");
        Self::with_run_folder(home, run_folder_path)
    }

    fn run_folder(folder_path: PathBuf) -> DaemonRunFolder {
        DaemonRunFolder {
            socket_path: folder_path.join("daemon.sock"),
            token_path: folder_path.join(DaemonRunFolder::TOKEN_FILE_NAME),
            status_path: folder_path.join(DaemonRunFolder::STATUS_FILE_NAME),
            folder_path,
        }
    }

    fn with_run_folder(home: TempDir, run_folder_path: PathBuf) -> Self {
        let test_path = module_path!()
            .split_once("::")
            .map(|(_crate, path)| path)
            .expect("the module path names its crate");
        let program = std::env::current_exe().expect("the test program names itself");
        let daemon_program = home.path().join("daemon-program");
        write_daemon_program(
            &daemon_program,
            &format!(
                "{MONITOR_SOCKET_VARIABLE}=\"$2\" {MONITOR_DATA_ID}=\"$3\" \
                 {MONITOR_FOLDER_ID}=\"$4\" exec '{}' --exact \
                 {test_path}::crash_monitor_stand_in --include-ignored >/dev/null",
                program.display()
            ),
        );
        Self {
            home,
            run_folder: Self::run_folder(run_folder_path),
            daemon_program,
            provider_registrations: &[],
            provider_environment: Arc::from([]),
        }
    }

    // This home with a crash monitor that runs and never answers.
    fn with_unanswering_crash_monitor(self) -> Self {
        write_daemon_program(&self.daemon_program, "exec sleep 600");
        self
    }

    // This home with the Codex driver alone, started in `environment`, where a stand-in serves it.
    fn with_codex_in(self, environment: Vec<(String, String)>) -> Self {
        Self {
            provider_registrations: &*CODEX_REGISTRATION,
            provider_environment: environment.into(),
            ..self
        }
    }

    // This home with its daemon building `registrations` in place of none.
    fn with_provider_registrations(self, registrations: &'static [ProviderRegistration]) -> Self {
        Self {
            provider_registrations: registrations,
            ..self
        }
    }

    fn data_folder(&self) -> PathBuf {
        data_folder(self.home.path())
    }

    // Starts the daemon on this home, its providers in its providers' environment, its stop
    // `stop`.
    async fn start(&self, stop: CancellationToken) -> Result<DaemonProcess, DaemonStartFailure> {
        let data_folder = self.data_folder();
        create_missing_private_folders(&data_folder).expect("the data folder is made");
        // Boxed, since the start's future is past clippy's bound on one held on the stack.
        Box::pin(DaemonProcess::start(DaemonStartOptions {
            home_folder: self.home.path().to_path_buf(),
            data_folder_lock: DataFolderLock::take(&data_folder).expect("the data folder is free"),
            run_folder: self.run_folder.clone(),
            daemon_program: self.daemon_program.clone(),
            process_identity: process_identity(std::process::id())
                .expect("this process reads")
                .expect("this process runs"),
            version: this_build_release_version(),
            caller_process_reader: Arc::new(
                ProcessTableReader::for_this_program().expect("the caller reader is built"),
            ),
            stop,
            base_environment: ProviderBaseEnvironment::Given(Arc::clone(
                &self.provider_environment,
            )),
            credential_store: TestStoreAccess::new(CredentialStore::in_memory()) as _,
            runs_while_logged_out: false,
            is_isolated: false,
            service_log_files: open_service_log(&data_folder, io::sink()).files(),
            provider_registrations: self.provider_registrations,
            taken_in_orphans: None,
        }))
        .await
    }
}

// A start whose crash monitor runs and never answers is ready all the same, and its stop ends
// that still-starting monitor and fails nothing. Killed by a start that waits for the monitor's
// first connect, which fails at a bound or never returns, and by an end that never ends the
// watch.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_whose_crash_monitor_never_answers_is_ready_and_its_stop_ends_it() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new().with_unanswering_crash_monitor();

    let process = tokio::time::timeout(MONITOR_WAIT, home.start(CancellationToken::new()))
        .await
        .expect("the start does not wait for its crash monitor")
        .expect("the daemon starts");
    let mut progress = process
        .crash_monitor
        .as_ref()
        .expect("the start keeps its crash monitor")
        .progress();
    let starting_id = tokio::time::timeout(
        SPAWN_WAIT,
        progress.wait_for(|progress| progress.newest_child_id.is_some()),
    )
    .await
    .expect("the watch starts a monitor")
    .expect("the watch runs")
    .newest_child_id
    .expect("the monitor runs");
    let starting = pin_running_process(starting_id)
        .expect("the monitor reads")
        .expect("the monitor runs");

    tokio::time::timeout(STOP_WAIT, process.stop(DaemonStopReason::Stop))
        .await
        .expect("the stop ends")
        .expect("the stop fails nothing");
    tokio::time::timeout(Duration::from_secs(1), starting.wait_for_end())
        .await
        .expect("the stop ended the starting monitor")
        .expect("the wait for its end reads");
}

// An erase over a started daemon runs the stop's two steps on the task that owns the process: the
// socket and the crash monitor's socket are gone and service data is deleted once the erase ends
// the process, and the stop that follows finds nothing left and fails nothing. Killed by an erase
// step that never reaches the process, by a step that does not close what it names, and by a
// stop that closes a part the erase already closed again.
#[tokio::test(flavor = "multi_thread")]
async fn an_erase_over_a_started_daemon_closes_it_and_the_stop_after_fails_nothing() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let mut process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    let monitor_socket = wait_for_crash_monitor(&process).await;
    assert!(home.run_folder.socket_path.exists() && monitor_socket.exists());
    let end_process = process.accept_stop();
    let erase = Arc::new(DataErase::new(DataEraseDeps {
        jobs: Default::default(),
        spawner: process.spawner.clone(),
        data_folder: process
            .data_folder_lock
            .as_ref()
            .expect("the daemon holds its folder")
            .root()
            .clone(),
        secret_items: SecretItems::new(SecretItemsStart {
            data_folder: process
                .data_folder_lock
                .as_ref()
                .expect("the daemon holds its folder")
                .downgrade(),
            runs_while_logged_out: false,
            access: TestStoreAccess::new(CredentialStore::in_memory()) as _,
            call_timeout: Duration::from_secs(5),
        })
        .expect("the system gives random bytes"),
        providers: Arc::new(ProviderRegistry::register_from(
            &[],
            &test_driver_services(),
        )),
        stop_work: process.stop_work_step(),
        revoke_hosted_account: Arc::new(|| Box::pin(async {})),
        sign_out_accounts: Arc::new(|| {
            async {
                Ok(HomesSignOut {
                    failures: Vec::new(),
                    has_unnamed_home: false,
                })
            }
            .boxed()
        }),
        end_sign_ins: Arc::new(|| {
            async { Some(Box::new(|| {}) as Box<dyn FnOnce() + Send>) }.boxed()
        }),
        close_data_folder: process.close_data_folder_step(),
        end_process: Arc::new(move || end_process(DaemonStopReason::Erase)),
    }));

    erase.begin().await.expect("the erase starts");
    let reason = tokio::time::timeout(ERASE_WAIT, process.wait_for_stop())
        .await
        .expect("the erase ends the process");

    assert_eq!(reason, DaemonStopReason::Erase);
    assert!(!home.run_folder.socket_path.exists(), "the socket is gone");
    assert!(
        !monitor_socket.exists(),
        "the crash monitor's socket is gone"
    );
    assert!(!home.data_folder().join(DAEMON_DATABASE_FILE_NAME).exists());
    assert!(
        home.data_folder()
            .join(DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME)
            .is_file()
    );
    DataFolderLock::take(&home.data_folder()).expect("the erase released the data folder");
    assert!(!home.run_folder.status_path.exists());
    // A new start can take the released lock and publish its own failure before the old stop ends.
    let aside_folder = home.data_folder().join("damaged-copy");
    record_start_failure(
        &home.run_folder,
        &DaemonStartError::DatabaseFile(DatabaseFileOpenError::SavedSessionsUnrepaired {
            aside_folder: aside_folder.clone(),
            failure: DatabaseFileRepairFailure::Flush(io::Error::other("the flush failed")),
        }),
    )
    .await;
    process
        .stop(reason)
        .await
        .expect("the stop after the erase fails nothing");
    let status = std::fs::read(&home.run_folder.status_path).expect("the status record remains");
    assert_eq!(
        serde_json::from_slice::<ServiceStatusFile>(&status).expect("the status record parses"),
        ServiceStatusFile::CannotStart(DaemonCannotStart::SavedSessionsUnrepaired {
            aside_folder: FilesystemPath::new(aside_folder.to_string_lossy().into_owned())
                .expect("the copy's folder is a valid filesystem path"),
        })
    );
}

// A run folder whose longest socket path is one byte past the system's bound fails the start
// before any step: no folder is made and no monitor started. One byte shorter starts, and its
// stop leaves neither socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_folder_too_long_for_its_sockets_fails_the_start_before_any_step() {
    let Err(SocketPathRefused::TooLong { limit, .. }) =
        check_socket_path(&PathBuf::from("/".repeat(4096)))
    else {
        panic!("a path of 4096 bytes is past every system's bound");
    };
    let run = TestHome::run_folder(PathBuf::new());
    let longest_name = [
        run.socket_path.clone(),
        crash_monitor_socket_path(&run.folder_path, 0),
    ]
    .into_iter()
    .chain(run.askpass_socket_path())
    .map(|path| path.as_os_str().len())
    .max()
    .expect("the daemon and monitor both have sockets");
    let home = tempfile::tempdir().expect("a temporary home");
    // The folder, a separator and the longest name come to one byte past the bound.
    let padding = (limit - longest_name)
        .checked_sub(home.path().as_os_str().len() + 1)
        .expect("the temporary home is short enough to pad");
    let too_long = home.path().join("r".repeat(padding));
    let fits = home.path().join("r".repeat(padding - 1));
    let refused = TestHome::with_run_folder(home, too_long.clone());

    let failure = refused
        .start(CancellationToken::new())
        .await
        .err()
        .expect("the start fails");

    assert!(
        matches!(
            failure.failures.original(),
            DaemonStartError::SocketPathRefused {
                source: SocketPathRefused::TooLong { .. },
                ..
            }
        ),
        "{:?}",
        failure.failures
    );
    assert!(!too_long.exists(), "no run folder is made");
    // The start one byte shorter binds the socket.
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }

    let started = TestHome::with_run_folder(refused.home, fits);
    let process = started
        .start(CancellationToken::new())
        .await
        .expect("a run folder one byte shorter starts");
    let monitor_socket = wait_for_crash_monitor(&process).await;
    assert!(monitor_socket.exists());
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");
    assert!(!started.run_folder.socket_path.exists());
    assert!(!monitor_socket.exists());
}

// A stop asked for before the daemon is ready fails the start as stopped, and the socket it may
// have bound is gone. Killed by both of the start's stop checks removed; the one before the ready
// line alone is not, since the check after the capture answers first.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_before_ready_fails_the_start_as_stopped_and_leaves_no_socket() {
    let home = TestHome::new();
    let stop = CancellationToken::new();
    stop.cancel();

    let failure = home.start(stop).await.err().expect("the start fails");

    assert!(
        matches!(failure.failures.original(), DaemonStartError::Stopped(_)),
        "{:?}",
        failure.failures
    );
    assert!(!home.run_folder.socket_path.exists());
    if home.run_folder.folder_path.exists() {
        let mut entries =
            std::fs::read_dir(&home.run_folder.folder_path).expect("the run folder lists");
        assert!(!entries.any(|entry| entry.expect("a run entry").path().is_dir()));
    }
}

// The started daemon registers its tool servers' client as the `/` list's prompt reader, and its
// stop stops that client, the stopping mark set before any connection closes, while the database
// still takes writes. Killed by the prompt reader left unregistered, by the client's stop left
// out of the daemon's stop, and by the client's stop moved past the data folder's close.
#[tokio::test(flavor = "multi_thread")]
async fn the_started_client_reads_prompts_and_stops_before_the_database_closes() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    assert!(
        process
            .providers
            .as_ref()
            .expect("the start keeps the providers")
            .ports
            .server_prompts
            .port()
            .is_some(),
        "the tool servers' client reads the `/` list's prompts"
    );
    let server_name: McpServerName =
        FreeFormText::new("tracker".to_owned()).expect("a short server name");
    let probe = process
        .mcp_client
        .as_ref()
        .expect("the start keeps the tool servers' client")
        .probe_standing_connection(test_session_id(), &server_name);
    let writer = Arc::clone(
        &process
            .database
            .as_ref()
            .expect("the start keeps the database")
            .writer,
    );
    let held = probe.hold();

    let (stopped, ()) = tokio::join!(Box::pin(process.stop(DaemonStopReason::Stop)), async {
        tokio::time::timeout(STOP_WAIT, probe.closed())
            .await
            .expect("the stop closes the tool servers' connections");
        assert!(probe.is_stopping(), "the stopping mark is set by then");
        writer
            .write(Vec::new())
            .await
            .expect("the database still takes a write");
        drop(held);
    });
    stopped.expect("the stop fails nothing");
}

// The started daemon hands the drivers' file-tool port the chats' file versions: a chat's edit
// opened and settled through the port lands one version holding the disk's bytes, its line ends
// as written rather than as the claim spells them. Killed by the port left unregistered, or
// registered over any other intake.
#[tokio::test(flavor = "multi_thread")]
async fn the_started_daemon_takes_file_tool_writes_into_the_chats_versions() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    let database = Connection::open(
        &process
            .database
            .as_ref()
            .expect("the start keeps the database")
            .database_path,
    )
    .expect("the test opens the database");
    database
        .busy_timeout(Duration::from_secs(10))
        .expect("the test waits out the daemon's writes");
    let session_id = test_session_id();
    insert_session_row(&database, session_id.text().as_str(), None, None);
    let workspace = managed_workspaces_folder(home.home.path()).join(session_id.to_string());
    std::fs::create_dir_all(&workspace).expect("the test makes the chat's folder");
    insert_held_managed_mount(
        &database,
        &mint_uuid_v7().to_string(),
        &workspace,
        session_id.text().as_str(),
    );
    let intake = process
        .providers
        .as_ref()
        .expect("the start keeps the providers")
        .ports
        .file_tool_writes
        .port()
        .map(Arc::clone)
        .expect("the start registers the file-tool intake");
    let path = workspace.join("notes.md");
    let disk = b"alpha\r\nbeta\r\n";

    intake
        .open_file_tool_write(FileToolWriteOpened {
            session_id,
            call_id: "edit".to_owned(),
            path: path.clone(),
        })
        .await
        .expect("the call opens");
    std::fs::write(&path, disk).expect("the tool writes the file");
    intake
        .settle_file_tool_write(
            FileToolWriteSettled {
                session_id,
                call_id: "edit".to_owned(),
                path,
                outcome: FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(
                    "alpha\nbeta\n".to_owned(),
                )),
            },
            None,
        )
        .await
        .expect("the call settles");

    let stored: Vec<String> = database
        .prepare(
            "SELECT content_hash FROM artifact_manifests \
             WHERE session_id = ?1 AND workspace_path = 'notes.md'",
        )
        .and_then(|mut statement| {
            statement
                .query_map([session_id.text().as_str()], |row| row.get(0))?
                .collect()
        })
        .expect("the test reads the versions");
    assert_eq!(
        stored,
        [ContentHash::of_sha256(&Sha256::digest(disk))
            .as_str()
            .to_owned()]
    );
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");
}

// A call on the served socket before its handshake is refused as the handshake's gate refuses
// it, the same call past the handshake answers with this start's data folder, and the stop leaves
// no socket and the data folder free to hold at once. Killed by the chain dispatching past the
// handshake's gate, and by the stop keeping the data folder's hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_is_answered_only_past_the_handshake_and_the_stop_lets_the_data_folder_go() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");

    let refused = call_before_handshake(
        &home.run_folder.socket_path,
        DaemonStatusRead::DESCRIPTOR.method,
    )
    .await;
    let connection = DaemonConnection::connect(DaemonEndpoint::new(home.run_folder.clone()))
        .await
        .expect("the handshake completes");
    let status = connection
        .client()
        .call::<DaemonStatusRead>(&EmptyPayload {})
        .await
        .expect("the status read answers");
    connection.close().await;
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");

    assert_eq!(
        refused["error"]["data"]["type"],
        RefusalCode::ConnectionHandshakeRequired.as_str(),
        "{refused}"
    );
    assert_eq!(status.process_state, DaemonProcessState::Running);
    assert_eq!(
        Path::new(status.data_directory.as_str()),
        home.data_folder()
    );
    assert!(!home.run_folder.socket_path.exists(), "the socket is gone");
    DataFolderLock::take(&home.data_folder()).expect("the stop let the data folder go");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_flushes_acknowledged_writes_without_waiting_for_other_clients() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let mut process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    let endpoint = DaemonEndpoint::new(home.run_folder.clone());
    let caller = DaemonConnection::connect(endpoint.clone())
        .await
        .expect("the caller connects");
    let other = DaemonConnection::connect(endpoint)
        .await
        .expect("the other client connects");
    caller
        .client()
        .call::<DaemonConfigUpdate>(&DaemonConfigUpdateRequest::RecordTraces(true))
        .await
        .expect("the write is acknowledged");

    caller
        .client()
        .call::<DaemonRestart>(&EmptyPayload {})
        .await
        .expect("the restart is accepted");
    let asked = tokio::time::timeout(STOP_WAIT, process.wait_for_stop())
        .await
        .expect("the verb reaches the process");
    tokio::time::timeout(STOP_WAIT, process.stop(asked))
        .await
        .expect("the stop does not wait for the other client")
        .expect("the stop fails nothing");

    assert_eq!(asked, DaemonStopReason::Restart);
    let is_recording_traces: bool =
        Connection::open(home.data_folder().join(DAEMON_DATABASE_FILE_NAME))
            .expect("the file opens")
            .query_row(
                "SELECT record_traces FROM daemon_configuration WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .expect("the setting reads");
    assert!(is_recording_traces, "the acknowledged write is in the file");
    drop(other);
}

// The system's stop request restarts: the stop it asks for tells every driver `Restart`, so a
// service that outlives the daemon keeps running. Killed by the system's stop left a `Stop`.
#[tokio::test(flavor = "multi_thread")]
async fn a_system_stop_restarts_the_drivers() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new();
    let system_stop = CancellationToken::new();
    let mut process = home
        .start(system_stop.clone())
        .await
        .expect("the daemon starts");
    let told: Arc<Mutex<Vec<DaemonStopIntent>>> = Arc::default();
    let drivers = STAND_IN_PROVIDERS
        .iter()
        .map(|_| {
            let told = Arc::clone(&told);
            let mut driver = MockProviderDriver::new();
            driver
                .expect_shutdown()
                .times(1)
                .returning(move |intent, _deadline| {
                    lock(&told).push(intent);
                    async {}.boxed()
                });
            Arc::new(driver) as Arc<dyn ProviderDriver>
        })
        .collect();
    // The stop tells these drivers in place of the ones the start built.
    process
        .providers
        .as_mut()
        .expect("the start keeps the providers")
        .registry = Arc::new(registry_of_first_providers(drivers));

    system_stop.cancel();
    let reason = tokio::time::timeout(STOP_WAIT, process.wait_for_stop())
        .await
        .expect("the system's stop reaches the process");
    process.stop(reason).await.expect("the stop fails nothing");

    assert_eq!(reason, DaemonStopReason::Restart);
    assert_eq!(
        *lock(&told),
        vec![DaemonStopIntent::Restart; STAND_IN_PROVIDERS.len()]
    );
}

// Sends `method` on a new connection to the socket at `socket_path` before any handshake, and
// answers the daemon's reply.
async fn call_before_handshake(socket_path: &Path, method: &str) -> Value {
    let stream = connect_local_socket(socket_path)
        .await
        .expect("the socket answers");
    let mut frames = Framed::new(stream, FrameCodec);
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": {},
        "protocolVersion": CURRENT_PROTOCOL_VERSION,
    });
    let message = MessageBody {
        json: Bytes::from(serde_json::to_vec(&request).expect("the request writes")),
        attachments: Vec::new(),
    }
    .encode()
    .expect("the request is within its caps");
    for frame in Frame::data_chunks(LaneId::CONTROL, message, MAX_CHUNK_BYTES, false) {
        frames.send(frame).await.expect("the request is sent");
    }
    let mut incoming = IncomingLanes::default();
    loop {
        let frame = frames
            .next()
            .await
            .expect("the connection stays open for the reply")
            .expect("the daemon's frames decode");
        if let Some(reply) = incoming
            .receive(frame)
            .expect("the daemon's frames are well formed")
        {
            return serde_json::from_slice(&reply.body.json).expect("the reply is JSON");
        }
    }
}

// Writes the script run as the daemon's own program at `path`: it runs `monitor_command` for the
// crash monitor's mode and fails every other mode.
fn write_daemon_program(path: &Path, monitor_command: &str) {
    let script =
        format!("#!/bin/sh\n[ \"$1\" = {CRASH_MONITOR_MODE} ] || exit 1\n{monitor_command}\n");
    replace_file_atomically(path, script.as_bytes(), 0o755, LeftoverSweep::Unswept)
        .expect("the daemon program's script is written");
}

// Waits until the started daemon's watch has reached its crash monitor.
async fn wait_for_crash_monitor(process: &DaemonProcess) -> PathBuf {
    let mut progress = process
        .crash_monitor
        .as_ref()
        .expect("the start keeps its crash monitor")
        .progress();
    tokio::time::timeout(
        MONITOR_WAIT,
        progress.wait_for(|progress| progress.connected >= 1),
    )
    .await
    .expect("the crash monitor answers")
    .expect("the watch counts it")
    .socket_path
    .clone()
}
