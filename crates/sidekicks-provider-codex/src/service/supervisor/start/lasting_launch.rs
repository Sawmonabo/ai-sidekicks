//! A lasting service's launch and the connect every start dials: the process started on its log,
//! kept in its record as launched and, once it answers, with where its socket really is.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_platforms::read_socket_link;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::service_log::{
    RunningServiceLog, provider_home_key, provider_service_log_file,
};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::service::process::{CodexServiceExit, start_lasting_codex_service};
use crate::service::record::{LastingServiceRecord, LockedServiceRecord};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::{EarlierRecordFile, PublishedRecordFile};
use crate::service::supervisor::start::kept_records::on_record;
use crate::service::supervisor::start::{
    CodexServiceProcess, ServiceLaunch, StartFailure, start_failed,
};
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, open_codex_connection};
use crate::transport::socket::{CodexDial, dial_service};
use crate::version::CODEX_CLIENT_NAME;

/// A lasting service launched and answering on its socket, kept in its record: its process, the
/// daemon's connection and its `initialize` report, and where its socket really is.
pub(super) struct LaunchedLastingService {
    /// The process, kept in its record.
    pub(super) process: CodexServiceProcess,
    /// The daemon's connection.
    pub(super) connection: Arc<CodexAppServerConnection>,
    /// The service's answer to the connection's `initialize`.
    pub(super) report: DriverCliVersionReport,
    /// Where its socket really is.
    pub(super) physical_socket: PathBuf,
    /// The name its launch published its own over.
    pub(super) earlier_record_file: EarlierRecordFile,
}

/// Names the log every lasting service on `service`'s home writes and records it as the service's.
/// Fails when the log cannot be named.
pub(super) async fn name_lasting_log_file(
    service: &CodexService,
) -> Result<RunningServiceLog, StartFailure> {
    let folder = service.dependencies().logs_folder.clone();
    let home = service.home().codex_home.clone();
    let log_file = tokio::task::spawn_blocking(move || {
        provider_service_log_file(&folder, &DESCRIPTOR.provider_id(), &home)
    })
    .await
    .map_err(io::Error::other)
    .and_then(|file| file)
    .map_err(|error| start_failed("The Codex service's log could not be named.", error))?;
    let log_file = RunningServiceLog::starting(log_file);
    service.set_lasting_log_file(log_file.clone());
    Ok(log_file)
}

/// Launches `process_launch`, with its export tag and own telemetry token where it carries them, as
/// a lasting service writing `log_file` and keeping both, keeps its record, with that token and
/// tag, under
/// `locked`, published on `service` first, as launched and, once it answers on `launch_socket`
/// under the ticket `launch`, with where its socket really is; `cancel` stands the wait down.
/// Fails as the launch, the connect, the socket's read or a record's write does, a launched
/// process handed back for the start's teardown with the name published before, which that
/// teardown puts back once it stopped the process.
pub(super) async fn launch_lasting_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    process_launch: ServiceLaunch,
    log_file: &RunningServiceLog,
    locked: &Arc<LockedServiceRecord>,
    launch_socket: &Path,
) -> Result<LaunchedLastingService, StartFailure> {
    let lasting = start_lasting_codex_service(
        &service.dependencies().spawner,
        process_launch.process,
        process_launch.telemetry,
        log_file,
        cancel,
    )
    .await
    .map_err(|error| start_failed("The Codex service could not be started.", error))?;
    let record_file = locked.file().clone();
    // Published before the write, so a daemon stop under way leaves the record to this service.
    let published = PublishedRecordFile::publish(service, record_file.clone(), lasting.record());
    let mut launched = LastingServiceRecord::launched(
        lasting.record().clone(),
        service.socket.home_socket.clone(),
        lasting.kept_telemetry(),
    );
    launched.personal_home_key = Some(provider_home_key(&service.launch_personal_home()));
    launched.restrictions = process_launch.restrictions;
    let answered = launched.clone();
    if let Err(error) = on_record(locked, move |locked| locked.write(&launched)).await {
        return Err(StartFailure {
            error: record_unkept(error),
            process: Some(Box::new(CodexServiceProcess::Lasting {
                service: Arc::new(lasting),
                unpublished: Some(Arc::clone(locked)),
                record_file,
            })),
            earlier_record_file: Some(Box::new(published.hand_back())),
        });
    }
    let opened = connect(
        service,
        launch_socket,
        launch,
        CodexDial::Start(lasting.listener()),
        lasting.exited(),
        cancel,
    )
    .await;
    let process = CodexServiceProcess::Lasting {
        service: Arc::new(lasting),
        unpublished: None,
        record_file,
    };
    let kept = async {
        let (connection, report) = opened?;
        let sqlite = process_launch.sqlite.bind(service, &connection).await;
        service.remember_sqlite(sqlite.clone());
        let physical_socket = read_physical_socket(launch_socket).await?;
        // Kept under the same hold, so a later daemon finds the socket the service really holds.
        let answered = LastingServiceRecord {
            sqlite,
            physical_socket: Some(physical_socket.clone()),
            ..answered
        };
        on_record(locked, move |locked| locked.write(&answered))
            .await
            .map_err(record_unkept)?;
        Ok::<_, CodexError>((connection, report, physical_socket))
    }
    .await;
    match kept {
        Ok((connection, report, physical_socket)) => Ok(LaunchedLastingService {
            process,
            connection,
            report,
            physical_socket,
            earlier_record_file: published.hand_back(),
        }),
        Err(error) => Err(StartFailure {
            error,
            process: Some(Box::new(process)),
            earlier_record_file: Some(Box::new(published.hand_back())),
        }),
    }
}

