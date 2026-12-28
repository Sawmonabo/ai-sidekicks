//! Dispatch and adopt a child owned by the daemon, including a reserved guest terminal.

use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_provider::account::read_folder::PrivateSocket;
use sidekicks_provider::spawned_version::{
    ResolvedProviderExecutable, SpawnedProviderVersionReading,
};
use sidekicks_provider::wsl::{
    GuestDispatch, GuestLaunchSource, GuestSocket, GuestStart, GuestVacancy,
};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use super::lasting_launch::{connect, read_physical_socket};
use super::terminal::while_starting;
use super::{
    CodexServiceProcess, StartFailure, StartedService, compose_launch, hand_api_key, start_failed,
    start_stood_down,
};
use crate::privacy::LaunchSettings;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::{
    ChildLaunchFailure, CodexProcessLaunch, ManagedCodexService, UnconfirmedLaunch,
    start_managed_codex_service,
};
use crate::service::supervisor::{CodexService, CodexServiceDependencies, SERVICE_STOP_GRACE};
use crate::service::telemetry_switches::CodexLaunchTelemetry;
use crate::service::trust::{TerminalHooks, TerminalVerification};
use crate::transport::socket::CodexDial;

/// Each private socket belongs to one launch. A terminal retains its own reservation.
pub(in crate::service) enum ManagedSocket {
    /// The private directory on the daemon's disk.
    Native(Arc<PrivateSocket>),
    /// The live stream that created the directory on the guest's disk.
    Guest(Box<GuestSocket>),
    /// A terminal start under its existing lock.
    Terminal(Box<GuestVacancy>),
    /// An account or switching service with its own guest home.
    Home,
}

impl ManagedSocket {
    /// Reserve on the selected executable's disk. Refuse a lost guest channel.
    pub(in crate::service) async fn private(
        dependencies: &CodexServiceDependencies,
        executable: &ResolvedProviderExecutable,
    ) -> io::Result<Self> {
        match executable.guest.as_deref() {
            Some(guest) => Ok(Self::Guest(Box::new(
                GuestSocket::reserve(&dependencies.spawner, guest).await?,
            ))),
            None => PrivateSocket::create(&dependencies.data_folder)
                .await
                .map(Self::Native),
        }
    }

    /// The private address. A terminal uses its normal service socket.
    pub(in crate::service) fn path(&self) -> Option<&Path> {
        match self {
            Self::Native(socket) => Some(socket.path()),
            Self::Guest(socket) => Some(socket.path()),
            Self::Terminal(_) | Self::Home => None,
        }
    }
}

/// Start under the original ticket. A timeout cancels admission, but the caller must
/// still receive a dispatched child, a definite refusal or the outstanding stop receipt.
pub(in crate::service) async fn launch_child(
    dependencies: &CodexServiceDependencies,
    mut launch: CodexProcessLaunch,
    telemetry: Option<CodexLaunchTelemetry>,
    socket: ManagedSocket,
    deadline: Instant,
) -> Result<(ManagedCodexService, Option<GuestStart>), ChildLaunchFailure> {
    if Instant::now() >= deadline {
        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
    }
    let cancel = launch
        .cancel
        .as_ref()
        .map_or_default(CancellationToken::child_token);
    launch.cancel = Some(cancel.clone());
    let launching = async {
        let Some(guest) = launch.distribution.clone() else {
            let ManagedSocket::Native(socket) = socket else {
                return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
            };
            let child = start_managed_codex_service(
                &dependencies.spawner,
                &dependencies.child_records,
                launch,
                socket,
            )
            .await?;
            return Ok((child, None));
        };
        let folder = launch
            .check
            .as_ref()
            .and_then(|check| check.folders.private_read())
            .cloned();
        let mut sent = false;
        let mut progress = |step| sent = matches!(step, GuestDispatch::Sent);
        let started = if let ManagedSocket::Terminal(vacancy) = socket {
            vacancy
                .launch(launch.into_guest(), Some(&mut progress), cancel.cancelled())
                .await
                .map(|(child, reservation)| (child, Some(reservation)))
        } else {
            let source = match socket {
                ManagedSocket::Guest(socket) => GuestLaunchSource::Reserved(socket),
                ManagedSocket::Home => GuestLaunchSource::Spawner(&dependencies.spawner),
                ManagedSocket::Native(_) | ManagedSocket::Terminal(_) => {
                    return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
                }
            };
            launch
                .launch_guest(source, &guest, Some(&mut progress))
                .await
                .map(|child| (child, None))
        };
        let (child, reserved) = started.map_err(|error| ChildLaunchFailure {
            error,
            pending: sent.then_some(UnconfirmedLaunch::Guest(folder)),
        })?;
        Ok((ManagedCodexService::from_guest(child, telemetry), reserved))
    };
    tokio::pin!(launching);
    let mut result: Result<_, ChildLaunchFailure> = tokio::select! {
        biased;
        () = sleep_until(deadline) => {
            cancel.cancel();
            launching.await
        }
        result = &mut launching => result,
    };
    if let Err(failure) = &mut result
        && let Some(pending) = &failure.pending
        && matches!(
            timeout(SERVICE_STOP_GRACE, pending.settle()).await,
            Ok(Ok(()))
        )
    {
        failure.pending = None;
    }
    result
}

