//! The terminal service's table as the daemon's start builds it: its shells' startup folders in
//! the run folder, the start's orphan registry, the providers' environment names and command
//! capture, and the three reads and writes the table calls out to, each a change of a shell's
//! holder appended to its session's log, a session's working folder, and what a shell takes from
//! the machine's settings file and its project.

use std::path::PathBuf;
use std::sync::Arc;

use crate::daemon::process::session_services::SessionServices;
use futures::FutureExt as _;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::control::TerminalControlChangedPayload;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_shell::control_lease::LeaseBroadcast;
use sidekicks_shell::integration::injection::SHELL_STARTUP_FOLDER_NAME;
use sidekicks_shell::integration::injection::{ShellStartupError, prepare_shell_startup_folders};
use sidekicks_shell::orphan::guard::OrphanGuard;
use sidekicks_shell::table::{
    ReadSessionWorkingFolder, ReadShellSettings, ShellSettings, ShellTable, ShellTableDeps,
};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_terminal::CommandLine;
use sidekicks_workspace::working_folder::{
    ProjectEnvironmentReadError, WorkingFolderReadError, read_project_environment_rows,
    read_working_folder,
};
use tokio::runtime::Handle;

use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::providers::Providers;

pub(super) mod restart;

/// What the shell table is built from.
pub(crate) struct ShellTableStart<'start> {
    /// Terminal and provider ownership are scoped to these session services.
    pub(crate) session: &'start SessionServices,
    /// This machine's own device id, which a run's hold names.
    pub(crate) machine_device_id: DeviceId,
    /// The daemon's one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The machine's settings file.
    pub(crate) settings: Arc<MachineSettingsFile>,
    /// The current login environment.
    pub(crate) base_environment: sidekicks_platforms::LoginEnvironment,
    /// The providers: the names a person's row may not set, the variable each reads as the
    /// screen-reader switch, and the command capture their ports register.
    pub(crate) providers: &'start Providers,
    /// The daemon's run folder, where the shells' startup folders go.
    pub(crate) run_folder: PathBuf,
    /// The record of every child of the daemon, which the start opened over the data folder.
    pub(crate) orphan_guard: Arc<OrphanGuard>,
    /// The daemon's own program, whose `shell` mode starts every shell.
    pub(crate) daemon_program: PathBuf,
    /// The service's own release version, which each shell's terminal names.
    pub(crate) release_version: ReleaseVersion,
}

/// Why the shell table could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ShellTableStartError {
    /// The daemon's program path is not UTF-8, so no shell's start can name it.
    #[error("the daemon's program path {} is not UTF-8", path.display())]
    ShellModeProgram {
        /// The program's path.
        path: PathBuf,
    },
    /// The shells' startup folders could not be prepared.
    #[error("the shells' startup folders could not be prepared")]
    StartupFolders(#[source] ShellStartupError),
    /// The blocking task preparing the startup folders ended before it finished.
    #[error("the shells' startup folders' preparation ended before it finished")]
    StartupFoldersInterrupted(#[source] tokio::task::JoinError),
}

// Why a shell's read of its session failed: the session's own refusal, or a fault.
#[derive(Debug, thiserror::Error)]
enum ShellSessionReadError {
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    #[error("the read pool did not run the read")]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    ProjectRows(#[from] ProjectEnvironmentReadError),
}

/// Builds the shell table from `start`, holding no shell. Fails when the daemon's program cannot
/// be named or the startup folders cannot be prepared. Runs inside the daemon's runtime.
pub(crate) async fn build_shell_table(
    start: ShellTableStart<'_>,
) -> Result<ShellTable, ShellTableStartError> {
    let ShellTableStart {
        session,
        machine_device_id,
        reads,
        settings,
        base_environment,
        providers,
        run_folder,
        orphan_guard,
        daemon_program,
        release_version,
    } = start;
    let shell_mode = shell_mode(daemon_program)?;
    let startup_folder = run_folder.join(SHELL_STARTUP_FOLDER_NAME);
    let startup_folders =
        tokio::task::spawn_blocking(move || prepare_shell_startup_folders(&startup_folder))
            .await
            .map_err(ShellTableStartError::StartupFoldersInterrupted)?
            .map_err(ShellTableStartError::StartupFolders)?;
    let registry = &providers.registry;
    let screen_reader_environment_names = registry
        .drivers()
        .flat_map(|(provider, _)| {
            registry
                .descriptor(provider)
                .expect("a provider the registry lists has a descriptor")
                .screen_reader_environment_names()
        })
        .copied()
        .collect();
    let owners = Arc::downgrade(&session.provider_sessions);
    let idle = Arc::downgrade(&session.idle_sleep);
    Ok(ShellTable::new(ShellTableDeps {
        terminals: Arc::clone(&session.terminals),
        continue_in_terminal: Some(Arc::new(move |id, binding, folder, open| {
            let owners = owners.upgrade();
            let idle = idle.upgrade();
            async move {
                let owners = owners.ok_or(HandlerError::Canceled)?;
                let idle = idle.ok_or(HandlerError::Canceled)?;
                owners
                    .continue_in_terminal(&idle, id, binding, folder, open)
                    .await
            }
            .boxed()
        })),
        machine_device_id,
        release_version: release_version.as_str().to_owned(),
        append_control_change: append_control_change(Arc::clone(&session.appender)),
        read_working_folder: read_session_working_folder(Arc::clone(&reads)),
        read_shell_settings: read_shell_settings(reads, settings),
        base_environment,
        reserved_names: Arc::clone(&providers.reserved_names),
        screen_reader_environment_names,
        startup_folders,
        command_capture: Arc::clone(&providers.ports.command_capture),
        shell_mode,
        orphan_guard,
        runtime: Handle::current(),
    }))
}

impl From<ShellSessionReadError> for HandlerError {
    fn from(error: ShellSessionReadError) -> Self {
        match error {
            ShellSessionReadError::Folder(WorkingFolderReadError::Refused(refusal)) => {
                Self::Refused(refusal)
            }
            error @ (ShellSessionReadError::Folder(WorkingFolderReadError::Database(_))
            | ShellSessionReadError::Pool(_)
            | ShellSessionReadError::ProjectRows(_)) => Self::Internal(Box::new(error)),
        }
    }
}

/// Names the daemon's shell mode. Fails if the executable path is not text.
pub(super) fn shell_mode(daemon_program: PathBuf) -> Result<CommandLine, ShellTableStartError> {
    let program = daemon_program
        .into_os_string()
        .into_string()
        .map_err(|path| ShellTableStartError::ShellModeProgram { path: path.into() })?;
    Ok(sidekicks_shell::mode::command(program))
}

// Appends each change of a shell's holder to its session's log; a failed append fails the change,
// which the lease then undoes.
fn append_control_change(appender: Arc<SessionEventAppender>) -> LeaseBroadcast {
    Arc::new(move |change: TerminalControlChangedPayload| {
        let appender = Arc::clone(&appender);
        async move {
            let session_id = session_of(&change);
            let draft = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::TerminalControlChanged(change),
            )
            .map_err(|error| append_failure("drafted", error))?;
            appender
                .append(draft, SessionEventLinkage::default())
                .await
                .map_err(|error| append_failure("appended", error))?;
            Ok::<(), DomainError>(())
        }
        .boxed()
    })
}

