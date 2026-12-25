//! How each kind of Codex service starts, and what every start shares: the connect, the read of the
//! loaded conversations and of the reported version, the launch on Codex's native program and the
//! launch of a lasting service kept in its record. A service on an account home or the switching
//! home is a lasting service started or joined as `account` says, with the daemon's relay to its
//! executor added before it answers; the capability read's, and a transient one a read or an
//! account act holds on an account's home or the person's own Codex folder, are the daemon's own
//! children, dialed once they listen, with no record and no relay, an API-key account's transient
//! one handed its key as the lasting one is; the terminal service on the person's own folder starts
//! as `terminal` says.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{ProcessRecord, check_private_run_folder, create_private_run_folder};
use sidekicks_provider::driver::ReportedVersionReading;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::output_validation::check_cli_version_report;
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading, parse_cli_version_report,
};
use sidekicks_provider::wsl::{GuestLaunch, GuestVacancy};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::account::api_key::{log_in_with_api_key, read_codex_api_key};
use crate::app_server_protocol::{
    ENVIRONMENT_ADD_METHOD, THREAD_LOADED_LIST_METHOD, ThreadLoadedListParams,
};
use crate::exec_relay::{CodexExecRelay, RelayedThread, compose_codex_executor_arguments};
use crate::native_program::{CodexNativeCommand, CodexNativeProgram, resolve_codex_native_program};
use crate::privacy::read_codex_privacy;
use crate::service::command_line::{CodexServiceCommandLineInput, compose_codex_service_arguments};
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::{
    CodexProcessLaunch, CodexServiceExit, LastingCodexService, ManagedCodexService,
    start_managed_codex_service,
};
use crate::service::record::{KeptLaunchTelemetry, LastingServiceRecordFile, LockedServiceRecord};
use crate::service::registry::own_socket_path;
use crate::service::start_lock::{CodexStartLock, take_codex_start_lock};
use crate::service::supervisor::own_record::{
    EarlierRecordFile, PublishedRecordFile, socket_record_file,
};
use crate::service::supervisor::start::account::start_account_home_service;
use crate::service::supervisor::start::lasting_launch::{connect, read_physical_socket};
pub(super) use crate::service::supervisor::start::terminal::TerminalVacancy;
use crate::service::supervisor::start::terminal::{start_terminal_service, while_starting};
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::service::telemetry_switches::{
    CodexLaunchTelemetry, compose_telemetry_switches, restore_daemon_export,
};
use crate::service::trust::{TerminalHooks, terminal_restart_owed};
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, read_codex_object};
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::CodexSocketWait;
use crate::version::{CODEX_CLIENT_NAME, CodexInitializeReply, read_reported_version};

mod account;
pub(crate) mod kept_records;
pub(super) mod lasting_launch;
mod terminal;
mod unreadable_record;

/// The folder under the daemon's data folder every Codex service the daemon starts runs in, empty,
/// since Codex takes its process folder as the project when a request names none.
pub(crate) const CODEX_SERVICE_WORKING_FOLDER: &str = "codex-service";

/// The most conversations one `thread/loaded/list` page answers.
const LOADED_THREADS_PAGE_LIMIT: u32 = 100;

/// The most pages one loaded-conversations read follows.
const LOADED_THREADS_PAGE_BOUND: usize = 20;

/// A service process the daemon started or re-pinned.
pub(crate) enum CodexServiceProcess {
    /// The daemon's own child: a service of the daemon's own that no session runs on.
    Managed(ManagedCodexService),
    /// A lasting service, on the person's own Codex folder or an account home, with the file its
    /// record is kept in.
    Lasting {
        /// The service.
        service: Arc<LastingCodexService>,
        /// A failed first publication keeps its original lock until this process stops.
        unpublished: Option<Arc<LockedServiceRecord>>,
        /// Its record's file.
        record_file: LastingServiceRecordFile,
    },
}