// A record write that failed, which fails the start.
fn record_unkept(error: io::Error) -> CodexError {
    CodexError::Transport {
        detail: "The Codex service's record could not be kept.".to_owned(),
        cause: Some(Box::new(error)),
    }
}

/// A process observed to exit before the supervisor could adopt its connection.
#[derive(Debug, thiserror::Error)]
#[error("{0:?}")]
pub(in crate::service::supervisor) struct ExitBeforeAnswer(ProcessExit);

/// Dials the service's socket at `socket` under the ticket `dial` and opens the connection,
/// within the start's deadline and ended early by `exit`, the process's end, or `cancel`; a
/// connection to another process than the last one's begins a new reading of its settings.
/// Answers the connection and its `initialize` report.
pub(in crate::service::supervisor) async fn connect(
    service: &Arc<CodexService>,
    socket: &Path,
    dial: u64,
    target: CodexDial,
    exit: Option<CodexServiceExit>,
    cancel: &CancellationToken,
) -> Result<(Arc<CodexAppServerConnection>, DriverCliVersionReport), CodexError> {
    let dependencies = service.dependencies();
    let startup_timeout = dependencies.startup_timeout;
    let opening = async {
        let deadline = tokio::time::Instant::now() + startup_timeout;
        let (sender, receiver) = dial_service(socket, target, dependencies, cancel).await?;
        service.start_connection(sender.serving_process().cloned());
        open_codex_connection(
            sender,
            receiver,
            service.connection_handlers(dial),
            CODEX_CLIENT_NAME,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await
    };
    let ended = async {
        match exit {
            Some(exit) => exit.await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(super::start_stood_down().error),
        exit = ended.fuse() => Err(match exit {
            Ok(exit) => CodexError::Transport {
                detail: "The Codex service ended before it answered.".to_owned(),
                cause: Some(Box::new(ExitBeforeAnswer(exit))),
            },
            Err(error) => CodexError::Transport {
                detail: "The Codex service's exit could not be read.".to_owned(),
                cause: Some(Box::new(io::Error::new(error.kind(), error))),
            },
        }),
        // The handshake owns its remaining deadline. Preserve whether a request
        // was sent and went unanswered, distinct from never reaching a listener.
        opened = opening => opened.map(|(mut connection, report)| {
            connection.files = service.personal_files().as_ref().map(Arc::downgrade);
            (Arc::new(connection), report)
        }),
    }
}

/// Where the socket at `socket` really is: the link's target, or `socket` itself where it is no
/// link. Fails with the link's read error, since a socket recorded wrong leaves the home's link on
/// nothing later.
pub(in crate::service::supervisor) async fn read_physical_socket(
    socket: &Path,
) -> Result<PathBuf, CodexError> {
    let path = socket.to_owned();
    tokio::task::spawn_blocking(move || read_socket_link(&path))
        .await
        .map_err(io::Error::other)
        .and_then(|read| read)
        .map(|target| target.unwrap_or_else(|| socket.to_owned()))
        .map_err(|error| CodexError::Transport {
            detail: "Where the Codex service's socket really is could not be read.".to_owned(),
            cause: Some(Box::new(error)),
        })
}
