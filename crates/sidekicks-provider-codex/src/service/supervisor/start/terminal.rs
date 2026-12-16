//! The terminal service's start, on the person's own Codex folder with terminal reach on: it
//! clears a link that would block a plain `codex`; the service's first start then settles every
//! record a former daemon left, joining the running service that holds the home's link or one it
//! points the link back at and draining the rest, while a later start reads only its own records.
//! With a draining service holding the home's own socket, it launches beside it on a socket of its
//! own and moves the home's link there. It otherwise joins a service listening on the folder while
//! a conversation is loaded on it and stops it with Codex's own stop once none is, a stop Codex
//! refuses leaving it joined as it is with Codex's words reported, and then starts the lasting
//! service under Codex's start lock, taken after that stop, with the daemon's two hooks, trusted
//! before any conversation, while the daemon's program dispatches its hook mode. A
//! planned restart's second service ends what its own ended process left before it starts again,
//! and points the home's link back at itself before it lets go of Codex's start lock.

use std::io;
use std::path::Path;
use std::sync::Arc;

use serde_json::value::RawValue;
use sidekicks_platforms::replace_socket_link;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio_util::sync::CancellationToken;

use crate::service::command_line::{TerminalServiceHooks, read_terminal_service_hooks};
use crate::service::home::CodexServiceKind;
use crate::service::managed_daemon::stop_codex_managed_daemon;
use crate::service::record::LockedServiceRecord;
use crate::service::socket_link::{clear_blocking_socket_link, is_listening, restore_socket_link};
use crate::service::start_lock::CodexStartLock;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::socket_record_file;
use crate::service::supervisor::runner::report_stop_failed;
use crate::service::supervisor::start::kept_records::{
    KeptRecordsOutcome, lock_record, reconcile_kept_records, retire_kept_record, settle_own_records,
};
use crate::service::supervisor::start::lasting_launch::{
    LaunchedLastingService, connect, launch_lasting_service, name_lasting_log_file,
    read_physical_socket,
};
use crate::service::supervisor::start::{
    StartFailure, StartedService, compose_launch, join_former_service, name_beside,
    read_codex_loaded_threads, read_service_version, start_failed, take_start_lock,
};
use crate::service::trust::trust_codex_daemon_hooks;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::CodexSocketWait;