/// A service a start brought up: what it found the service to be, the process it holds, its
/// connection and the version it reported.
pub(super) struct StartedService {
    /// What the service is.
    pub(super) kind: CodexServiceKind,
    /// The process, `None` for a service the daemon only joined.
    pub(super) process: Option<CodexServiceProcess>,
    /// The daemon's connection.
    pub(super) connection: Arc<CodexAppServerConnection>,
    /// The version the service reported, with the build resolved at the start.
    pub(super) version: SpawnedProviderVersionReading,
    /// Where its socket really is: the target of the link at the path it was dialed on, or that
    /// path where it is no link.
    pub(super) physical_socket: PathBuf,
    /// Whether a terminal service a former daemon left runs other hooks than this daemon's, so a
    /// planned restart is owed once it is up.
    pub(super) is_restart_owed: bool,
    /// The name the start's launch or join published its own over, which a failure or a teardown
    /// before the service is adopted puts back once it stopped `process`; `None` where the start
    /// published no name.
    pub(super) earlier_record_file: Option<Box<EarlierRecordFile>>,
}

/// A start that failed, with the process it launched, which the runner tears down.
pub(super) struct StartFailure {
    /// Why.
    pub(super) error: CodexError,
    /// What it launched, if anything, boxed so the failure stays small.
    pub(super) process: Option<Box<CodexServiceProcess>>,
    /// The name the failed launch or join published its own over, which the teardown puts back
    /// once it stopped `process`, boxed as `process` is; `None` where the failure published none.
    pub(super) earlier_record_file: Option<Box<EarlierRecordFile>>,
}

// The members of a `thread/loaded/list` page the read reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedThreadsPage {
    data: Vec<String>,
    next_cursor: Option<String>,
}

/// A launch of the native Codex program, with the command it runs, which a command run beside a
/// service takes too.
pub(crate) struct CodexNativeLaunch {
    /// The launch.
    pub(crate) launch: CodexProcessLaunch,
    /// The native program and the arguments its start puts before the caller's.
    pub(crate) command: CodexNativeCommand,
}

impl From<CodexError> for StartFailure {
    fn from(error: CodexError) -> Self {
        Self {
            error,
            process: None,
            earlier_record_file: None,
        }
    }
}

impl CodexServiceProcess {
    /// The process's exit, `None` for a lasting service a former daemon started, whose end reads
    /// from its connection's end.
    pub(super) fn exited(&self) -> Option<CodexServiceExit> {
        match self {
            Self::Managed(managed) => Some(managed.exited()),
            Self::Lasting { service, .. } => service.exited(),
        }
    }

    /// The owned process recorded through a restart, if any.
    pub(super) fn lasting_process(&self) -> Option<&ProcessRecord> {
        match self {
            Self::Managed(_) => None,
            Self::Lasting { service, .. } => Some(service.record()),
        }
    }

    /// The process's id, when the system gave one.
    pub(super) fn process_id(&self) -> Option<u32> {
        match self {
            Self::Managed(managed) => managed.process_id(),
            Self::Lasting { service, .. } => Some(service.record().id()),
        }
    }
}

/// Starts or joins `service` under the start ticket `launch`; `cancel` stands the start down.
/// A supplied `vacancy` guards the terminal socket and its record. The service keeps the
/// native program its launch ran, or the one resolved here for a service it only joined.
pub(super) async fn start_codex_service(
    service: Arc<CodexService>,
    launch: u64,
    cancel: CancellationToken,
    vacancy: Option<TerminalVacancy>,
) -> Result<StartedService, StartFailure> {
    let prepare = async {
        service.hook_identities.clear().await;
        service.set_hook_commands(None);
        service
            .dependencies()
            .program
            .resolve(service.home())
            .await
            .map_err(|error| start_failed("The Codex command could not be resolved.", error))
    };
    let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
    let executable = while_starting(&cancel, deadline, prepare).await?;
    service.set_native_command(None);
    // A transient service is the daemon's own child on any home, as the capability read's is.
    let started = if service.kind() == CodexServiceKind::Transient {
        start_own_child_service(&service, launch, &cancel, &executable, None).await
    } else {
        match service.home().kind {
            CodexHomeKind::Account(_)
            | CodexHomeKind::ApiKeyAccount(_)
            | CodexHomeKind::Switching => {
                start_relayed_service(&service, launch, &cancel, &executable).await
            }
            CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => {
                start_own_child_service(&service, launch, &cancel, &executable, None).await
            }
            CodexHomeKind::PersonalFolder => {
                start_terminal_service(&service, launch, &cancel, &executable, vacancy).await
            }
        }
    }?;
    if started.process.is_none() {
        let command = if executable.guest.is_some() {
            Some(CodexNativeCommand::of(
                executable.start.program.clone(),
                &executable.start,
            ))
        } else {
            resolve_joined_native_command(&executable).await
        };
        service.set_native_command(command);
    }
    Ok(started)
}

