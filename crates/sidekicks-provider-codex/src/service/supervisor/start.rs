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
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{ProcessRecord, check_private_run_folder, create_private_run_folder};
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading,
};
use tokio_util::sync::CancellationToken;

use crate::account::api_key::{log_in_with_api_key, read_codex_api_key};
use crate::app_server_protocol::{
    INITIALIZE_METHOD, THREAD_LOADED_LIST_METHOD, ThreadLoadedListParams,
};
use crate::exec_relay::session_environments::SessionEnvironmentKind;
use crate::exec_relay::{CodexExecRelay, RelayedThread};
use crate::native_program::CodexNativeCommand;
use crate::privacy::{LaunchRestrictions, LaunchSettings};
use crate::service::command::catalog::CatalogCredential;
use crate::service::command_line::{CodexServiceCommandLineInput, compose_codex_service_arguments};
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::{
    CodexListener, CodexProcessLaunch, CodexServiceExit, LastingCodexService, ManagedCodexService,
    UnconfirmedLaunch,
};
use crate::service::record::{KeptLaunchTelemetry, LastingServiceRecordFile, LockedServiceRecord};
use crate::service::registry::own_socket_path;
use crate::service::start_lock::{CodexStartLock, take_codex_start_lock};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::{
    EarlierRecordFile, PublishedRecordFile, socket_record_file,
};
use crate::service::supervisor::start::account::start_relayed_service;
use crate::service::supervisor::start::lasting_launch::connect;
use crate::service::supervisor::start::managed::start_own_child_service;
pub(in crate::service) use crate::service::supervisor::start::managed::{
    ManagedSocket, launch_child,
};
pub(super) use crate::service::supervisor::start::terminal::TerminalVacancy;
use crate::service::supervisor::start::terminal::{start_terminal_service, while_starting};
use crate::service::telemetry_switches::{
    CodexLaunchTelemetry, compose_telemetry_switches, restore_daemon_export,
};
use crate::service::trust::{TerminalVerification, verify_retained_terminal};
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, read_codex_object};
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::{CodexDial, UpgradeTimeout};

mod account;
pub(crate) mod kept_records;
pub(super) mod lasting_launch;
mod managed;
mod terminal;
mod unreadable_record;

/// The folder under the daemon's data folder every Codex service the daemon starts runs in, empty,
/// since Codex takes its process folder as the project when a request names none.
pub(crate) const CODEX_SERVICE_WORKING_FOLDER: &str = "codex-service";

/// The most conversations one `thread/loaded/list` page answers.
pub(super) const LOADED_THREADS_PAGE_LIMIT: u32 = 100;

/// The most pages one loaded-conversations read follows.
pub(super) const LOADED_THREADS_PAGE_BOUND: usize = 20;

/// A service process the daemon started or re-pinned.
pub(crate) enum CodexServiceProcess {
    /// The daemon's own child: a service of the daemon's own that no session runs on.
    Managed(ManagedCodexService),
    /// A failed dispatch still held for teardown and never eligible for a dial.
    Unconfirmed(UnconfirmedLaunch),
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
    /// A fixed home must still hold the login from before the process started.
    pub(super) credential: Option<Arc<CatalogCredential>>,
    /// Only a fresh start proves the launch target. Joins have no such selection.
    pub(super) target: Option<Arc<sidekicks_provider::installation::CommandTarget>>,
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
    /// The hook check on this connection, published only upon adoption.
    pub(super) terminal: TerminalVerification,
    /// A retained exporter cannot change its destination without a restart.
    pub(super) telemetry_moved: bool,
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
    /// The original process to verify when reconnecting after a drop.
    pub(super) fn listener(&self) -> Option<CodexListener> {
        match self {
            Self::Managed(managed) => Some(managed.listener()),
            Self::Lasting { service, .. } => Some(service.listener()),
            Self::Unconfirmed(_) => None,
        }
    }

    /// The process's exit, `None` for a lasting service a former daemon started, whose end reads
    /// from its connection's end.
    pub(super) fn exited(&self) -> Option<CodexServiceExit> {
        match self {
            Self::Managed(managed) => Some(managed.exited()),
            Self::Unconfirmed(_) => None,
            Self::Lasting { service, .. } => service.exited(),
        }
    }

