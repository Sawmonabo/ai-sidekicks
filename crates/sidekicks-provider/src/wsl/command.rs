//! Command discovery, installation and updates in the distribution's login environment.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{PathRules, Spawner, windows_drive_mounts};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use super::{GuestHome, Request, user_home};
use crate::command_search::{ProviderCommandSearch, list_command_folders};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::installation::{self, CheckedBuild, InstallOutcome};
use crate::spawn_environment::remove_environment_names;
use crate::spawned_version::{ResolvedProviderExecutable, resolve_provider_executable};

/// Checks only this distribution. An absent command answers None.
pub async fn inspect(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderDescriptor,
    command: Option<&str>,
) -> io::Result<Option<CheckedBuild>> {
    let request = Request::Inspect {
        provider: provider.provider_id(),
        command: command.map(str::to_owned),
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        wsl::request(spawner, place, &request),
    )
    .await?
}

impl GuestHome {
    /// Resolves this distribution's provider command without applying Windows path rules.
    pub async fn resolve_build(
        self: &Arc<Self>,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        environment: &[(String, String)],
        version_arguments: Vec<String>,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let request = Request::Resolve {
            provider: provider.provider_id(),
            command: self.command.clone(),
            version_arguments,
        };
        type Build = (String, PathBuf, Vec<(String, String)>);
        let read = async {
            let mut stream = wsl::open(spawner, &self.place, &request).await?;
            stream.reply(environment).await?;
            stream.read_reply::<Option<Build>>().await
        };
        let Some((requested_command, path, environment)) = read
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
        else {
            let name = self.command.clone().unwrap_or_else(|| {
                provider
                    .command_lookup(PathRules::Posix)
                    .and_then(|lookup| lookup.names.first().copied())
                    .unwrap_or(provider.provider_id().as_str())
                    .to_owned()
            });
            return Err(crate::spawned_version::unresolvable(
                &provider.provider_id(),
                name,
                io::ErrorKind::NotFound.into(),
                false,
            ));
        };
        Ok(ResolvedProviderExecutable {
            guest: Some(Arc::clone(self)),
            requested_command,
            resolved_executable_path: path.clone(),
            start: sidekicks_platforms::ProgramStart {
                program: path,
                leading_arguments: Vec::new(),
            },
            environment,
        })
    }
}

/// Resolves the distribution's provider executable, excluding programs on Windows drives.
pub async fn executable(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
    environment: Vec<(String, String)>,
    version_arguments: &[String],
) -> io::Result<Option<ResolvedProviderExecutable>> {
    let Some(lookup) = provider.command_lookup(PathRules::Posix) else {
        return Ok(None);
    };
    let search = ProviderCommandSearch::new(spawner.clone());
    let names = match command.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => vec![name],
        None => lookup.names.to_vec(),
    };
    let mounts = tokio::task::spawn_blocking(windows_drive_mounts).await??;
    for name in names {
        let folders = list_command_folders(provider, user_home(&environment)?, &environment);
        let resolved = resolve_provider_executable(
            &search,
            &provider.provider_id(),
            name.to_owned(),
            environment.clone(),
            folders,
            version_arguments,
        )
        .await;
        match resolved {
            Ok(build) => {
                if !mounts
                    .iter()
                    .any(|mount| build.resolved_executable_path.starts_with(mount))
                {
                    return Ok(Some(build));
                }
            }
            Err(DriverError::ExecutableUnresolvable(_)) => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    Ok(None)
}

fn installation_environment(
    login: &[(String, String)],
    provider: &ProviderDescriptor,
) -> Vec<(String, String)> {
    let mut environment = login.to_vec();
    for names in [
        provider.withheld_environment_names,
        provider.credential_home_environment_names,
    ] {
        remove_environment_names(&mut environment, names, PathRules::Posix);
    }
    environment
}

/// Reads the provider's installed version using the distribution's own login environment.
pub async fn read_build(
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    command: Option<String>,
) -> io::Result<Option<CheckedBuild>> {
    let login = wsl::guest_environment(spawner)?.snapshot();
    let environment = installation_environment(&login, provider);
    let Some(build) = executable(spawner, provider, command, environment, &[]).await? else {
        return Ok(None);
    };
    installation::read_build(spawner, build, provider, user_home(&login)?, &login)
        .await
        .map(Some)
}

/// Runs the distribution's installer, waiting for its process tree to exit even on cancellation.
pub async fn run_installer(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderId,
    program: &str,
    arguments: &[String],
    environment: &[(String, String)],
    stop: &CancellationToken,
) -> io::Result<InstallOutcome> {
    let request = Request::Install {
        provider: provider.clone(),
        program: program.to_owned(),
        arguments: arguments.to_vec(),
        environment: environment.to_vec(),
    };
    // The open input stream distinguishes an active install from an explicit stop.
    let mut stream = wsl::open(spawner, place, &request).await?;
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
    let login = wsl::guest_environment(spawner)?.snapshot();
    let mut environment = installation_environment(&login, provider);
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