// The native command of a service the daemon only joined, which launched none, so its stdio
// servers can run in the sandbox; `None`, logged, where it cannot be found, which fails only a
// sandboxed call's table.
async fn resolve_joined_native_command(
    executable: &ResolvedProviderExecutable,
) -> Option<CodexNativeCommand> {
    match resolve_native_program_off_thread(executable).await {
        Ok(native) => Some(CodexNativeCommand::of(native.program, &executable.start)),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the joined Codex service's native program was not found"
            );
            None
        }
    }
}

// An account's service: its relay readied first, the service then started or joined as a lasting
// service, and the relay's environment added on its connection before the start answers, so it
// precedes any resume of a conversation there; a joined service takes the new relay's environment
// in place of the one its former daemon's relay served. The switching service is handed its
// account's tokens there too, and an API-key account's service its key, after the environment, so
// a start, a crash's restart and a rejoin all carry the account before any conversation resumes or
// any run is admitted on it.
async fn start_relayed_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
) -> Result<StartedService, StartFailure> {
    let relay = service.exec_relay_or_insert_with(|| compose_exec_relay(service));
    let executor_launch = compose_codex_native_launch(
        &service.dependencies().data_folder,
        executable,
        compose_codex_executor_arguments(if executable.guest.is_some() {
            &CodexHomeKind::Switching
        } else {
            &service.home().kind
        }),
    )
    .await?
    .launch;
    let environment_add = if executor_launch.distribution.is_some() {
        let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
        while_starting(cancel, deadline, async {
            relay
                .start(executor_launch)
                .await
                .map_err(StartFailure::from)
        })
        .await?
    } else {
        relay.start(executor_launch).await?
    };
    let started = if executable.guest.is_some() {
        start_own_child_service(service, launch, cancel, executable, None).await?
    } else {
        start_account_home_service(service, launch, cancel, executable).await?
    };
    let readied = async {
        started
            .connection
            .request(ENVIRONMENT_ADD_METHOD, &environment_add)
            .await?;
        if executable.guest.is_some() {
            return service
                .dependencies()
                .switching
                .hand_at_start(service, &started.connection)
                .await;
        }
        match &service.home().kind {
            CodexHomeKind::Switching => {
                service
                    .dependencies()
                    .switching
                    .hand_at_start(service, &started.connection)
                    .await
            }
            CodexHomeKind::ApiKeyAccount(provider_account_id) => {
                hand_api_key(service, &started.connection, provider_account_id).await
            }
            CodexHomeKind::Account(_)
            | CodexHomeKind::PersonalFolder
            | CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => Ok(()),
        }
    }
    .await;
    match readied {
        Ok(()) => Ok(started),
        Err(error) => Err(StartFailure {
            error,
            process: started.process.map(Box::new),
            earlier_record_file: started.earlier_record_file,
        }),
    }
}

// Hands an API-key account's service, on `connection`, the key sealed for `provider_account_id`,
// which it keeps in memory alone. Fails as the key's read or the sign-in fails.
async fn hand_api_key(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    provider_account_id: &ProviderAccountId,
) -> Result<(), CodexError> {
    let api_key = read_codex_api_key(
        &service.dependencies().provider_accounts,
        provider_account_id,
    )
    .await?;
    log_in_with_api_key(connection, api_key).await
}

/// The relay of `service`, reading its conversations' sessions and telling the service's events
/// when its executor ends while the service is up, so a restart brings a new one up.
pub(crate) fn compose_exec_relay(service: &Arc<CodexService>) -> Arc<CodexExecRelay> {
    let threads = Arc::downgrade(service);
    let restarts = Arc::downgrade(service);
    CodexExecRelay::new(
        Arc::clone(&service.dependencies().exec_relay),
        Arc::new(move |thread_id: &str| {
            let service = threads.upgrade()?;
            let threads = service.lock_threads();
            Some(RelayedThread {
                session_id: *threads.session_for(thread_id)?,
                is_side_question: threads.is_side_question(thread_id),
            })
        }),
        Arc::new(move || {
            // A service stopping or on its way up restarts nothing, as its planned restart does.
            if let Some(service) = restarts.upgrade()
                && service.is_serving()
                && !service.is_coming_back()
            {
                service
                    .dependencies()
                    .events
                    .restart_in_place_requested(&service);
            }
        }),
    )
}