/// Starts the terminal service on the person's own Codex folder under the start ticket `launch`;
/// `cancel` stands the start down, and `start_lock` is Codex's start lock, taken once Codex's own
/// stop ended the managed daemon this start takes the place of.
pub(super) async fn start_terminal_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    start_lock: Option<CodexStartLock>,
) -> Result<StartedService, StartFailure> {
    let dependencies = service.dependencies();
    let codex_home = service.home().codex_home.clone();
    let socket = service.socket_path().to_owned();
    if let Some(guest) = &executable.guest {
        // A Windows file lock on a mounted path cannot serialize with Linux Codex.
        let linux_home = socket
            .parent()
            .and_then(Path::parent)
            .expect("the home socket is inside the control directory");
        let lock = sidekicks_platforms::PathRules::NATIVE
            .posix_form(&crate::service::start_lock::start_lock_path(linux_home));
        let (listening, _held) = sidekicks_provider::wsl::inspect_socket(
            &dependencies.spawner,
            &guest.place,
            &socket,
            Some((lock.into(), dependencies.startup_timeout)),
        )
        .await
        .map_err(socket_unreached)?;
        if listening {
            service.set_hook_commands(None);
            let (connection, reply) = connect(
                service,
                &socket,
                launch,
                CodexSocketWait::Never,
                None,
                cancel,
            )
            .await?;
            return join_listener(connection, &reply, executable, &socket).await;
        }
        let hooks = dependencies
            .dispatches_hook_mode
            .then(|| {
                crate::service::command_line::compose_daemon_hook_commands(
                    &guest.daemon_program,
                    (dependencies.session_shell_kind)(),
                )
            })
            .transpose()
            .map_err(|error| {
                start_failed("The daemon's hook commands could not be composed.", error)
            })?;
        service.set_hook_commands(hooks);
        return super::start_own_child_service(service, launch, cancel, executable).await;
    }
    let record_file = socket_record_file(service)
        .map_err(|error| start_failed("The Codex service's record could not be named.", error))?;
    let locked = lock_record(record_file).await?;
    let mut deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
    // A planned restart's second service, on a socket of its own and a record of its own: the
    // first may still run beside it. Its crash restart first ends what its ended process left.
    if !service.socket.is_home_socket() {
        retire_kept_record(&locked, &socket).await?;
        let start_lock = take_start_lock(&codex_home, dependencies.startup_timeout).await?;
        return launch_terminal_service(
            service, launch, cancel, executable, start_lock, &locked, &socket,
        )
        .await;
    }
    // Codex's managed daemon was stopped, and this start holds the lock taken after its stop.
    if let Some(start_lock) = start_lock {
        return launch_terminal_service(
            service, launch, cancel, executable, start_lock, &locked, &socket,
        )
        .await;
    }
    if let Err(error) = clear_blocking_socket_link(&socket).await {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            socket = %socket.display(),
            "the Codex folder's socket link could not be checked"
        );
    }
    // Only the service's first start finds again what a former daemon left; a later one, whose
    // process came up before, reads only its own records.
    let kept = if service.physical_socket().is_some() {
        settle_own_records(service, &locked, deadline).await?
    } else {
        reconcile_kept_records(service, &locked, deadline).await?
    };
    match kept {
        KeptRecordsOutcome::Join {
            lasting,
            telemetry,
            record_file,
            physical_socket,
        } => {
            return join_former_service(
                service,
                CodexServiceKind::Terminal,
                launch,
                cancel,
                executable,
                *lasting,
                telemetry,
                record_file,
                physical_socket,
            )
            .await;
        }
        KeptRecordsOutcome::LaunchBeside => {
            return launch_beside(service, launch, cancel, executable, &locked, deadline).await;
        }
        // On the home's own socket, the home's link is the one Codex makes there.
        KeptRecordsOutcome::LaunchOnHome => service.set_holds_home_link(false),
    }
    let start_lock = loop {
        if cancel.is_cancelled() {
            return Err(StartFailure::from(CodexError::Transport {
                detail: "The Codex service's start was stood down.".to_owned(),
                cause: None,
            }));
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(StartFailure::from(CodexError::Transport {
                detail: format!(
                    "The Codex folder's socket was not free within {:?} of the start.",
                    dependencies.startup_timeout
                ),
                cause: None,
            }));
        }
        if is_listening(&socket).await.map_err(socket_unreached)? {
            // Something answers that is not the daemon's: Codex's own managed daemon or another
            // service on the folder.
            let (connection, reply) = connect(
                service,
                &socket,
                launch,
                CodexSocketWait::Never,
                None,
                cancel,
            )
            .await?;
            if !read_codex_loaded_threads(&connection).await?.is_empty() {
                return join_listener(connection, &reply, executable, &socket).await;
            }
            // Codex's own stop takes Codex's start lock itself, so it runs before this start
            // takes that lock. A stop Codex refuses, as for a listener it does not manage,
            // leaves the listener joined as it is, Codex's words reported.
            let stopped = tokio::select! {
                () = cancel.cancelled() => {
                    return Err(StartFailure::from(CodexError::Transport {
                        detail: "The Codex service's start was stood down.".to_owned(),
                        cause: None,
                    }));
                }
                stopped = stop_codex_managed_daemon(
                    &dependencies.spawner,
                    &dependencies.data_folder,
                    executable,
                ) => stopped,
            };
            if let Err(error) = stopped {
                report_stop_failed(io::Error::other(error));
                return join_listener(connection, &reply, executable, &socket).await;
            }
            close_quietly(&connection).await;
            // The stop may take Codex's whole grace, so the start's wait counts from its end.
            deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
            continue;
        }
        let start_lock = take_start_lock(&codex_home, remaining).await?;
        // Codex's updater holds the lock across a restart of its own, so a service may listen
        // now: that is the managed daemon again.
        if is_listening(&socket).await.map_err(socket_unreached)? {
            drop(start_lock);
            continue;
        }
        break start_lock;
    };
    launch_terminal_service(
        service, launch, cancel, executable, start_lock, &locked, &socket,
    )
    .await
}

// With a draining service holding the home's own socket until its running replies finish,
// launches beside it on a socket of its own, its record kept beside the home's under the same
// hold, so nothing waits on the drain; the launch then moves the home's link onto it.
async fn launch_beside(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    locked: &Arc<LockedServiceRecord>,
    deadline: tokio::time::Instant,
) -> Result<StartedService, StartFailure> {
    let (socket, beside) = name_beside(service, locked)?;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let start_lock = take_start_lock(&service.home().codex_home, remaining).await?;
    launch_terminal_service(
        service, launch, cancel, executable, start_lock, &beside, &socket,
    )
    .await
}

// A service already listening on the folder's socket, joined as it is.
async fn join_listener(
    connection: Arc<CodexAppServerConnection>,
    reply: &RawValue,
    executable: &ResolvedProviderExecutable,
    socket: &Path,
) -> Result<StartedService, StartFailure> {
    Ok(StartedService {
        kind: CodexServiceKind::Joined,
        process: None,
        version: read_service_version(reply, executable)?,
        physical_socket: if executable.guest.is_some() {
            socket.to_owned()
        } else {
            read_physical_socket(socket).await?
        },
        is_restart_owed: false,
        connection,
        earlier_record_file: None,
    })
}

