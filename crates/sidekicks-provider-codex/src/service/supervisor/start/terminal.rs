//! The terminal service starts on the person's own Codex folder with terminal reach on.
//! Its first start settles every record a former daemon left. It joins the running service
//! that holds the home's link or one it points the link back at, draining the rest. A later
//! start reads only its own records. A stale link is cleared immediately before launch.
//! With a draining service holding the home's own socket, it launches beside it on a socket of its
//! own and moves the home's link there. It joins any independent listener as it is. When the
//! socket is free, it starts a lasting service under Codex's start lock with only the daemon's
//! exact commands trusted for this launch. A
//! planned restart's second service ends what its own ended process left before it starts again,
//! and points the home's link back at itself before it lets go of Codex's start lock.

use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_platforms::ProcessRecord;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading,
};
use sidekicks_provider::start_lock::check_and_clear_socket;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::privacy::LaunchSettings;
use crate::service::home::CodexServiceKind;
use crate::service::record::LockedServiceRecord;
use crate::service::socket_link::{is_listening, restore_socket_link};
use crate::service::start_lock::{CodexStartLock, take_codex_start_lock};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::socket_record_file;
use crate::service::supervisor::start::kept_records::{
    KeptRecordsOutcome, lock_record, on_record, reconcile_kept_records, retire_kept_record,
    settle_own_records,
};
use crate::service::supervisor::start::lasting_launch::{
    LaunchedLastingService, connect, launch_lasting_service, name_lasting_log_file,
    read_physical_socket,
};
use crate::service::supervisor::start::{
    StartFailure, StartedService, compose_launch, join_former_service, name_beside, start_failed,
    start_stood_down, take_start_lock,
};
use crate::service::trust::TerminalHooks;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::transport::socket::CodexDial;

/// A vacancy observed while holding the folder's records first, then Codex's own lock.
/// Both travel to the launch, so a joined socket cannot change hands in between.
pub(in super::super) struct TerminalVacancy {
    record: Arc<LockedServiceRecord>,
    start_lock: CodexStartLock,
}

impl TerminalVacancy {
    /// Checks a personal listener's departure without ever stopping that listener.
    pub(in super::super) async fn observe(service: &Arc<CodexService>) -> io::Result<Option<Self>> {
        if is_listening(service.socket_path()).await? {
            return Ok(None);
        }
        let file = socket_record_file(service, service.socket_path()).await?;
        let record = tokio::task::spawn_blocking(move || {
            let held = file.lock()?;
            Ok::<_, io::Error>(held.read()?.is_none().then_some(Arc::new(held)))
        })
        .await??;
        let Some(record) = record else {
            return Ok(None);
        };
        let start_lock = take_codex_start_lock(
            &service.home().codex_home,
            service.dependencies().startup_timeout,
        )
        .await?;
        let is_free = !is_listening(service.socket_path()).await?;
        Ok(is_free.then_some(Self { record, start_lock }))
    }
}

/// Bounds a cancellable step of a start. A dispatched native launch must finish recording
/// its process separately so a late failure can always hand it back to teardown.
pub(super) async fn while_starting<T>(
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Result<T, StartFailure>>,
) -> Result<T, StartFailure> {
    if Instant::now() >= deadline {
        return Err(start_failed(
            "The Codex service did not start in time.",
            io::Error::from(io::ErrorKind::TimedOut),
        ));
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(start_stood_down()),
        result = tokio::time::timeout_at(deadline, work) =>
            result.map_err(|cut| start_failed("The Codex service did not start in time.", cut))?,
    }
}