/// A supervised child or a single private read on the same host or distribution.
/// Fails when the program cannot be spawned or recorded.
pub(in crate::service) async fn launch_child(
    dependencies: &CodexServiceDependencies,
    launch: CodexProcessLaunch,
    telemetry: Option<CodexLaunchTelemetry>,
) -> Result<ManagedCodexService, CodexError> {
    let failed = |error| CodexError::Transport {
        detail: "The Codex service could not be started.".to_owned(),
        cause: Some(Box::new(error)),
    };
    if let Some(guest) = launch.distribution.clone() {
        let child = sidekicks_provider::wsl::launch(
            &dependencies.spawner,
            GuestLaunch::Provider(&guest),
            launch.into_guest(),
            None,
        )
        .await
        .map_err(failed)?;
        Ok(ManagedCodexService::from_guest(child, telemetry))
    } else {
        start_managed_codex_service(&dependencies.spawner, &dependencies.child_records, launch)
            .await
            .map_err(failed)
    }
}

// A service that is the daemon's own child, the capability read's or a transient one:
// launched with the shared switches and the service's own, dialed once it listens, and on an
// API-key account's home handed the account's key before it answers.
async fn start_own_child_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    vacancy: Option<GuestVacancy>,
) -> Result<StartedService, StartFailure> {
    let dependencies = service.dependencies();
    let deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
    let terminal = vacancy.is_some();
    let prepare = async {
        let mut overrides = service.launch_config_overrides();
        let hooks = if terminal {
            Some(TerminalHooks::prepare(service, &mut overrides).await?)
        } else {
            None
        };
        let command = compose_launch(service, executable, overrides, service.socket_path()).await?;
        Ok((command, hooks))
    };
    let ((process_launch, telemetry), hooks) = while_starting(cancel, deadline, prepare).await?;
    if cancel.is_cancelled() {
        return Err(start_stood_down());
    }
    let launching = async {
        if let Some(vacancy) = vacancy {
            let (child, reserved) = vacancy
                .launch(process_launch.into_guest())
                .await
                .map_err(|error| start_failed("The Codex service could not be started.", error))?;
            Ok((
                ManagedCodexService::from_guest(child, telemetry),
                Some(reserved),
            ))
        } else {
            let child = launch_child(dependencies, process_launch, telemetry).await?;
            Ok((child, None))
        }
    };
    let (managed, reserved) = if executable.guest.is_some() {
        while_starting(cancel, deadline, launching).await?
    } else {
        launching.await?
    };
    let opened = connect(
        service,
        service.socket_path(),
        launch,
        CodexSocketWait::UntilListening,
        Some(managed.exited()),
        cancel,
    )
    .await;
    let process = Some(CodexServiceProcess::Managed(managed));
    let started = async {
        let (connection, reply) = opened?;
        let version = read_service_version(&reply, &executable.resolved_executable_path)?;
        if let Some(hooks) = hooks {
            hooks.confirm(service, &connection).await?;
        }
        let physical_socket = if executable.guest.is_some() {
            service.socket_path().to_owned()
        } else {
            read_physical_socket(service.socket_path()).await?
        };
        if executable.guest.is_some()
            && service.kind() == CodexServiceKind::Transient
            && !service.uses_mounted_home()
            && matches!(service.home().kind, CodexHomeKind::Account(_))
        {
            dependencies
                .switching
                .hand_at_start(service, &connection)
                .await?;
        }
        if (executable.guest.is_none() || service.kind() == CodexServiceKind::Transient)
            && let CodexHomeKind::ApiKeyAccount(provider_account_id) = &service.home().kind
        {
            hand_api_key(service, &connection, provider_account_id).await?;
        }
        if let Some(reserved) = reserved {
            reserved.confirm();
        }
        Ok::<_, StartFailure>((connection, version, physical_socket))
    };
    match while_starting(cancel, deadline, started).await {
        Ok((connection, version, physical_socket)) => Ok(StartedService {
            kind: if terminal {
                CodexServiceKind::Terminal
            } else {
                service.kind()
            },
            process,
            connection,
            version,
            physical_socket,
            is_restart_owed: false,
            earlier_record_file: None,
        }),
        Err(failure) => Err(StartFailure {
            error: failure.error,
            process: process.map(Box::new),
            earlier_record_file: None,
        }),
    }
}

