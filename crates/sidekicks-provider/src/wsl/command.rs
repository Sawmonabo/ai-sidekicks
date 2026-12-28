//! Command discovery, installation and updates in the distribution's login environment.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{FileFacts, PathRules, ProgramStart, Spawner, windows_drive_mounts};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{GuestHome, GuestInstall, GuestTarget, Request, user_home};
use crate::command_search::{CommandPurpose, CommandScope, ProviderCommandSearch, typed_command};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::driver::error_causes::ExecutableUnresolvable;
use crate::installation::{self, CheckedBuild, CommandTarget, InstallOutcome};
use crate::spawned_version::{
    LaunchSelection, ResolvedCommand, ResolvedProviderExecutable, resolve_command,
};

/// The executable and any script it must receive, sent over the private launch channel only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct GuestExecutable {
    /// The absolute program chosen by command discovery.
    program: PathBuf,
    file: FileFacts,
    script: Option<(String, FileFacts)>,
}

impl GuestExecutable {
    /// The host and guest must both keep the interpreter paired with its selected script.
    pub(super) fn matches(&self, launch: &super::process::GuestCommand) -> bool {
        self.program.as_os_str() == launch.program.as_os_str()
            && self
                .script
                .as_ref()
                .is_none_or(|(script, _)| launch.arguments.first() == Some(script))
    }

    /// Rechecks the path and its identity on the guest's blocking pool or spawner.
    pub(super) fn check(&self) -> io::Result<()> {
        if CommandScope::guest_launch_file(&self.program)? != self.file {
            return Err(io::Error::other("the provider program changed at launch"));
        }
        if let Some((script, file)) = &self.script
            && CommandScope::guest_launch_file(std::path::Path::new(script))? != *file
        {
            return Err(io::Error::other("the provider script changed at launch"));
        }
        Ok(())
    }
}

// The configured build identifies the installation. Its launch may use a different executable.
#[derive(Serialize, Deserialize)]
pub(super) struct GuestBuild {
    target: CommandTarget,
    requested_command: String,
    selected: GuestExecutable,
    environment: Vec<(String, String)>,
}

// A launch failure must retain the distribution's path rules and whether the
// launcher was found even when its native program could not start.
#[derive(Serialize, Deserialize)]
pub(super) struct GuestBuildFailure {
    requested_command: String,
    is_typed_path: bool,
    is_build_found: bool,
    is_not_found: bool,
    detail: String,
}

impl GuestBuildFailure {
    fn into_error(self, provider: &ProviderDescriptor) -> ExecutableUnresolvable {
        ExecutableUnresolvable {
            provider: provider.provider_id(),
            requested_command: self.requested_command,
            is_typed_path: self.is_typed_path,
            is_build_found: self.is_build_found,
            cause: if self.is_not_found {
                io::Error::new(io::ErrorKind::NotFound, self.detail)
            } else {
                io::Error::other(self.detail)
            },
        }
    }
}