/// Starts the terminal service on the person's own Codex folder under the start ticket `launch`;
/// `cancel` stands the start down. A supplied `vacancy` holds both locks.
pub(super) async fn start_terminal_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    vacancy: Option<TerminalVacancy>,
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
        let inspecting = sidekicks_provider::wsl::inspect_socket(
            &dependencies.spawner,
            guest,
            &socket,
            Some((lock.into(), dependencies.startup_timeout)),
        );
        let (listening, reserved) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(start_stood_down()),
            result = tokio::time::timeout(dependencies.startup_timeout, inspecting) =>
                result.map_err(|cut| {
                    socket_unreached(io::Error::new(io::ErrorKind::TimedOut, cut))
                })?.map_err(socket_unreached)?,
        };
        if listening {
            let (connection, report) =
                connect(service, &socket, launch, CodexDial::Personal, None, cancel).await?;
            return join_listener(connection, report, executable, &socket).await;
        }
        let vacancy =
            reserved.ok_or_else(|| socket_unreached(io::ErrorKind::NotConnected.into()))?;
        return super::start_own_child_service(
            service,
            launch,
            cancel,
            executable,
            &LaunchSettings::default(),
            Some(vacancy),
        )
        .await;
    }
    if let Some(vacancy) = vacancy {
        return launch_terminal_service(
            service,
            launch,
            cancel,
            executable,
            vacancy.start_lock,
            &vacancy.record,
            &socket,
        )
        .await;
    }
    let record_file = socket_record_file(service, service.socket_path())
        .await
        .map_err(|error| start_failed("The Codex service's record could not be named.", error))?;
    let locked = lock_record(record_file).await?;
    let deadline = tokio::time::Instant::now() + dependencies.startup_timeout;
    // A planned restart's second service, on a socket of its own and a record of its own: the
    // first may still run beside it. Its crash restart first ends what its ended process left.
    if !service.socket.is_home_socket() {
        retire_kept_record(&locked, service.lasting_process().as_ref()).await?;
        let start_lock = take_start_lock(&codex_home, dependencies.startup_timeout).await?;
        return launch_terminal_service(
            service, launch, cancel, executable, start_lock, &locked, &socket,
        )
        .await;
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
            joining,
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
                joining,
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
            return Err(start_stood_down());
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
            let (connection, report) =
                connect(service, &socket, launch, CodexDial::Personal, None, cancel).await?;
            // An empty thread listing cannot exclude a new client or identify the process
            // a subsequent provider stop command would actually terminate.
            return join_listener(connection, report, executable, &socket).await;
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
    let (socket, beside) = name_beside(service, locked).await?;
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
    report: DriverCliVersionReport,
    executable: &ResolvedProviderExecutable,
    socket: &Path,
) -> Result<StartedService, StartFailure> {
    Ok(StartedService {
        credential: None,
        target: None,
        kind: CodexServiceKind::Joined,
        process: None,
        version: SpawnedProviderVersionReading::new(&executable.resolved_executable_path, report),
        physical_socket: if executable.guest.is_some() {
            socket.to_owned()
        } else {
            read_physical_socket(socket).await?
        },
        terminal: super::TerminalVerification::default(),
        telemetry_moved: false,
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
    let deadline = Instant::now() + service.dependencies().startup_timeout;
    let prepare = async {
        let mut overrides = service.launch_config_overrides();
        let hooks = TerminalHooks::prepare(service, &mut overrides).await?;
        let process_launch = compose_launch(
            service,
            executable,
            &LaunchSettings::default(),
            overrides,
            launch_socket,
        )
        .await?;
        let log_file = name_lasting_log_file(service).await?;
        if check_and_clear_socket(launch_socket, &start_lock, None)
            .await
            .map_err(socket_unreached)?
        {
            return Err(socket_unreached(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another service took the launch socket",
            )));
        }
        Ok((hooks, process_launch, log_file))
    };
    let (hooks, process_launch, log_file) = while_starting(cancel, deadline, prepare).await?;
    let LaunchedLastingService {
        process,
        connection,
        report,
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
        let terminal = hooks.confirm(&connection).await?;
        let version =
            SpawnedProviderVersionReading::new(&executable.resolved_executable_path, report);
        // Only a start that succeeded takes the link. A plain `codex` that waited on Codex's
        // start lock re-reads the link once it is free, so the link names this service first.
        let target = process
            .lasting_process()
            .expect("a lasting launch owns its process");
        if launch_socket != service.socket_path() {
            move_home_link_beside(service, locked, &start_lock, &physical_socket, target).await?;
        } else if service.holds_home_link() {
            restore_held_socket_link(service, &start_lock, &physical_socket, target).await;
        }
        // Held only for the seconds the start takes.
        drop(start_lock);
        Ok::<_, StartFailure>((version, terminal))
    };
    let trusted = while_starting(cancel, deadline, trusted).await;
    let earlier_record_file = Some(Box::new(earlier_record_file));
    match trusted {
        Ok((version, terminal)) => Ok(StartedService {
            credential: None,
            target: executable
                .selection
                .as_ref()
                .map(|selected| Arc::clone(&selected.target)),
            kind: CodexServiceKind::Terminal,
            process: Some(process),
            connection,
            version,
            physical_socket,
            terminal,
            telemetry_moved: false,
            earlier_record_file,
        }),
        // Its process is handed back with the name before the launch's, put back once it ends.
        Err(failure) => Err(StartFailure {
            error: failure.error,
            process: Some(Box::new(process)),
            earlier_record_file,
        }),
    }
}

// Moves the home's link off the draining service holding the home's own socket onto the service
// launched beside it, which then holds it. Fails as the move does.
async fn move_home_link_beside(
    service: &CodexService,
    locked: &Arc<LockedServiceRecord>,
    start_lock: &CodexStartLock,
    physical_socket: &Path,
    target: &ProcessRecord,
) -> Result<(), CodexError> {
    let moved = async {
        let home = service.socket.home_socket.clone();
        let draining = on_record(locked, move |locked| {
            let mut draining = Vec::new();
            for sibling in locked.others()? {
                if let Some(record) = sibling.read()?
                    && record.is_draining
                    && record.home_socket == home
                {
                    draining.push(record.process);
                }
            }
            Ok(draining)
        })
        .await?;
        restore_socket_link(
            start_lock,
            &service.socket.home_socket,
            physical_socket,
            target,
            draining.as_slice(),
        )
        .await
    };
    if !moved.await.map_err(|error| CodexError::Transport {
        detail: "The Codex folder's socket link could not be moved onto its service.".to_owned(),
        cause: Some(Box::new(error)),
    })? {
        return Err(CodexError::Transport {
            detail: "Another service took the Codex folder's socket.".to_owned(),
            cause: None,
        });
    }
    service.set_holds_home_link(true);
    Ok(())
}

// Points the home's link back at the restarted service that holds it, on `physical_socket`. A
// service answering on the link in its place, Codex's managed daemon in use, keeps it, and this
// service lets go of it; a failed move is reported, the service then unreached by a plain `codex`.
async fn restore_held_socket_link(
    service: &CodexService,
    start_lock: &CodexStartLock,
    physical_socket: &Path,
    target: &ProcessRecord,
) {
    match restore_socket_link(
        start_lock,
        &service.socket.home_socket,
        physical_socket,
        target,
        &[],
    )
    .await
    {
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