/// A socket of its own beside the home's for a launch next to a service still holding the home's
/// own socket, with its record held beside `locked` under the same hold. Fails as either is named.
pub(super) async fn name_beside(
    service: &CodexService,
    locked: &LockedServiceRecord,
) -> Result<(PathBuf, Arc<LockedServiceRecord>), StartFailure> {
    let codex_home = &service.home().codex_home;
    let socket = own_socket_path(codex_home).map_err(|error| {
        start_failed("The Codex service's own socket could not be named.", error)
    })?;
    let sibling = socket_record_file(service, &socket)
        .await
        .and_then(|file| locked.sibling(file))
        .map_err(|error| start_failed("The Codex service's record could not be named.", error))?;
    Ok((socket, Arc::new(sibling)))
}

/// A lasting service of `kind` a former daemon left, joined on `physical_socket`, where its record
/// says its socket really is, so the join reaches that record's service whatever the home's link
/// names, with its export admitted again from `telemetry`, its record's token and tag, so its
/// exports are still taken; its record is published on `service` from the join's start, and a
/// terminal service's hooks are compared with the ones this daemon would start it with. A join the
/// service fails hands an account process to teardown. A refused terminal join leaves both
/// the running service and its record alone, since it may be serving an active turn.
#[expect(
    clippy::too_many_arguments,
    reason = "a join takes the start's ticket, cancel and build beside the record it joins and its \
              export"
)]
pub(super) async fn join_former_service(
    service: &Arc<CodexService>,
    kind: CodexServiceKind,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    mut lasting: LastingCodexService,
    telemetry: Option<KeptLaunchTelemetry>,
    record_file: LastingServiceRecordFile,
    physical_socket: PathBuf,
) -> Result<StartedService, StartFailure> {
    let restored = telemetry.and_then(|kept| restore_daemon_export(service, &kept));
    // The exporter takes its destination at launch. A join cannot redirect it in place.
    let moved = restored.as_ref().is_some_and(|launch| {
        service
            .dependencies()
            .telemetry_target
            .port()
            .is_some_and(|target| target.port() != launch.export_port)
    });
    lasting.keep_telemetry(restored);
    // Published first, so a daemon stop under way leaves the joined record to this service.
    let published = PublishedRecordFile::publish(service, record_file.clone(), lasting.record());
    let joined = async {
        let (connection, reply) = connect(
            service,
            &physical_socket,
            launch,
            CodexSocketWait::Never,
            None,
            cancel,
        )
        .await?;
        let is_restart_owed = kind == CodexServiceKind::Terminal
            && !service.is_retiring_terminal()
            && terminal_restart_owed(service, &connection).await?;
        let version = read_service_version(&reply, &executable.resolved_executable_path)?;
        Ok::<_, CodexError>((connection, version, is_restart_owed || moved))
    }
    .await;
    let process = Some(CodexServiceProcess::Lasting {
        service: Arc::new(lasting),
        unpublished: None,
        record_file,
    });
    match joined {
        Ok((connection, version, is_restart_owed)) => Ok(StartedService {
            kind,
            process,
            connection,
            version,
            physical_socket,
            is_restart_owed,
            earlier_record_file: Some(Box::new(published.hand_back())),
        }),
        Err(error) if kind == CodexServiceKind::Terminal => Err(StartFailure::from(error)),
        Err(error) => Err(StartFailure {
            error,
            process: process.map(Box::new),
            earlier_record_file: Some(Box::new(published.hand_back())),
        }),
    }
}

/// Every conversation the service has loaded, read page by page. Fails as a page's request does,
/// and with `CodexError::Transport` for a reply that is not a page, that names a cursor an earlier
/// page named, or a cursor past the bound.
pub(crate) async fn read_codex_loaded_threads(
    connection: &CodexAppServerConnection,
) -> Result<Vec<String>, CodexError> {
    let mut thread_ids = Vec::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    for _page in 0..LOADED_THREADS_PAGE_BOUND {
        let reply = connection
            .request(
                THREAD_LOADED_LIST_METHOD,
                &ThreadLoadedListParams {
                    cursor: cursor.clone(),
                    limit: Some(LOADED_THREADS_PAGE_LIMIT),
                },
            )
            .await?;
        let page = read_codex_object::<LoadedThreadsPage>(reply.get()).ok_or_else(|| {
            CodexError::Transport {
                detail: format!(
                    "The Codex service's \"{THREAD_LOADED_LIST_METHOD}\" reply is not a page."
                ),
                cause: None,
            }
        })?;
        if page.data.iter().any(|id| id.trim().is_empty()) {
            return Err(CodexError::Transport {
                detail: "Codex listed a conversation without an identifier.".to_owned(),
                cause: None,
            });
        }
        thread_ids.extend(page.data);
        cursor = cursors.next(THREAD_LOADED_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(thread_ids);
        }
    }
    Err(CodexError::Transport {
        detail: format!(
            "The Codex service's \"{THREAD_LOADED_LIST_METHOD}\" kept naming another page past \
             {LOADED_THREADS_PAGE_BOUND}."
        ),
        cause: None,
    })
}