/// Start and dial a daemon child, handing an API-key account its key before it answers.
/// A failed connection leaves the original child with the runner for teardown.
pub(super) async fn start_own_child_service(
    service: &Arc<CodexService>,
    launch: u64,
    cancel: &CancellationToken,
    executable: &ResolvedProviderExecutable,
    settings: &LaunchSettings,
    vacancy: Option<GuestVacancy>,
) -> Result<StartedService, StartFailure> {
    let dependencies = service.dependencies();
    let deadline = Instant::now() + dependencies.startup_timeout;
    let terminal = vacancy.is_some();
    let prepare = async {
        let mut overrides = service.launch_config_overrides();
        let hooks = if terminal {
            Some(TerminalHooks::prepare(service, &mut overrides).await?)
        } else {
            None
        };
        let socket = match vacancy {
            Some(vacancy) => ManagedSocket::Terminal(Box::new(vacancy)),
            None if service.kind() != CodexServiceKind::Transient
                && matches!(
                    service.home().kind,
                    CodexHomeKind::Account(_)
                        | CodexHomeKind::ApiKeyAccount(_)
                        | CodexHomeKind::Switching
                ) =>
            {
                ManagedSocket::Home
            }
            None => ManagedSocket::private(dependencies, executable)
                .await
                .map_err(|error| start_failed("The Codex socket could not be prepared.", error))?,
        };
        let path = socket
            .path()
            .unwrap_or_else(|| service.socket_path())
            .to_owned();
        let command = compose_launch(service, executable, settings, overrides, &path).await?;
        Ok((command, hooks, socket, path))
    };
    let (mut command, hooks, socket, path) =
        while_starting(cancel, deadline, std::pin::pin!(prepare)).await?;
    command.process.cancel = Some(cancel.clone());
    if cancel.is_cancelled() {
        return Err(start_stood_down());
    }
    let (managed, reserved) = launch_child(
        dependencies,
        command.process,
        command.telemetry,
        socket,
        deadline,
    )
    .await
    .map_err(|failure| {
        let mut failed = if cancel.is_cancelled() {
            start_stood_down()
        } else if Instant::now() >= deadline {
            start_failed("The Codex service did not start in time.", failure.error)
        } else {
            start_failed("The Codex service could not be started.", failure.error)
        };
        failed.process = failure
            .pending
            .map(|pending| Box::new(CodexServiceProcess::Unconfirmed(pending)));
        failed
    })?;
    let target = CodexDial::Start(managed.listener());
    let exit = managed.exited();
    let process = Some(CodexServiceProcess::Managed(managed));
    let started = async {
        let (connection, report) =
            connect(service, &path, launch, target, Some(exit), cancel).await?;
        service.remember_sqlite(command.sqlite.bind(service, &connection).await);
        let version =
            SpawnedProviderVersionReading::new(&executable.resolved_executable_path, report);
        let verification = match hooks {
            Some(hooks) => hooks.confirm(&connection).await?,
            None => TerminalVerification::default(),
        };
        let physical_socket = if executable.guest.is_some() {
            path.clone()
        } else {
            read_physical_socket(&path).await?
        };
        if executable.guest.is_some()
            && service.kind() == CodexServiceKind::Transient
            && !service.uses_mounted_home()
            && matches!(service.home().kind, CodexHomeKind::Account(_))
        {
            dependencies
                .switching
                .hand_at_start(service, &connection, None)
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
        Ok::<_, StartFailure>((connection, version, physical_socket, verification))
    };
    let connected = while_starting(cancel, deadline, std::pin::pin!(started)).await;
    match connected {
        Ok((connection, version, physical_socket, verification)) => Ok(StartedService {
            credential: None,
            target: executable
                .selection
                .as_ref()
                .map(|selected| Arc::clone(&selected.target)),
            kind: if terminal {
                CodexServiceKind::Terminal
            } else {
                service.kind()
            },
            process,
            connection,
            version,
            physical_socket,
            terminal: verification,
            telemetry_moved: false,
            earlier_record_file: None,
        }),
        Err(failure) => Err(StartFailure {
            error: failure.error,
            process: process.map(Box::new),
            earlier_record_file: None,
        }),
    }
}