    /// The owned process recorded through a restart, if any.
    pub(super) fn lasting_process(&self) -> Option<&ProcessRecord> {
        match self {
            Self::Managed(_) | Self::Unconfirmed(_) => None,
            Self::Lasting { service, .. } => Some(service.record()),
        }
    }

    /// The process's id, when the system gave one.
    pub(super) fn process_id(&self) -> Option<u32> {
        match self {
            Self::Managed(managed) => managed.process_id(),
            Self::Unconfirmed(_) => None,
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
    selected: Option<&ProviderAccountId>,
) -> Result<StartedService, StartFailure> {
    if selected.is_some() {
        let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
        while_starting(&cancel, deadline, async {
            service
                .dependencies()
                .switching
                .starting_account(&service, selected)
                .await?;
            Ok(())
        })
        .await?;
    }
    if (service.home().provider_account_id().is_some()
        || service.home().kind.is_temporary_read()
        || service.home().kind == CodexHomeKind::RemovedAccount)
        && service.launch_folders.get().is_none()
    {
        return Err(start_stood_down());
    }
    let credential =
        CatalogCredential::fixed(&service).filter(|credential| credential.ready(&service));
    let prepare = async {
        if service.dependencies().guest.is_none() {
            service.select_personal_home(None).await?;
        }
        service.hook_identities.clear().await;
        let executable = service
            .dependencies()
            .program
            .resolve(service.home())
            .await
            .map_err(|error| start_failed("The Codex command could not be resolved.", error))?;
        if service.dependencies().guest.is_some() {
            service
                .select_personal_home(executable.guest.as_deref())
                .await?;
        }
        let settings =
            LaunchSettings::for_launch(&service, &service.launch_personal_home()).await?;
        if settings.destination.is_some() {
            // Pair the guest's local receipt with the original selection held by the host.
            service
                .verify_launch_folders(sidekicks_platforms::wsl::LaunchPolicy::RunningOnly)
                .await?;
        }
        Ok((executable, settings))
    };
    let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
    let (executable, settings) = while_starting(&cancel, deadline, prepare).await?;
    let restrictions = settings.restrictions;
    service.set_native_command(None);
    // A transient service is the daemon's own child on any home, as the capability read's is.
    let mut started = if service.kind() == CodexServiceKind::Transient {
        start_own_child_service(&service, launch, &cancel, &executable, &settings, None).await
    } else {
        match service.home().kind {
            CodexHomeKind::Account(_)
            | CodexHomeKind::ApiKeyAccount(_)
            | CodexHomeKind::Switching => {
                start_relayed_service(&service, launch, &cancel, &executable, &settings, selected)
                    .await
            }
            CodexHomeKind::CapabilityRead
            | CodexHomeKind::McpSignIn
            | CodexHomeKind::RemovedAccount
            | CodexHomeKind::TokenStatusRead => {
                start_own_child_service(&service, launch, &cancel, &executable, &settings, None)
                    .await
            }
            CodexHomeKind::PersonalFolder => {
                start_terminal_service(&service, launch, &cancel, &executable, vacancy).await
            }
        }
    }?;
    // The start has completed its required login. Verify the effective target,
    // including exact managed requirements, before publishing this connection.
    if started.kind != CodexServiceKind::Terminal && started.kind != CodexServiceKind::Joined {
        let confirm = async {
            restrictions.confirm(&started.connection).await?;
            settings.verify(&service).await?;
            service.remember_settings(launch, &settings);
            Ok(())
        };
        let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
        if let Err(mut failure) = while_starting(&cancel, deadline, confirm).await {
            failure.process = started.process.map(Box::new);
            failure.earlier_record_file = started.earlier_record_file;
            return Err(failure);
        }
    }
    started.credential = credential;
    if started.process.is_none() {
        // Joined services can use the selected command for a new sandbox. Their
        // own running installation remains unknown for catalog purposes.
        service.set_native_command(Some(CodexNativeCommand::of(&executable.start)));
    }
    Ok(started)
}

// Hands an API-key account's service, on `connection`, the key sealed for `provider_account_id`,
// which it keeps in memory alone. Fails as the key's read or the sign-in fails.
async fn hand_api_key(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    provider_account_id: &ProviderAccountId,
) -> Result<(), CodexError> {
    let _registration = service
        .dependencies()
        .switching
        .reserve_login(provider_account_id)
        .await?;
    let api_key = read_codex_api_key(
        &service.dependencies().provider_accounts,
        provider_account_id,
    )
    .await?;
    let folders = service
        .launch_folders
        .get()
        .ok_or_else(|| start_stood_down().error)?;
    log_in_with_api_key(connection, folders, api_key).await?;
    service
        .dependencies()
        .switching
        .confirm_key(provider_account_id);
    Ok(())
}

/// The relay of `service`, reading its conversations' sessions and telling the service's events
/// when its executor ends while the service is up, so a restart brings a new one up.
pub(crate) fn compose_exec_relay(service: &Arc<CodexService>) -> Arc<CodexExecRelay> {
    let threads = Arc::downgrade(service);
    let restarts = Arc::downgrade(service);
    CodexExecRelay::new(
        Arc::downgrade(service),
        Arc::clone(&service.dependencies().exec_relay),
        Arc::new(move |thread_id: &str, turn_id: Option<&str>| {
            let service = threads.upgrade()?;
            let (session_id, is_side_question) = {
                let threads = service.lock_threads();
                (
                    *threads.session_for(thread_id)?,
                    threads.is_side_question(thread_id),
                )
            };
            let (kind, routes) = if is_side_question {
                (SessionEnvironmentKind::Copy, None)
            } else if let Some(agent) = service.agent_hooks(thread_id) {
                (
                    SessionEnvironmentKind::Agent(agent.routes.independent_agent?),
                    Some(Arc::clone(&agent.routes)),
                )
            } else {
                (
                    SessionEnvironmentKind::Conversation,
                    (service.dependencies().exec_relay.lead_routes)(session_id, &service),
                )
            };
            Some(RelayedThread {
                session_id,
                executing_run_id: routes
                    .and_then(|routes| routes.command_run(session_id, thread_id, turn_id)),
                kind,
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
/// service refuses leaves the process and its record alone. Only a managed
/// account process that never answers the handshake is retired instead.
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
    joining: Arc<LockedServiceRecord>,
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
    let record_file = joining.file().clone();
    let published = PublishedRecordFile::publish(service, record_file.clone(), lasting.record());
    let opened = connect(
        service,
        &physical_socket,
        launch,
        CodexDial::Rejoin(lasting.listener()),
        None,
        cancel,
    )
    .await;
    let process = CodexServiceProcess::Lasting {
        service: Arc::new(lasting),
        unpublished: None,
        record_file,
    };
    let (connection, report) = match opened {
        Err(error)
            if kind == CodexServiceKind::Account
                && !cancel.is_cancelled()
                && match &error {
                    CodexError::Transport {
                        cause: Some(cause), ..
                    } => cause.is::<UpgradeTimeout>(),
                    CodexError::Unanswered { method, .. } => {
                        method == INITIALIZE_METHOD && error.is_past_deadline()
                    }
                    _ => false,
                } =>
        {
            return Err(StartFailure {
                error,
                process: Some(Box::new(process)),
                earlier_record_file: Some(Box::new(published.hand_back())),
            });
        }
        other => other?,
    };
    let deadline = tokio::time::Instant::now() + service.dependencies().startup_timeout;
    let terminal = if kind == CodexServiceKind::Terminal && !service.is_retiring_terminal() {
        while_starting(cancel, deadline, async {
            Ok(verify_retained_terminal(service, &connection).await?)
        })
        .await?
    } else {
        TerminalVerification::default()
    };
    let version = SpawnedProviderVersionReading::new(&executable.resolved_executable_path, report);
    Ok(StartedService {
        credential: None,
        target: None,
        kind,
        process: Some(process),
        connection,
        version,
        physical_socket,
        terminal,
        telemetry_moved: moved,
        earlier_record_file: Some(Box::new(published.hand_back().joining(joining))),
    })
}

/// Every conversation the service has loaded, read page by page. Fails as a page's request does,
/// and with `CodexError::Transport` for a reply that is not a page, that names a cursor an earlier
/// page named, or a cursor past the bound.
pub(crate) async fn read_codex_loaded_threads(
    connection: &CodexAppServerConnection,
    service: Option<&CodexService>,
) -> Result<Vec<String>, CodexError> {
    let listing = service.map(|service| {
        let revision = service.lock_routing().rate_limits.threads.revision();
        (service, revision)
    });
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
            if let Some((service, revision)) = listing {
                let mut routing = service.lock_routing();
                if service.has_primary(connection) {
                    routing.rate_limits.threads.listed(revision, &thread_ids);
                }
            }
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
    service: Option<&CodexService>,
) -> bool {
    match read_codex_loaded_threads(connection, service).await {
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

// The same switches govern the process launch and the record kept for rejoin.
struct ServiceLaunch {
    sqlite: crate::service::sqlite::Inputs,
    process: CodexProcessLaunch,
    telemetry: Option<CodexLaunchTelemetry>,
    restrictions: LaunchRestrictions,
}

// The launch of a service on the native program the build runs, with the launcher's variables
// set, in the dedicated empty working folder, and its export tag and own telemetry token where it
// exports to the daemon. Its home's telemetry switches come first, composed against the
// telemetry target as registered now, with their environment pairs set past the withhold.
// Managed services carry the selected launch restrictions last.
async fn compose_launch(
    service: &Arc<CodexService>,
    executable: &ResolvedProviderExecutable,
    settings: &LaunchSettings,
    additional_config_overrides: Vec<String>,
    launch_socket: &Path,
) -> Result<ServiceLaunch, StartFailure> {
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
    let personal = service.launch_personal_home();
    crate::plugins::accounts::prepare(service, settings).await?;
    let mut config_overrides = switches.config_overrides;
    config_overrides.extend(additional_config_overrides);
    config_overrides.extend(settings.restrictions.config_overrides());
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
    launch.check = service.launch_check();
    launch.personal = Some(crate::service::process::PersonalLaunchCheck::for_service(
        service, settings, personal,
    ));
    service.check_personal_home()?;
    service.set_native_command(Some(command));
    Ok(ServiceLaunch {
        sqlite: crate::service::sqlite::Inputs::of(&launch),
        process: launch,
        telemetry: switches.launch,
        restrictions: settings.restrictions,
    })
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
/// `CodexError::Transport` when the folder cannot be made.
pub(crate) async fn compose_codex_native_launch(
    data_folder: &Path,
    executable: &ResolvedProviderExecutable,
    arguments: Vec<String>,
) -> Result<CodexNativeLaunch, CodexError> {
    let working_folder = if let Some(guest) = &executable.guest {
        PathBuf::from(
            sidekicks_platforms::PathRules::NATIVE
                .posix_form(&guest.data.join(CODEX_SERVICE_WORKING_FOLDER)),
        )
    } else {
        let data = data_folder.to_owned();
        tokio::task::spawn_blocking(move || prepare_service_folder(&data))
            .await
            .map_err(io::Error::other)
            .and_then(|result| result)
            .map_err(|error| CodexError::Transport {
                detail: "The Codex service's folder could not be made.".to_owned(),
                cause: Some(Box::new(error)),
            })?
    };
    let command = CodexNativeCommand::of(&executable.start);
    let mut launch_arguments = command.leading_arguments.clone();
    launch_arguments.extend(arguments);
    Ok(CodexNativeLaunch {
        launch: CodexProcessLaunch {
            selection: executable.selection.clone(),
            personal: None,
            check: None,
            cancel: None,
            distribution: executable.guest.clone(),
            program: command.program.clone(),
            arguments: launch_arguments,
            environment: executable.environment.clone(),
            working_folder,
        },
        command,
    })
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
