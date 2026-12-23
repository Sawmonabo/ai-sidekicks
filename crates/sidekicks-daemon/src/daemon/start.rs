//! The service's start, on the program's service path: its own responsible process first, before
//! any thread exists; then the system's library search, the stable working folder, the hold on the
//! data folder, the service log and the panic hook that ends the service on any panic, the memory
//! settings, the hold on every process it will start, the runtime with its two workers and the
//! links in the data folder that its modes run by; then the daemon starts on it and runs until the
//! first stop asked for, and the runtime ends within what is left of the stop's drain bound, so the
//! process exits before its caller's signal.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;
use std::{fs, io};

use sidekicks_contracts::daemon::data::{DAEMON_LOCK_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME};
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::service::{ServiceHold, is_connection_name_taken};
use sidekicks_platforms::{
    CodeSignatureError, DaemonInstance, PathRules, ProgramLinkError, RegularFileOpen, StopRequest,
    check_private_run_folder, contain_daemon_descendants, create_missing_private_folders,
    entry_identity, file_facts_of, install_tree_sitter_allocator, link_program, open_regular_file,
    process_identity, restrict_library_search, secret_store_offer, stable_working_folder,
    turn_off_transparent_huge_pages,
};
use sidekicks_provider::command::askpass::command_askpass_program_path;
use sidekicks_provider::command::wrapper::command_wrapper_program_path;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_recovery::database_file::repair::FRESH_FILE_SUFFIX;
use sidekicks_recovery::database_file::restore::{
    RestoreFiles, check_restore_path, settle_restore,
};
use sidekicks_recovery::database_file::{
    ROLLBACK_JOURNAL_SUFFIX, SHARED_MEMORY_SUFFIX, WRITE_AHEAD_LOG_SUFFIX,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_store::credential_store::os::{
    CredentialStoreAccess, PlainItemsFile, SystemCredentialStore,
};
use sidekicks_store::data_folder::lock::{DataFolderLock, DataFolderLockError};
use sidekicks_store::data_folder::{data_folder, program_link_folder, service_log_folder};
use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
use sidekicks_store::database::sibling_path;
use sidekicks_store::events::session::insert::monotonic_ns_now;
use sidekicks_workspace::clone::askpass::program::git_askpass_program_path;
use tokio_util::sync::CancellationToken;

use crate::daemon::already_running_error::DaemonAlreadyRunningError;
use crate::daemon::crash::monitor::CRASH_DUMPS_FOLDER_NAME;
use crate::daemon::login_shell_environment::service_environment;
use crate::daemon::own_root::become_own_root;
use crate::daemon::panic_hook::install_panic_hook;
use crate::daemon::process::start::error::DaemonStartError;
use crate::daemon::process::start::options::{DaemonStartOptions, ProviderBaseEnvironment};
use crate::daemon::process::stop::DaemonStopFailure;
use crate::daemon::process::{DAEMON_STOP_DRAIN_BOUND, DaemonProcess};
use crate::daemon::release_version::this_build_release_version;
use crate::daemon::service_log::{ServiceLogFiles, open_service_log};
use crate::provider_table::{PROVIDER_REGISTRATIONS, PROVIDERS};

// The runtime's worker threads.
const RUNTIME_WORKER_THREADS: usize = 2;

/// Why the service could not start or stop cleanly.
#[derive(Debug, thiserror::Error)]
pub(super) enum ServiceStartError {
    /// The system's library search could not be limited to the system's own folder.
    #[error("the library search could not be limited to the system's folder")]
    LibrarySearch(#[source] io::Error),
    /// The name that protects an account daemon between login sessions was refused.
    #[error("the service could not claim its connection")]
    ServiceHold(#[source] io::Error),
    /// The stable working folder could not be entered.
    #[error("the working folder {} could not be entered", folder.display())]
    WorkingFolder {
        /// The folder.
        folder: PathBuf,
        /// The system's refusal.
        #[source]
        source: io::Error,
    },
    /// No home folder is known, so the data folder has no place.
    #[error("this account has no home folder")]
    NoHome,
    /// The data folder could not be made.
    #[error("the data folder {} could not be made", folder.display())]
    DataFolder {
        /// The folder.
        folder: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
    /// Another daemon holds the data folder.
    #[error(transparent)]
    AlreadyRunning(DaemonAlreadyRunningError),
    /// The data folder's lock could not be taken or its holder's record written.
    #[error(transparent)]
    Lock(DataFolderLockError),
    /// Interrupted file exchanges must finish before the service reads settings or SQLite.
    #[error("the last restore could not be finished")]
    Restore(#[source] io::Error),
    /// The service log could not be installed.
    #[error("the service log could not be installed")]
    Log(#[source] tracing_subscriber::util::TryInitError),
    /// The hold on every process the service starts could not be set.
    #[error("the hold on the processes the service starts could not be set")]
    Containment(#[source] io::Error),
    /// The runtime or its stop request could not be made.
    #[error("the service's runtime could not start")]
    Runtime(#[source] io::Error),
    /// The run folder could not be resolved.
    #[error("the run folder could not be resolved")]
    RunFolder(#[source] io::Error),
    /// The service's own process could not be read.
    #[error("the service's own process could not be read")]
    ProcessIdentity(#[source] io::Error),
    /// The service's own program could not be found, which its crash monitor runs.
    #[error("the service's own program could not be found")]
    Program(#[source] io::Error),
    /// The folder of the links the service's modes run by could not be made.
    #[error("the program link folder {} could not be made", folder.display())]
    ProgramLinkFolder {
        /// The folder.
        folder: PathBuf,
        /// The system's refusal.
        #[source]
        source: io::Error,
    },
    /// A link one of the service's modes runs by is missing and could not be made.
    #[error("the program link {} could not be made", link.display())]
    ProgramLink {
        /// The link.
        link: PathBuf,
        /// The system's refusal.
        #[source]
        source: io::Error,
    },
    /// The desktop client's signature requirement could not be built.
    #[error("the desktop client's signature requirement could not be built")]
    CallerReader(#[source] CodeSignatureError),
    /// The daemon's start failed.
    #[error(transparent)]
    Start(Box<CleanupFailures<DaemonStartError, DaemonStopFailure>>),
}

/// How the service was started, which decides where its secrets can be kept.
pub(crate) enum ServiceStart {
    /// In the person's login session: the login agent, the app's child or a detached start.
    LoginSession,
    /// As the Mac's system service, which runs while the person is logged out and so cannot reach
    /// the login keychain.
    SystemService,
    /// Apart from the account it runs as, as a test of the program on a temporary home starts it:
    /// on its own home and endpoint, with secrets in the plain items file.
    Isolated(DaemonInstance),
}

impl ServiceStart {
    fn instance(&self) -> &DaemonInstance {
        match self {
            Self::LoginSession | Self::SystemService => &DaemonInstance::Account,
            Self::Isolated(instance) => instance,
        }
    }
}

/// Runs the service started as `start`: makes it its own responsible process, prepares the
/// process, then runs the daemon until its stop. Exits 0 once stopped, 1 with why in the service
/// log, or on standard error before the log is installed, when the start or a step of the stop
/// fails.
pub(crate) fn run_service(start: &ServiceStart) -> ExitCode {
    if let Err(code) = become_own_root() {
        return code;
    }
    match start_and_run(start) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            report_start_failure(&error);
            ExitCode::FAILURE
        }
    }
}

/// Refuses shared data roots and linked entries the isolated daemon writes to on startup.
/// The test harness creates and controls the private home and its contents.
pub(crate) fn check_isolated_data_folder(folder: &Path) -> io::Result<()> {
    match fs::symlink_metadata(folder) {
        Ok(_) => check_private_run_folder(folder).map_err(io::Error::other)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for path in [
        service_log_folder(folder),
        program_link_folder(folder),
        folder.join(CRASH_DUMPS_FOLDER_NAME),
    ] {
        match entry_identity(&path) {
            Ok(entry) if entry.is_folder => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "the isolated data folder entry {} is not a directory",
                        path.display()
                    ),
                ));
            }
        }
    }
    let database = Path::new(DAEMON_DATABASE_FILE_NAME);
    let companions = [
        WRITE_AHEAD_LOG_SUFFIX,
        SHARED_MEMORY_SUFFIX,
        ROLLBACK_JOURNAL_SUFFIX,
        FRESH_FILE_SUFFIX,
    ]
    .map(|suffix| sibling_path(database, suffix));
    let files = [
        Path::new(DAEMON_LOCK_FILE_NAME),
        Path::new(DAEMON_PROCESS_ID_FILE_NAME),
        database,
    ];
    for path in files
        .into_iter()
        .chain(companions.iter().map(PathBuf::as_path))
    {
        let is_private_file = match open_regular_file(folder, path)? {
            RegularFileOpen::Opened(file) => file_facts_of(&file)?.link_count == 1,
            RegularFileOpen::Gone => true,
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => false,
        };
        if !is_private_file {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the isolated data folder entry {} is not a private regular file",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

// Prepares the process and runs the daemon until its stop. Fails with what went wrong before the
// service log was installed; from then on a failure is logged and answers the failed exit.
fn start_and_run(start: &ServiceStart) -> Result<ExitCode, ServiceStartError> {
    restrict_library_search().map_err(ServiceStartError::LibrarySearch)?;
    let Some(_hold) = ServiceHold::take(start.instance()).map_err(|error| {
        if is_connection_name_taken(&error)
            && let Err(failure) = crate::daemon::service_status::record_name_taken(start.instance())
        {
            write_error_line(&format!(
                "could not record the service's start failure: {failure}"
            ));
        }
        ServiceStartError::ServiceHold(error)
    })?
    else {
        // The other task already claimed the account. A successful exit avoids a restart loop.
        return Ok(ExitCode::SUCCESS);
    };
    let folder = stable_working_folder();
    std::env::set_current_dir(&folder)
        .map_err(|source| ServiceStartError::WorkingFolder { folder, source })?;
    let home_folder = match start {
        ServiceStart::Isolated(instance) => instance.isolated_home().map(Path::to_path_buf),
        ServiceStart::LoginSession | ServiceStart::SystemService => std::env::home_dir(),
    }
    .ok_or(ServiceStartError::NoHome)?;
    let data_folder = data_folder(&home_folder);
    let folder_error = |source| ServiceStartError::DataFolder {
        folder: data_folder.clone(),
        source,
    };
    if matches!(start, ServiceStart::Isolated(_)) {
        check_isolated_data_folder(&data_folder).map_err(folder_error)?;
    }
    for name in [DAEMON_LOCK_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME] {
        check_restore_path(&data_folder, &data_folder.join(name)).map_err(folder_error)?;
    }
    create_missing_private_folders(&data_folder).map_err(folder_error)?;
    // Before the log opens, so a second start writes nothing to the first one's log.
    let data_folder_lock = DataFolderLock::take(&data_folder).map_err(|error| match error {
        DataFolderLockError::Held(held) => ServiceStartError::AlreadyRunning(held.into()),
        failure @ (DataFolderLockError::Lock { .. }
        | DataFolderLockError::RecordProcessId { .. }) => ServiceStartError::Lock(failure),
    })?;
    let log = open_service_log(&data_folder, io::stderr())
        .install()
        .map_err(ServiceStartError::Log)?;
    install_panic_hook(&data_folder, log.file_writer());
    if let Err(error) = sidekicks_platforms::service::service_started(start.instance()) {
        tracing::warn!(%error, "could not check the service login task");
    }
    let exit_code =
        run_daemon(start, home_folder, data_folder_lock, log.files()).unwrap_or_else(|error| {
            report_start_failure(&error);
            ExitCode::FAILURE
        });
    drop(log);
    Ok(exit_code)
}

// Prepares the memory and the process hold, then runs the daemon started as `start` on its runtime
// until its stop, writes the service log's last lines, and ends the runtime within what is left of
// the stop's drain bound. Fails with what went wrong before the daemon's start; from then on a
// failure is logged and answers the failed exit.
fn run_daemon(
    start: &ServiceStart,
    home_folder: PathBuf,
    data_folder_lock: DataFolderLock,
    service_log_files: ServiceLogFiles,
) -> Result<ExitCode, ServiceStartError> {
    if let Err(error) = turn_off_transparent_huge_pages() {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "transparent huge pages could not be turned off for the service"
        );
    }
    install_tree_sitter_allocator();
    // Read once here, so the monotonic clock's zero is the start.
    monotonic_ns_now();
    let taken_in_orphans =
        contain_daemon_descendants(start.instance()).map_err(ServiceStartError::Containment)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(RUNTIME_WORKER_THREADS)
        .enable_all()
        .build()
        .map_err(ServiceStartError::Runtime)?;
    let run_folder = start
        .instance()
        .run_folder()
        .map_err(ServiceStartError::RunFolder)?;
    let is_isolated = matches!(start, ServiceStart::Isolated(_));
    runtime
        .block_on(async {
            let mut files = crate::daemon::backup::distribution::Restore::default();
            let resolved = settle_restore(&mut files, &home_folder, is_isolated).await;
            let stopped = files.stop().await;
            resolved.and(stopped)
        })
        .map_err(ServiceStartError::Restore)?;
    let process_identity = process_identity(std::process::id())
        .map_err(ServiceStartError::ProcessIdentity)?
        .ok_or_else(|| {
            ServiceStartError::ProcessIdentity(io::Error::new(
                io::ErrorKind::NotFound,
                "the service's own process reads as ended",
            ))
        })?;
    let daemon_program = std::env::current_exe().map_err(ServiceStartError::Program)?;
    make_program_links(
        &daemon_program,
        &program_link_folder(&data_folder(&home_folder)),
    )?;
    let caller_process_reader =
        Arc::new(ProcessTableReader::for_this_program().map_err(ServiceStartError::CallerReader)?);
    let (base_environment, credential_store): (_, Arc<dyn CredentialStoreAccess>) = match start {
        ServiceStart::LoginSession | ServiceStart::SystemService => (
            ProviderBaseEnvironment::Capture,
            Arc::new(SystemCredentialStore {
                offer: secret_store_offer(),
            }),
        ),
        // The test's service keeps its secrets plain in its own items file, so no call reaches
        // the person's keychain.
        ServiceStart::Isolated(_) => {
            let mut environment = service_environment();
            let rules = PathRules::NATIVE;
            let home_name = rules.home_environment_name();
            let provider_names = ReservedEnvironmentNames::of_providers(PROVIDERS);
            environment.retain(|(name, _)| {
                let key = rules.environment_name_key(name);
                key != home_name
                    && !provider_names
                        .names()
                        .iter()
                        .any(|reserved| rules.environment_name_key(reserved) == key)
            });
            environment.push((
                home_name.to_owned(),
                home_folder.to_string_lossy().into_owned(),
            ));
            (
                ProviderBaseEnvironment::Given(Arc::from(environment)),
                Arc::new(PlainItemsFile),
            )
        }
    };
    let (exit_code, drain_started) = runtime.block_on(async {
        let mut stop_request = match StopRequest::listen() {
            Ok(stop_request) => stop_request,
            Err(error) => return Err(ServiceStartError::Runtime(error)),
        };
        let stop = CancellationToken::new();
        // Held until the stop has run, which on Windows lets the session end only then.
        let signals = tokio::spawn({
            let stop = stop.clone();
            async move {
                stop_request.requested().await;
                stop.cancel();
                stop_request
            }
        });
        // Boxed: the start's future holds every service it builds.
        let started = Box::pin(DaemonProcess::start(DaemonStartOptions {
            home_folder,
            data_folder_lock,
            run_folder,
            daemon_program,
            process_identity,
            version: this_build_release_version(),
            caller_process_reader,
            stop,
            base_environment,
            credential_store,
            runs_while_logged_out: matches!(start, ServiceStart::SystemService),
            is_isolated,
            service_log_files,
            // The isolated program serves fixtures that use the daemon without host providers.
            provider_registrations: if is_isolated {
                &[]
            } else {
                PROVIDER_REGISTRATIONS
            },
            taken_in_orphans: Some(taken_in_orphans),
        }))
        .await;
        let ran = match started {
            Ok(mut process) => {
                let reason = process.wait_for_stop().await;
                let drain_started = Instant::now();
                match process.stop(reason).await {
                    Ok(()) => {
                        tracing::info!("the background service stopped");
                        (ExitCode::SUCCESS, drain_started)
                    }
                    Err(failure) => {
                        tracing::error!(
                            error = &failure as &(dyn Error + 'static),
                            "the background service's stop failed"
                        );
                        (ExitCode::FAILURE, drain_started)
                    }
                }
            }
            Err(failure) => {
                report_start_failure(&ServiceStartError::Start(failure.failures));
                (ExitCode::FAILURE, failure.release_started)
            }
        };
        signals.abort();
        drop(signals.await);
        Ok(ran)
    })?;
    runtime.shutdown_timeout(DAEMON_STOP_DRAIN_BOUND.saturating_sub(drain_started.elapsed()));
    Ok(exit_code)
}

/// Makes the program links git, ssh and provider commands run. A missing link that cannot be
/// made fails the start. An existing one held by a running command stays until the next start.
pub(super) fn make_program_links(
    daemon_program: &Path,
    link_folder: &Path,
) -> Result<(), ServiceStartError> {
    create_missing_private_folders(link_folder).map_err(|source| {
        ServiceStartError::ProgramLinkFolder {
            folder: link_folder.to_path_buf(),
            source,
        }
    })?;
    for link in [
        git_askpass_program_path(link_folder),
        command_wrapper_program_path(link_folder),
        command_askpass_program_path(link_folder),
    ] {
        match link_program(daemon_program, &link) {
            Ok(()) => {}
            Err(ProgramLinkError::Missing(source)) => {
                return Err(ServiceStartError::ProgramLink { link, source });
            }
            Err(ProgramLinkError::Stale(error)) => tracing::warn!(
                link = %link.display(),
                error = &error as &(dyn Error + 'static),
                "a program link that opens another build or cannot be opened could not be made \
                 again; it is kept"
            ),
        }
    }
    Ok(())
}

// Says why the start failed: in the service log once it is installed, which also writes standard
// error, and otherwise on standard error alone.
fn report_start_failure(error: &ServiceStartError) {
    // A held data folder is the other daemon's; its log is not this start's to write.
    if let ServiceStartError::AlreadyRunning(held) = error {
        write_error_line(&held.to_string());
        return;
    }
    if tracing::dispatcher::has_been_set() {
        tracing::error!(
            error = error as &(dyn Error + 'static),
            "the background service could not start"
        );
        return;
    }
    let report = format!(
        "the background service could not start: {}",
        describe_error(error)
    );
    write_error_line(&report);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use rstest::rstest;
    use sidekicks_contracts::daemon::data::DAEMON_LOCK_FILE_NAME;
    use sidekicks_platforms::create_private_folder;
    use sidekicks_recovery::database_file::WRITE_AHEAD_LOG_SUFFIX;
    use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
    use sidekicks_store::database::sibling_path;

    use super::check_isolated_data_folder;

    #[rstest]
    #[case::lock(PathBuf::from(DAEMON_LOCK_FILE_NAME))]
    #[case::wal(sibling_path(Path::new(DAEMON_DATABASE_FILE_NAME), WRITE_AHEAD_LOG_SUFFIX))]
    fn an_isolated_data_folder_refuses_a_hard_link_to_another_store(#[case] leaf: PathBuf) {
        let root = tempfile::tempdir().expect("a scratch folder");
        let data = root.path().join("data");
        create_private_folder(&data).expect("the private data folder is made");
        let outside = root.path().join("outside");
        fs::write(&outside, b"another store's file").expect("the outside file is written");
        fs::hard_link(&outside, data.join(leaf)).expect("the fixture's hard link is made");

        let refusal = check_isolated_data_folder(&data).expect_err("the hard link is refused");

        assert_eq!(refusal.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&outside).expect("the outside file reads"),
            b"another store's file"
        );
    }
}