/// Whether the service on `connection` no longer holds `thread_id` loaded; a read that fails is
/// reported and leaves it to the resume, which Codex refuses while the conversation is still
/// written elsewhere.
pub(crate) async fn is_thread_unloaded(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> bool {
    match read_codex_loaded_threads(connection).await {
        Ok(loaded) => !loaded.iter().any(|loaded| loaded == thread_id),
        Err(error) => {
            CodexTransportDiagnostic::ConversationUnloadUnconfirmed {
                thread_id: thread_id.to_owned(),
                error: Box::new(error),
            }
            .report();
            true
        }
    }
}

/// The version the service reported in its `initialize` reply, with the build resolved at its
/// start, checked against what a binding row stores. Fails with `CodexError::Transport` when the
/// report passes those bounds.
pub(in crate::service) fn read_service_version(
    reply: &RawValue,
    executable: &Path,
) -> Result<SpawnedProviderVersionReading, CodexError> {
    let user_agent = read_codex_object::<CodexInitializeReply>(reply.get())
        .unwrap_or_default()
        .user_agent;
    let report = match read_reported_version(user_agent.as_deref(), CODEX_CLIENT_NAME) {
        ReportedVersionReading::Version(version) => parse_cli_version_report(&version),
        ReportedVersionReading::UnreadableReply(text) => DriverCliVersionReport {
            raw_version: text,
            parsed_version: None,
        },
    };
    check_cli_version_report(DESCRIPTOR.provider_id(), &report).map_err(|error| {
        CodexError::Transport {
            detail: "The Codex service reported no version a binding can keep.".to_owned(),
            cause: Some(Box::new(error)),
        }
    })?;
    Ok(SpawnedProviderVersionReading {
        resolved_executable_path: executable.to_owned(),
        report,
    })
}

// The launch of a service on the native program the build runs, with the launcher's variables
// set, in the dedicated empty working folder, and its export tag and own telemetry token where it
// exports to the daemon. Its home's telemetry switches come first, composed against the
// telemetry target as registered now, with their environment pairs set past the withhold; every
// service carries the privacy choices read now from the person's own Codex folder, last, so they
// win over any switch before them, whichever home it runs on. Fails as the token's mint does.
async fn compose_launch(
    service: &Arc<CodexService>,
    executable: &ResolvedProviderExecutable,
    additional_config_overrides: Vec<String>,
    launch_socket: &Path,
) -> Result<(CodexProcessLaunch, Option<CodexLaunchTelemetry>), StartFailure> {
    let target = service
        .dependencies()
        .telemetry_target
        .port()
        .map(Arc::as_ref);
    let listener = if let (Some(guest), Some(target)) = (&executable.guest, target)
        && service.kind() == CodexServiceKind::Account
    {
        Some(
            sidekicks_provider::wsl::ProviderLoopback::open(
                &service.dependencies().spawner,
                &guest.place,
                target.port(),
            )
            .await
            .map_err(|error| {
                start_failed("The Codex telemetry listener could not start.", error)
            })?,
        )
    } else {
        None
    };
    let forwarded = listener.as_ref().zip(target).map(|(listener, target)| {
        sidekicks_provider::pricing::receiver::TelemetryTarget::new(
            listener.port(),
            Arc::clone(target.bearers()),
        )
    });
    let mut switches =
        compose_telemetry_switches(service, forwarded.as_ref().or(target)).map_err(|error| {
            start_failed(
                "The Codex service's telemetry token could not be minted.",
                error,
            )
        })?;
    if let Some(export) = switches.launch.as_mut() {
        export.listener = listener;
    }
    crate::plugins::accounts::prepare(service).await?;
    let privacy = read_codex_privacy(&service.dependencies().personal_home).await;
    let mut config_overrides = switches.config_overrides;
    config_overrides.extend(additional_config_overrides);
    config_overrides.extend(privacy.config_overrides());
    let arguments = compose_codex_service_arguments(&CodexServiceCommandLineInput {
        kind: service.kind(),
        listen_address: service.listen_address(launch_socket),
        additional_config_overrides: config_overrides,
    });
    let CodexNativeLaunch {
        mut launch,
        command,
    } = compose_codex_native_launch(&service.dependencies().data_folder, executable, arguments)
        .await?;
    launch.environment.extend(switches.environment);
    service.set_native_command(Some(command));
    Ok((launch, switches.launch))
}

/// Creates the service's private working folder on the system that runs it.
pub(crate) fn prepare_service_folder(data: &Path) -> io::Result<PathBuf> {
    let folder = data.join(CODEX_SERVICE_WORKING_FOLDER);
    create_private_run_folder(&folder)?;
    check_private_run_folder(&folder).map_err(io::Error::other)?;
    Ok(folder)
}

/// The launch of `executable`'s native Codex program, never the npm launcher, with `arguments`
/// after the leading arguments the build's own start carries, the launcher's variables set, in the
/// dedicated empty working folder under `data_folder`, with the native command it runs. Fails with
/// `CodexError::Transport` when the program cannot be found or the folder made.
pub(crate) async fn compose_codex_native_launch(
    data_folder: &Path,
    executable: &ResolvedProviderExecutable,
    arguments: Vec<String>,
) -> Result<CodexNativeLaunch, CodexError> {
    let mut environment = executable.environment.clone();
    let (program, working_folder) = if let Some(guest) = &executable.guest {
        // The distribution resolved its own native program and launcher variables.
        let folder = PathBuf::from(
            sidekicks_platforms::PathRules::NATIVE
                .posix_form(&guest.data.join(CODEX_SERVICE_WORKING_FOLDER)),
        );
        (executable.start.program.clone(), folder)
    } else {
        let native = resolve_native_program_off_thread(executable)
            .await
            .map_err(|error| CodexError::Transport {
                detail: "Codex's program could not be found.".to_owned(),
                cause: Some(Box::new(error)),
            })?;
        native.set_launcher_environment(&mut environment);
        let data = data_folder.to_owned();
        let working_folder = tokio::task::spawn_blocking(move || prepare_service_folder(&data))
            .await
            .map_err(io::Error::other)
            .and_then(|result| result)
            .map_err(|error| CodexError::Transport {
                detail: "The Codex service's folder could not be made.".to_owned(),
                cause: Some(Box::new(error)),
            })?;
        (native.program, working_folder)
    };
    let command = CodexNativeCommand::of(program.clone(), &executable.start);
    let mut launch_arguments = command.leading_arguments.clone();
    launch_arguments.extend(arguments);
    Ok(CodexNativeLaunch {
        launch: CodexProcessLaunch {
            distribution: executable.guest.clone(),
            program,
            arguments: launch_arguments,
            environment,
            working_folder,
        },
        command,
    })
}

// The native program `executable` runs, resolved off the async threads since it reads the file
// system. Fails as the resolve or its blocking task does.
async fn resolve_native_program_off_thread(
    executable: &ResolvedProviderExecutable,
) -> io::Result<CodexNativeProgram> {
    let start = executable.start.clone();
    let environment = executable.environment.clone();
    tokio::task::spawn_blocking(move || resolve_codex_native_program(&start, &environment))
        .await
        .map_err(io::Error::other)?
}

async fn take_start_lock(
    codex_home: &std::path::Path,
    remaining: Duration,
) -> Result<CodexStartLock, StartFailure> {
    take_codex_start_lock(codex_home, remaining)
        .await
        .map_err(|error| start_failed("Codex's start lock on the folder was not free.", error))
}

// No process to tear down when cancellation wins before launch or closes the guest stream.
fn start_stood_down() -> StartFailure {
    StartFailure::from(CodexError::Transport {
        detail: "The Codex service's start was stood down.".to_owned(),
        cause: None,
    })
}

/// A start's failure for `detail`, caused by `error`, with nothing launched to tear down.
pub(super) fn start_failed(
    detail: &str,
    error: impl std::error::Error + Send + Sync + 'static,
) -> StartFailure {
    StartFailure::from(CodexError::Transport {
        detail: detail.to_owned(),
        cause: Some(Box::new(error)),
    })
}

#[cfg(test)]
mod tests;
