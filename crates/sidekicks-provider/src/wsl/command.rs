//! Command discovery, installation and updates in the distribution's login environment.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{FileFacts, PathRules, ProgramStart, Spawner, windows_drive_mounts};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use super::{GuestHome, GuestInstall, GuestTarget, Request, user_home};
use crate::command_search::{CommandScope, ProviderCommandSearch, typed_command};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::driver::error_causes::ExecutableUnresolvable;
use crate::installation::{self, CheckedBuild, CommandTarget, InstallOutcome};
use crate::spawned_version::{
    ResolvedCommand, ResolvedProviderExecutable, resolve_provider_executable,
};

/// One selected file on the guest, sent over the private launch channel only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct GuestExecutable {
    /// The absolute program chosen by command discovery.
    pub(super) program: PathBuf,
    file: FileFacts,
}

impl GuestExecutable {
    /// Rechecks the path and its identity on the guest's blocking pool or spawner.
    pub(super) fn check(&self) -> io::Result<()> {
        if CommandScope::guest_launch_file(&self.program)? != self.file {
            return Err(io::Error::other("the provider program changed at launch"));
        }
        Ok(())
    }
}

// The configured build identifies the installation. Its launch may use a different executable.
#[derive(Serialize, Deserialize)]
pub(super) struct GuestBuild {
    requested_command: String,
    resolved_executable_path: PathBuf,
    selected: GuestExecutable,
    leading_arguments: Vec<PathBuf>,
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
/// A stopped distribution or server refuses a passive check with NotConnected.
pub async fn inspect(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderDescriptor,
    command: Option<&str>,
    check: CommandCheck<'_>,
) -> io::Result<CommandReading> {
    let request = Request::Inspect {
        provider: provider.provider_id(),
        command: command.map(str::to_owned),
        previous: match check {
            CommandCheck::Watch(target) => Some(Box::new(target.clone())),
            _ => None,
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
            .map_err(|failure| ExecutableUnresolvable {
                provider: provider.provider_id(),
                requested_command: failure.requested_command,
                is_typed_path: failure.is_typed_path,
                is_build_found: failure.is_build_found,
                cause: if failure.is_not_found {
                    io::Error::new(io::ErrorKind::NotFound, failure.detail)
                } else {
                    io::Error::other(failure.detail)
                },
            })?;
        Arc::make_mut(&mut self).selected = Some(build.selected.clone());
        Ok(ResolvedProviderExecutable {
            guest: Some(self),
            requested_command: build.requested_command,
            resolved_executable_path: build.resolved_executable_path,
            start: ProgramStart {
                program: build.selected.program,
                leading_arguments: build.leading_arguments,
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
    let build = match executable(spawner, provider, command, environment).await {
        Ok(build) => build,
        Err(DriverError::ExecutableUnresolvable(error)) => {
            return Ok(Err(GuestBuildFailure {
                requested_command: error.requested_command,
                is_typed_path: error.is_typed_path,
                is_build_found: error.is_build_found,
                is_not_found: error.cause.kind() == io::ErrorKind::NotFound,
                detail: error.cause.to_string(),
            }));
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    let selection = build.program;
    let build = build.executable;
    let prepare = provider.prepare_guest_folder;
    let native = provider.command.native_program;
    let worker = spawner.clone();
    let program = build.start.program;
    let selected = tokio::task::spawn_blocking(move || {
        let file = CommandScope::guest_launch_file(&program)?;
        selection.verify(&worker, native)?;
        if let Some(prepare_folder) = prepare {
            prepare_folder(&runtime.data)?;
        }
        Ok::<_, io::Error>(GuestExecutable { program, file })
    })
    .await??;
    Ok(Ok(GuestBuild {
        requested_command: build.requested_command,
        resolved_executable_path: build.resolved_executable_path,
        selected,
        leading_arguments: build.start.leading_arguments,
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
    let mut failure = None;
    for name in names {
        let resolved = resolve_provider_executable(
            &search,
            provider,
            name.to_owned(),
            environment.clone(),
            home,
        )
        .await;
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
    read_command(spawner, provider, command, None)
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
    let checked = installation::read_build(spawner, build, provider, user_home(&login)?).await?;
    Ok(CommandReading::Checked(Some(Box::new(checked))))
}

/// Runs the distribution's installer, waiting for its process tree to exit even on cancellation.
/// Automatic updates can use only an existing channel.
pub async fn run_installer(
    spawner: &Spawner,
    place: &WslPlace,
    install: GuestInstall,
    automatic: bool,
    stop: &CancellationToken,
) -> io::Result<InstallOutcome> {
    let request = Request::Install(install);
    // The open input stream distinguishes an active install from an explicit stop.
    let target = if automatic {
        GuestTarget::Running(place)
    } else {
        GuestTarget::Current(place)
    };
    let mut stream = target.open(spawner, &request).await?;
    tokio::select! {
        result = stream.read_reply() => return result,
        () = stop.cancelled() => stream.write_u8(0).await?,
    }
    stream.read_reply().await
}

pub(super) async fn execute(
    spawner: &Spawner,
    mut stream: WslStream,
    provider: &ProviderDescriptor,
    program: &str,
    arguments: &[String],
    overrides: Vec<(String, String)>,
    refresh: impl Future<Output = io::Result<()>> + Send,
) -> io::Result<()> {
    // An idle guest must not shut down halfway through replacing a build.
    let _hold = wsl::hold_guest_request();
    let login = wsl::guest_environment(spawner)?.snapshot();
    let data = &wsl::guest_folders(spawner)?.data;
    let mut environment = installation::installation_environment(&login, provider, data).await?;
    environment.retain(|(name, _)| !overrides.iter().any(|(key, _)| key == name));
    environment.extend(overrides);
    let stop = CancellationToken::new();
    let install = installation::run_installer(spawner, program, arguments, &environment, &stop);
    tokio::pin!(install);
    let output = tokio::select! {
        result = &mut install => result?,
        cancel = stream.read_u8() => {
            stop.cancel();
            let output = install.await?;
            cancel?;
            output
        }
    };
    if output.success {
        refresh.await?;
    }
    stream.reply(&output).await
}