// Launches the lasting service on `launch_socket` under Codex's start lock and the record's, keeps
// its record, and lets go of the start lock once it listens, the home's link moved onto a service
// launched beside a draining one and pointed back at a service that holds it; its hooks, while the
// daemon runs any, are trusted before any conversation.
pub(super) async fn launch_terminal_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    start_lock: CodexStartLock,
    locked: &Arc<LockedServiceRecord>,
    launch_socket: &Path,
) -> Result<StartedService, StartFailure> {
    let dependencies = service.dependencies();
    // Codex's managed daemon may have left a link to its ended socket.
    if let Err(error) = clear_blocking_socket_link(service.socket_path()).await {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "the Codex folder's socket link could not be checked"
        );
    }
    let hook_commands = match read_terminal_service_hooks(
        dependencies.dispatches_hook_mode,
        (dependencies.session_shell_kind)(),
    )
    .map_err(|error| start_failed("The daemon's hook commands could not be composed.", error))?
    {
        TerminalServiceHooks::NoHooks => None,
        TerminalServiceHooks::Daemon(hook_commands) => Some(hook_commands),
        TerminalServiceHooks::ProgramReplaced => {
            return Err(StartFailure::from(CodexError::Transport {
                detail: "The daemon's own program was replaced, so its hooks cannot run it."
                    .to_owned(),
                cause: None,
            }));
        }
    };
    service.set_hook_commands(hook_commands.clone());
    let mut overrides = service.launch_config_overrides();
    if let Some(hook_commands) = &hook_commands {
        overrides.extend(hook_commands.config_overrides());
    }
    let process_launch = compose_launch(service, executable, overrides, launch_socket).await?;
    // A start stood down before its launch launches nothing.
    if cancel.is_cancelled() {
        return Err(StartFailure::from(CodexError::Transport {
            detail: "The Codex service's start was stood down.".to_owned(),
            cause: None,
        }));
    }
    let log_file = name_lasting_log_file(service)?;
    let LaunchedLastingService {
        process,
        connection,
        reply,
        physical_socket,
        earlier_record_file,
    } = launch_lasting_service(
        service,
        launch,
        cancel,
        process_launch,
        &log_file,
        locked,
        launch_socket,
    )
    .await?;
    let trusted = async {
        if let Some(hook_commands) = &hook_commands {
            trust_codex_daemon_hooks(&connection, hook_commands).await?;
        }
        let version = read_service_version(&reply, executable)?;
        // Only a start that succeeded takes the link. A plain `codex` that waited on Codex's
        // start lock re-reads the link once it is free, so the link names this service first.
        if launch_socket != service.socket_path() {
            move_home_link_beside(service, &physical_socket).await?;
        } else if service.holds_home_link() {
            restore_held_socket_link(service, &physical_socket).await;
        }
        // Held only for the seconds the start takes.
        drop(start_lock);
        Ok::<_, CodexError>(version)
    }
    .await;
    let earlier_record_file = Some(Box::new(earlier_record_file));
    match trusted {
        Ok(version) => Ok(StartedService {
            kind: CodexServiceKind::Terminal,
            process: Some(process),
            connection,
            version,
            physical_socket,
            is_restart_owed: false,
            earlier_record_file,
        }),
        // Its process is handed back with the name before the launch's, put back once it ends.
        Err(error) => Err(StartFailure {
            error,
            process: Some(Box::new(process)),
            earlier_record_file,
        }),
    }
}

// Moves the home's link off the draining service holding the home's own socket onto the service
// launched beside it, which then holds it. Fails as the move does.
async fn move_home_link_beside(
    service: &CodexService,
    physical_socket: &Path,
) -> Result<(), CodexError> {
    let home_socket = service.socket.home_socket.clone();
    let target = physical_socket.to_owned();
    tokio::task::spawn_blocking(move || replace_socket_link(&home_socket, &target))
        .await
        .map_err(io::Error::other)
        .and_then(|moved| moved)
        .map_err(|error| CodexError::Transport {
            detail: "The Codex folder's socket link could not be moved onto its service."
                .to_owned(),
            cause: Some(Box::new(error)),
        })?;
    service.set_holds_home_link(true);
    Ok(())
}

// Points the home's link back at the restarted service that holds it, on `physical_socket`. A
// service answering on the link in its place, Codex's managed daemon in use, keeps it, and this
// service lets go of it; a failed move is reported, the service then unreached by a plain `codex`.
async fn restore_held_socket_link(service: &CodexService, physical_socket: &Path) {
    match restore_socket_link(&service.socket.home_socket, physical_socket, &[]).await {
        Ok(true) => {}
        Ok(false) => service.set_holds_home_link(false),
        Err(error) => CodexTransportDiagnostic::HomeLinkRestoreFailed {
            provider_account_id: service.provider_account_id(),
            error: Box::new(error),
        }
        .report(),
    }
}

// A failure to reach the folder's socket other than nothing listening there, which fails the
// start.
fn socket_unreached(error: io::Error) -> StartFailure {
    start_failed("The Codex folder's socket could not be reached.", error)
}

// Closes a connection the start no longer needs; a failed close is logged.
async fn close_quietly(connection: &CodexAppServerConnection) {
    if let Err(error) = connection.close().await {
        tracing::debug!(
            error = &error as &(dyn std::error::Error + 'static),
            "a Codex connection the start let go of did not close cleanly"
        );
    }
}