// Keep the launcher's identity and typed path on a lookup failure. A transport
// failure cannot say anything about an installation.
fn guest_result<T>(result: Result<T, DriverError>) -> io::Result<Result<T, GuestBuildFailure>> {
    match result {
        Ok(build) => Ok(Ok(build)),
        Err(DriverError::ExecutableUnresolvable(error)) => Ok(Err(GuestBuildFailure {
            requested_command: error.requested_command,
            is_typed_path: error.is_typed_path,
            is_build_found: error.is_build_found,
            is_not_found: error.cause.kind() == io::ErrorKind::NotFound,
            detail: error.cause.to_string(),
        })),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// A stopped server leaves command discovery to the real start.
pub(crate) async fn check_command(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderDescriptor,
    command: Option<String>,
) -> Result<(), DriverError> {
    let request = Request::CheckCommand {
        provider: provider.provider_id(),
        command,
    };
    let checked: Option<Result<(), GuestBuildFailure>> =
        wsl::request_if_running(spawner, place, &request)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
    if let Some(checked) = checked {
        checked.map_err(|failure| failure.into_error(provider))?;
    }
    Ok(())
}

/// Check the distribution's launchers without starting a probe or preparing a folder.
pub(super) async fn runnable(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
) -> io::Result<Result<(), GuestBuildFailure>> {
    guest_result(resolve(spawner, provider, command, None).await.map(drop))
}

/// Which startup the caller of a command check permits.
#[derive(Clone, Copy)]
pub enum CommandCheck<'a> {
    /// A person asked to check this particular command.
    Requested,
    /// The Providers page can start a server in a distribution that is already running.
    RunningDistribution,
    /// A scheduled or watched check needs an existing server.
    RunningServer,
    /// Only read a new version for a changed target, without starting its server.
    Watch(&'a CommandTarget),
}

/// A completed guest inspection. Transport failures never count as observations.
#[derive(Serialize, Deserialize)]
pub enum CommandReading {
    /// A watched command still names the same file.
    Unchanged,
    /// The installed version or a confirmed absence.
    Checked(Option<Box<CheckedBuild>>),
    /// The guest reached the command but could not determine its version.
    Failed(String),
}

impl CommandReading {
    /// Takes a full reading. A watch must handle an unchanged file separately.
    pub fn into_build(self) -> io::Result<Option<CheckedBuild>> {
        match self {
            Self::Checked(build) => Ok(build.map(|build| *build)),
            Self::Failed(detail) => Err(io::Error::other(detail)),
            Self::Unchanged => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// Checks only this distribution and separates a command failure from a lost channel.
/// A stopped distribution or server refuses a passive check with `NotConnected`.
pub async fn inspect(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderDescriptor,
    command: Option<&str>,
    check: CommandCheck<'_>,
    cloud: Option<installation::CheckedCloud>,
) -> io::Result<CommandReading> {
    let request = Request::Inspect {
        provider: provider.provider_id(),
        command: command.map(str::to_owned),
        cloud: cloud.map(Box::new),
        previous: match check {
            CommandCheck::Watch(target) => Some(Box::new(target.clone())),
            CommandCheck::Requested
            | CommandCheck::RunningDistribution
            | CommandCheck::RunningServer => None,
        },
    };
    let policy = match check {
        CommandCheck::Requested => wsl::LaunchPolicy::AllowBoot,
        CommandCheck::RunningDistribution => wsl::LaunchPolicy::RunningOnly,
        CommandCheck::RunningServer | CommandCheck::Watch(_) => {
            return GuestTarget::Running(place).request(spawner, &request).await;
        }
    };
    wsl::request_for_check(spawner, place, &request, policy).await
}

impl GuestHome {
    /// Refreshes the command for a retained home before a new launch. The original selection
    /// keeps its storage, account and permission to start the distribution.
    pub async fn with_current_command(
        self: &Arc<Self>,
        search: &ProviderCommandSearch,
        provider: &ProviderDescriptor,
    ) -> Result<Arc<Self>, DriverError> {
        let place = Place::Wsl(self.place.clone());
        let command = search
            .override_for(&provider.provider_id(), Some(&place))
            .await?;
        let mut home = Arc::clone(self);
        if self.command != command {
            let updated = Arc::make_mut(&mut home);
            updated.command = command;
            updated.selected = None;
        }
        Ok(home)
    }

    /// Resolves this distribution's provider command without applying Windows path rules.
    pub async fn resolve_build(
        mut self: Arc<Self>,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        environment: &[(String, String)],
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let request = Request::Resolve {
            roots: self.roots(),
            provider: provider.provider_id(),
            command: self.command.clone(),
        };
        let read = async {
            let mut stream = GuestTarget::Selected(&self).open(spawner, &request).await?;
            stream.read_reply::<()>().await?;
            stream.reply(environment).await?;
            stream
                .read_reply::<Result<GuestBuild, GuestBuildFailure>>()
                .await
        };
        let build = read
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .map_err(|failure| failure.into_error(provider))?;
        Arc::make_mut(&mut self).selected = Some(build.selected.clone());
        Ok(ResolvedProviderExecutable {
            guest: Some(self),
            requested_command: build.requested_command,
            resolved_executable_path: build.target.resolved_path.clone(),
            selection: Some(LaunchSelection {
                target: Arc::new(build.target),
                native: None,
            }),
            start: ProgramStart {
                program: build.selected.program,
                leading_arguments: build
                    .selected
                    .script
                    .into_iter()
                    .map(|(script, _)| PathBuf::from(script))
                    .collect(),
            },
            environment: build.environment,
        })
    }
}

/// Prepares the launch in the distribution, checking any program behind the configured
/// launcher against the same drive policy as the launcher itself.
pub(super) async fn launch_build(
    spawner: &Spawner,
    runtime: wsl::GuestFolders,
    provider: &ProviderDescriptor,
    command: Option<String>,
    environment: Vec<(String, String)>,
) -> io::Result<Result<GuestBuild, GuestBuildFailure>> {
    let build = match guest_result(executable(spawner, provider, command, environment).await)? {
        Ok(build) => build,
        Err(failure) => return Ok(Err(failure)),
    };
    let target = CommandTarget::capture(&build)?;
    let selection = build.program;
    let build = build.executable;
    let prepare = provider.prepare_guest_folder;
    let native = provider.command.native_program;
    let worker = spawner.clone();
    let ProgramStart {
        program,
        leading_arguments,
    } = build.start;
    let selected = tokio::task::spawn_blocking(move || {
        let file = CommandScope::guest_launch_file(&program)?;
        // A Linux script with an env-node shebang contributes one leading argument.
        let script = match leading_arguments.as_slice() {
            [] => None,
            [path] => Some((
                path.to_str().ok_or(io::ErrorKind::InvalidData)?.to_owned(),
                CommandScope::guest_launch_file(path)?,
            )),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        selection.verify(&worker, native)?;
        if let Some(prepare_folder) = prepare {
            prepare_folder(&runtime.data)?;
        }
        Ok::<_, io::Error>(GuestExecutable {
            program,
            file,
            script,
        })
    })
    .await??;
    Ok(Ok(GuestBuild {
        target,
        requested_command: build.requested_command,
        selected,
        environment: build.environment,
    }))
}

/// Resolves the distribution's provider executable, excluding programs on Windows drives.
pub async fn executable(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
    environment: Vec<(String, String)>,
) -> Result<ResolvedCommand, DriverError> {
    resolve(spawner, provider, command, Some(environment)).await
}

async fn resolve(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
    environment: Option<Vec<(String, String)>>,
) -> Result<ResolvedCommand, DriverError> {
    let command = command
        .map(|name| typed_command(&provider.provider_id(), name))
        .transpose()?;
    let names = match (
        provider.command_lookup(PathRules::Posix),
        command.as_deref(),
    ) {
        (None, _) => Vec::new(),
        (Some(_), Some(name)) => vec![name],
        (Some(lookup), None) => lookup.names.to_vec(),
    };
    if names.is_empty() {
        return Err(crate::spawned_version::unresolvable(
            &provider.provider_id(),
            provider.id.to_owned(),
            io::ErrorKind::NotFound.into(),
            false,
        ));
    }
    let mounts = tokio::task::spawn_blocking(windows_drive_mounts)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let data = wsl::guest_folders(spawner)
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .data
        .clone();
    let login = wsl::guest_environment(spawner)
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .snapshot();
    let home = user_home(&login).map_err(|error| DriverError::Internal(Box::new(error)))?;
    let search = ProviderCommandSearch::guest(spawner.clone(), data, mounts, Arc::clone(&login));
    let purpose = environment.map_or_else(
        || CommandPurpose::Admission(Arc::clone(&login)),
        CommandPurpose::Select,
    );
    let mut failure = None;
    for name in names {
        let resolved =
            resolve_command(&search, provider, name.to_owned(), purpose.clone(), home).await;
        match resolved {
            Ok(build) => return Ok(build),
            Err(DriverError::ExecutableUnresolvable(error)) => {
                if failure.is_none() || error.is_build_found {
                    failure = Some(DriverError::ExecutableUnresolvable(error));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(failure.expect("at least one command failed to resolve"))
}

/// Reads the provider's installed version using the distribution's own login environment.
pub async fn read_build(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
) -> io::Result<Option<CheckedBuild>> {
    read_command(spawner, provider, command, None, None)
        .await?
        .into_build()
}

/// Resolves the configured path in the guest before starting a version read.
/// Fails when the path is invalid or the guest cannot inspect the installation.
pub(super) async fn read_command(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
    previous: Option<&CommandTarget>,
    cloud: Option<installation::CheckedCloud>,
) -> io::Result<CommandReading> {
    let login = wsl::guest_environment(spawner)?.snapshot();
    let data = &wsl::guest_folders(spawner)?.data;
    let environment = installation::installation_environment(&login, provider, data).await?;
    let build = match executable(spawner, provider, command, environment).await {
        Ok(build) => build,
        Err(DriverError::ExecutableUnresolvable(error))
            if !error.is_build_found && error.cause.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(CommandReading::Checked(None));
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    if let Some(previous) = previous
        && CommandTarget::read(spawner, &build, provider).await? == *previous
    {
        return Ok(CommandReading::Unchanged);
    }
    let checked =
        installation::read_build(spawner, build, provider, user_home(&login)?, data, cloud).await?;
    Ok(CommandReading::Checked(Some(Box::new(checked))))
}

/// Runs the distribution's installer, waiting for its process tree to exit even on cancellation.
/// Every update requires a live channel and a host grant at the end of the guest queue.
pub async fn run_installer(
    spawner: &Spawner,
    place: &WslPlace,
    install: GuestInstall,
    permit: impl FnOnce() -> bool + Send,
    stop: &CancellationToken,
) -> io::Result<InstallOutcome> {
    let update = install.update.is_some();
    let request = Request::Install(install);
    let target = if update {
        GuestTarget::Running(place)
    } else {
        GuestTarget::Current(place)
    };
    // Opening ends with the request's last frame byte. Before that point cancellation
    // can abandon discovery. After it, keep the stream and await guest cleanup below.
    let mut stream = tokio::select! {
        biased;
        () = stop.cancelled() => {
            if update {
                return Err(installation::UpdateGuard::withdrawn());
            }
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Canceled."));
        }
        opened = target.open(spawner, &request) => opened?,
    };
    if update {
        // A false reply confirms withdrawal. A failed check, lost reply or timeout
        // must reach the job even though the guest has no grant to launch.
        let check = tokio::time::timeout(wsl::CALL_DEADLINE, stream.read_reply::<bool>());
        let ready = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(installation::UpdateGuard::withdrawn()),
            reply = check => reply??,
        };
        if !ready || !permit() || stop.is_cancelled() {
            return Err(installation::UpdateGuard::withdrawn());
        }
        stream.write_u8(1).await?;
    }
    let outcome: Option<InstallOutcome> = tokio::select! {
        result = stream.read_reply() => result?,
        () = stop.cancelled() => {
            stream.write_u8(0).await?;
            stream.read_reply().await?
        },
    };
    outcome.ok_or_else(installation::UpdateGuard::withdrawn)
}

/// The guest spawner requests a single grant once the launch leaves its queue.
pub(super) type PendingGrant = oneshot::Receiver<oneshot::Sender<()>>;

/// Dropping either side before the grant withdraws the launch.
pub(super) fn queued_grant() -> (PendingGrant, BoxFuture<'static, io::Result<()>>) {
    let (ready, pending) = oneshot::channel();
    let check = Box::pin(async move {
        let (grant, granted) = oneshot::channel();
        ready
            .send(grant)
            .map_err(|_unused_grant| io::ErrorKind::Interrupted)?;
        granted
            .await
            .map_err(|closed| io::Error::new(io::ErrorKind::Interrupted, closed))
    });
    (pending, check)
}

pub(super) async fn execute(
    spawner: &Spawner,
    mut stream: WslStream,
    provider: &'static ProviderDescriptor,
    request: GuestInstall,
    refresh: impl Future<Output = io::Result<()>> + Send,
) -> io::Result<()> {
    // An idle guest must not shut down halfway through replacing a build.
    let _hold = wsl::hold_guest_request();
    let login = wsl::guest_environment(spawner)?.snapshot();
    let data = &wsl::guest_folders(spawner)?.data;
    let environment = installation::installation_environment(&login, provider, data).await?;
    let stop = CancellationToken::new();
    let (pending, grant) = request.update.as_ref().map(|_| queued_grant()).unzip();
    let captured = wsl::guest_environment(spawner)?.clone();
    let checked_login = Arc::clone(&login);
    let update = match request.update {
        Some(guard) => Some(installation::UpdateLaunch {
            descriptor: provider,
            home: user_home(&login)?,
            data,
            guard: *guard,
            permit: Box::new(move || Arc::ptr_eq(&captured.snapshot(), &checked_login)),
            grant,
        }),
        None => None,
    };
    let is_update = update.is_some();
    let install = installation::run_installer(
        spawner,
        &request.program,
        &request.arguments,
        &environment,
        &request.environment,
        update,
        &stop,
    );
    tokio::pin!(install);
    if let Some(pending) = pending {
        // A failed policy check can drop the ready sender before the spawner
        // delivers the result. Only the installer knows why the check ended.
        let grant = tokio::select! {
            Ok(grant) = pending => grant,
            result = &mut install => return match result {
                Err(error) if installation::UpdateGuard::was_withdrawn(&error) => {
                    stream.reply(&false).await
                }
                Err(error) => Err(error),
                Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            },
            _ = stream.read_u8() => return Err(io::ErrorKind::Interrupted.into()),
        };
        tokio::time::timeout(wsl::CALL_DEADLINE, async {
            stream.reply(&true).await?;
            if stream.read_u8().await? != 1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            grant
                .send(())
                .map_err(|()| io::Error::from(io::ErrorKind::Interrupted))
        })
        .await??;
    }
    let result = tokio::select! {
        result = &mut install => result,
        cancel = stream.read_u8() => {
            stop.cancel();
            let output = install.await;
            cancel?;
            output
        }
    };
    let output = match result {
        Err(error) if is_update && installation::UpdateGuard::was_withdrawn(&error) => {
            return stream.reply(&None::<InstallOutcome>).await;
        }
        other => other?,
    };
    if output.success {
        refresh.await?;
    }
    stream.reply(&Some(output)).await
}