fn append_failure(
    step: &'static str,
    error: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> DomainError {
    DomainError::new(
        format!("the shell's change of holder could not be {step}"),
        RefusalCode::SystemInternalError,
    )
    .with_source(error)
}

fn session_of(change: &TerminalControlChangedPayload) -> SessionId {
    match change {
        TerminalControlChangedPayload::Taken { session_id, .. }
        | TerminalControlChangedPayload::TakenByForce { session_id, .. }
        | TerminalControlChangedPayload::AutoReleasedDisconnect { session_id, .. }
        | TerminalControlChangedPayload::AutoReleasedPaneClosed { session_id, .. }
        | TerminalControlChangedPayload::AutoReleasedCommandEnded { session_id, .. }
        | TerminalControlChangedPayload::AutoReleasedRunIdle { session_id, .. } => *session_id,
    }
}

fn read_session_working_folder(reads: Arc<DatabaseReadPool>) -> ReadSessionWorkingFolder {
    Arc::new(move |session_id: SessionId| {
        let reads = Arc::clone(&reads);
        async move {
            reads
                .read(ReadLength::Short, move |connection| {
                    read_working_folder(connection, &session_id)
                        .map_err(ShellSessionReadError::from)
                })
                .await
                .map_err(HandlerError::from)
        }
        .boxed()
    })
}

// Reads what a shell takes at its start: the machine's screen-reader switch and `Every project`
// rows, and the rows of the project the session's repository belongs to, none outside a project.
fn read_shell_settings(
    reads: Arc<DatabaseReadPool>,
    settings: Arc<MachineSettingsFile>,
) -> ReadShellSettings {
    Arc::new(move |session_id: SessionId| {
        let reads = Arc::clone(&reads);
        let settings = Arc::clone(&settings);
        async move {
            let project_rows = reads
                .read(ReadLength::Short, move |connection| {
                    // An open reserves a table slot before this read. A transfer checks
                    // those reservations again after its durable admission freeze.
                    if !sidekicks_store::events::session::ownership::writable(
                        connection, session_id,
                    )
                    .map_err(WorkingFolderReadError::from)?
                    {
                        return Err(ShellSessionReadError::Folder(
                            WorkingFolderReadError::Refused(DomainError::new(
                                "Open the terminal on the computer running this session",
                                RefusalCode::SessionChangeRefused,
                            )),
                        ));
                    }
                    let folder = read_working_folder(connection, &session_id)?;
                    Ok::<_, ShellSessionReadError>(read_project_environment_rows(
                        connection, &folder,
                    )?)
                })
                .await
                .map_err(HandlerError::from)?;
            let reading = settings.read().await?;
            Ok::<_, HandlerError>(ShellSettings {
                is_screen_reader_mode_on: reading.settings.screen_reader_mode,
                every_project_rows: reading.settings.environment_rows,
                project_rows,
            })
        }
        .boxed()
    })
}
