//! A command check and an installer both run where their provider lives.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::install::PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN;
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::{
    PathRules, Spawner, check_private_run_folder, find_executables, read_child_exit, real_path,
};
use sidekicks_std::child_run::{ChildCleanup, run_child_to_end};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::{OutputTail, read_output_chunks};
use tokio_util::sync::CancellationToken;

use super::{CheckedCloud, CommandTarget, UpdateReading, UpdateSource};
use crate::account::read_folder::ReadFolder;
use crate::cloud::{CloudCommands, CloudHelp};
use crate::command_search::version::{
    VersionProgram, command_home, runtime_environment, version_arguments,
};
use crate::command_search::{CommandScope, VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::params_and_results::DriverCliVersionReport;
use crate::driver::install_table::ProviderUpdateCommand;
use crate::program_run::{ProgramRunRequest, program_command, resolved_command};
use crate::spawn_environment::{place_folder_first_on_search_path, remove_environment_names};
use crate::spawned_version::{ResolvedCommand, parse_cli_version_report};

/// The build found by a check, with its filesystem identity and printed version.
#[derive(Serialize, Deserialize)]
pub struct CheckedBuild {
    /// The entry the command resolved to.
    pub target: CommandTarget,
    /// Selected links, launcher and execution files for this check's local or guest watch.
    pub watch_paths: Vec<PathBuf>,
    /// Operations confirmed by this build, absent when help was unavailable.
    pub cloud_commands: Option<CloudCommands>,
    version_output: Option<ProviderVersion>,
    // Native lookup may prepend the service's PATH. Guests use their login PATH.
    #[serde(skip)]
    lookup_path: Option<String>,
    folder: Option<String>,
    /// How to check and update the installed command in this place.
    pub update: UpdateReading,
}

impl CheckedBuild {
    /// Keep the exact lookup and route that supplied this installation reading.
    pub fn into_update(self, version: Option<ProviderVersion>, automatic: bool) -> UpdateGuard {
        UpdateGuard {
            target: self.target,
            version,
            automatic,
            policy: self.update,
            lookup_path: self.lookup_path,
            folder: self.folder,
        }
    }

    /// Only the selected driver's label can identify a version in the command output.
    pub fn version_report(&self, descriptor: &ProviderDescriptor) -> DriverCliVersionReport {
        parse_cli_version_report(
            descriptor,
            self.version_output.as_ref().map(ProviderVersion::as_str),
        )
    }
}

impl CommandTarget {
    /// Reads the exact target of a resolved build without running it.
    pub async fn read(
        spawner: &Spawner,
        selected: &ResolvedCommand,
        descriptor: &ProviderDescriptor,
    ) -> io::Result<Self> {
        let program = std::sync::Arc::clone(&selected.program);
        let worker = spawner.clone();
        let native = descriptor.command.native_program;
        tokio::task::spawn_blocking(move || program.verify(&worker, native)).await??;
        Self::capture(selected)
    }

    /// Capture the selection before the launch takes ownership. Dispatch rechecks its files.
    pub(crate) fn capture(selected: &ResolvedCommand) -> io::Result<Self> {
        Ok(Self {
            command_path: selected.program.candidate.clone(),
            resolved_path: selected.executable.resolved_executable_path.clone(),
            execution: selected.program.execution()?,
        })
    }
}

/// Keeps the person's profile for checks and updates, excluding the driver's withheld variables
/// and daemon-managed folders. Fails if a profile's location cannot be resolved.
pub async fn installation_environment(
    login: &[(String, String)],
    descriptor: &ProviderDescriptor,
    data: &Path,
) -> io::Result<Vec<(String, String)>> {
    let rules = PathRules::NATIVE;
    let mut environment = login.to_vec();
    remove_environment_names(
        &mut environment,
        descriptor.withheld_environment_names,
        rules,
    );
    for &name in descriptor.credential_home_environment_names {
        let Some(folder) = rules
            .environment_value(login, name)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if UpdateSource::is_managed_native_profile(data, Path::new(folder)).await? {
            remove_environment_names(&mut environment, &[name], rules);
        }
    }
    Ok(environment)
}

/// Checks one resolved command without opening a provider session.
pub async fn read_build(
    spawner: &Spawner,
    selected: ResolvedCommand,
    descriptor: &ProviderDescriptor,
    home: &Path,
    data: &Path,
    previous: Option<CheckedCloud>,
) -> io::Result<CheckedBuild> {
    let target = CommandTarget::capture(&selected)?;
    let program = selected.program;
    let build = selected.executable;
    let lookup_path = program.lookup_path();
    let watch_paths = program.watch_paths();
    let folder = program.folder.clone();
    let arguments = version_arguments(&(descriptor.command.version_arguments)());
    let output = inspect_output(
        spawner,
        &program,
        descriptor,
        build.environment.clone(),
        arguments,
    )
    .await?;
    let version = parse_cli_version_report(descriptor, std::str::from_utf8(&output).ok());
    let cloud_commands = if let Some(prior) =
        previous.filter(|prior| prior.target == target && prior.version == version.raw_version)
    {
        prior.commands
    } else if let Some(read) = descriptor.command.cloud_help {
        let help = |topic: Option<&str>| {
            let mut args: Vec<OsString> = (descriptor.command.version_arguments)()
                .into_iter()
                .map(OsString::from)
                .collect();
            args.extend(topic.map(OsString::from));
            args.push("--help".into());
            inspect_output(
                spawner,
                &program,
                descriptor,
                build.environment.clone(),
                args,
            )
        };
        let inspect = async {
            let root = String::from_utf8(help(None).await?).map_err(io::Error::other)?;
            match read(&root) {
                CloudHelp::Known(commands) => Ok(commands),
                CloudHelp::Topic { name, read } => {
                    let detail =
                        String::from_utf8(help(Some(name)).await?).map_err(io::Error::other)?;
                    Ok::<_, io::Error>(read(&detail))
                }
            }
        };
        match inspect.await {
            Ok(commands) => Some(commands),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    provider = descriptor.id,
                    "the installed command's cloud help could not be read"
                );
                None
            }
        }
    } else {
        None
    };
    let native = descriptor.command.native_program;
    let update = UpdateReading::read(
        descriptor,
        UpdateSource {
            spawner,
            command_path: &target.command_path,
            path: &target.resolved_path,
            version: version.parsed_version.as_deref(),
            login: &build.environment,
            home,
            data,
        },
        &target,
        &program.start.program,
    )
    .await;
    let worker = spawner.clone();
    tokio::task::spawn_blocking(move || program.verify(&worker, native)).await??;
    Ok(CheckedBuild {
        target,
        watch_paths,
        lookup_path,
        update,
        folder,
        cloud_commands,
        version_output: version.raw_version,
    })
}

async fn inspect_output(
    spawner: &Spawner,
    program: &Arc<VersionProgram>,
    descriptor: &ProviderDescriptor,
    mut environment: Vec<(String, String)>,
    arguments: Vec<OsString>,
) -> io::Result<Vec<u8>> {
    let worker = spawner.clone();
    let queued = Arc::clone(program);
    let native = descriptor.command.native_program;
    let output = run_child_to_end(
        spawner,
        move || {
            let start =
                queued.launch(&CommandScope::at_launch(&worker)?, &mut environment, native)?;
            let command = resolved_command(&start, arguments, environment, None);
            queued.verify(&worker, native)?;
            Ok(command)
        },
        None,
        VERSION_READ_DEADLINE,
        VERSION_OUTPUT_BOUND,
        None,
    )
    .await
    .map_err(io::Error::other)?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "The command reported {}.",
            output.status
        )));
    }
    Ok(output.stdout)
}

/// The command that must still match before an installer can update it.
#[derive(Serialize, Deserialize)]
pub struct UpdateGuard {
    target: CommandTarget,
    version: Option<ProviderVersion>,
    automatic: bool,
    policy: UpdateReading,
    folder: Option<String>,
    #[serde(skip)]
    lookup_path: Option<String>,
}

/// A queued update and the authority that grants its final dispatch.
pub struct UpdateLaunch<'a> {
    /// The selected provider in the place that runs the command.
    pub descriptor: &'static ProviderDescriptor,
    /// The person's home in this place.
    pub home: &'a Path,
    /// The managed account root to exclude in this place.
    pub data: &'a Path,
    /// The original command and policy.
    pub guard: UpdateGuard,
    /// A final local authorization after all asynchronous reads.
    pub permit: Box<dyn FnOnce() -> bool + Send>,
    /// One final grant from the host when a guest is doing the work.
    pub grant: Option<BoxFuture<'static, io::Result<()>>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the queued update was withdrawn before dispatch")]
struct Withdrawn;

impl UpdateGuard {
    /// An installer refused before dispatch can safely relinquish its grant.
    pub(crate) fn withdrawn() -> io::Error {
        io::Error::new(io::ErrorKind::Interrupted, Withdrawn)
    }

    /// A normal I/O interruption after dispatch cannot prove the installer stayed idle.
    pub fn was_withdrawn(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Withdrawn>)
    }

    fn prepare(
        &self,
        worker: &Spawner,
        descriptor: &ProviderDescriptor,
        environment: &mut Vec<(String, String)>,
    ) -> io::Result<Option<sidekicks_platforms::ProgramStart>> {
        let scope = CommandScope::at_launch(worker)?;
        let candidate = &self.target.command_path;
        let changed = Self::withdrawn;
        let path = scope.target(candidate)?.ok_or_else(changed)?;
        if path != self.target.resolved_path {
            return Err(changed());
        }
        if let Some(folder) = &self.folder {
            place_folder_first_on_search_path(environment, folder, PathRules::NATIVE);
        }
        let mut runtime = runtime_environment(environment);
        if let Some(path) = &self.lookup_path {
            remove_environment_names(&mut runtime, &["PATH"], PathRules::NATIVE);
            runtime.push(("PATH".to_owned(), path.clone()));
        }
        let native = descriptor.command.native_program;
        let program = VersionProgram::select(
            &scope,
            candidate,
            &path,
            runtime,
            self.folder.as_deref(),
            native,
        )?
        .ok_or_else(changed)?;
        if program.execution()? != self.target.execution {
            return Err(changed());
        }
        let lookup = descriptor
            .command_lookup(PathRules::NATIVE)
            .ok_or(io::ErrorKind::Unsupported)?;
        if matches!(
            self.policy.entry(lookup).command,
            ProviderUpdateCommand::OwnCommand(_)
        ) {
            let start = program.launch(&scope, environment, native)?;
            if let Some(installer) = &self.policy.installer {
                installer.verify(&scope, environment)?;
                installer.check_package_path(
                    descriptor.command.read_update,
                    &start.program,
                    environment,
                )?;
            }
            return Ok(Some(start));
        }
        Ok(None)
    }
}

/// How the installer exited and the end of what it printed.
#[derive(Serialize, Deserialize)]
pub struct InstallOutcome {
    /// Whether the process returned success. The next check verifies the install.
    pub success: bool,
    /// A bounded, redacted tail for the failed install.
    pub tail: String,
}

/// Runs a noninteractive installer to completion. Dropping the future ends its whole process tree.
pub async fn run_installer(
    spawner: &Spawner,
    program: &str,
    arguments: &[String],
    environment: &[(String, String)],
    overrides: &[(String, String)],
    update: Option<UpdateLaunch<'_>>,
    stop: &CancellationToken,
) -> io::Result<InstallOutcome> {
    let program = program.to_owned();
    let arguments = arguments.iter().map(Into::into).collect();
    let mut environment = environment.to_vec();
    // A package update must see exactly the manager settings used for ownership.
    // Isolate only the provider's home, where it may load PATH overrides and find
    // a separate managed daemon. Standalone updates retain their own settings.
    let package_data = update
        .as_ref()
        .filter(|update| update.guard.policy.installer.is_some())
        .map(|update| update.data);
    let private_home = match package_data {
        Some(data) => Some(command_home(spawner, data).await?),
        None => None,
    };
    let private = private_home.is_some();
    let (verify, target) = match update {
        Some(UpdateLaunch {
            descriptor,
            home,
            data,
            guard,
            grant,
            permit,
        }) => {
            let home = home.to_owned();
            let data = data.to_owned();
            let mut login = environment.clone();
            let guard = std::sync::Arc::new(guard);
            let checked = std::sync::Arc::clone(&guard);
            let worker = spawner.clone();
            let verify: BoxFuture<'static, io::Result<()>> = Box::pin(async move {
                // A native launcher selects the installer through its own environment.
                // Reproduce that selection for the policy read. The synchronous launch
                // below still rechecks the execution identity after the guest grant.
                if descriptor.command.native_program.is_some() {
                    let queued = Arc::clone(&checked);
                    let reader = worker.clone();
                    login = read_within_ceiling(&checked.target.resolved_path, move |_| {
                        let _start = queued.prepare(&reader, descriptor, &mut login)?;
                        Ok(login)
                    })
                    .await?;
                }
                checked
                    .policy
                    .verify(
                        descriptor,
                        UpdateSource {
                            spawner: &worker,
                            command_path: &checked.target.command_path,
                            path: &checked.target.resolved_path,
                            home: &home,
                            data: &data,
                            login: &login,
                            version: checked.version.as_ref().map(ProviderVersion::as_str),
                        },
                        checked.automatic,
                    )
                    .await?;
                if let Some(grant) = grant {
                    grant.await?;
                }
                Ok(())
            });
            (Some(verify), Some((descriptor, guard, permit)))
        }
        None => (None, None),
    };
    // Keep installer arguments out of the policy read. The selected release
    // for a manual update can itself be passed as an environment variable.
    for (name, value) in overrides {
        remove_environment_names(&mut environment, &[name], PathRules::NATIVE);
        environment.push((name.clone(), value.clone()));
    }
    let worker = spawner.clone();
    let queued_stop = stop.child_token();
    let withdraw = queued_stop.clone().drop_guard();
    let (mut child, cleanup) = spawner
        .run_checked(verify, move || {
            let mut environment = environment;
            let (own, permit) = match target {
                Some((descriptor, guard, permit)) => {
                    let start = guard.prepare(&worker, descriptor, &mut environment)?;
                    if let Some(folder) = &private_home {
                        let home = folder.path().to_str().ok_or(io::ErrorKind::InvalidInput)?;
                        let names = descriptor.credential_home_environment_names;
                        remove_environment_names(&mut environment, names, PathRules::NATIVE);
                        environment.extend(
                            names
                                .iter()
                                .map(|name| ((*name).to_owned(), home.to_owned())),
                        );
                    }
                    (start, Some(permit))
                }
                None => (None, None),
            };
            let command = if let Some(start) = own {
                resolved_command(&start, arguments, environment, None)
            } else {
                let path = if Path::new(&program).is_absolute() {
                    program.into()
                } else {
                    find_executables(&program, &environment, Path::new(""), &[])
                        .next()
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::NotFound,
                                format!("Cannot find {program}."),
                            )
                        })?
                };
                program_command(ProgramRunRequest {
                    program: path,
                    arguments,
                    environment,
                    working_folder: None,
                })?
            };
            let selected = private_home.as_ref().map(ReadFolder::selection);
            ChildCleanup::start(
                command,
                private_home,
                |home| {
                    if let Some(folder) = home {
                        folder.leave_unremoved();
                    }
                },
                || {
                    if let Some(selected) = selected {
                        selected.verify_entry()?;
                        check_private_run_folder(selected.path()).map_err(io::Error::other)?;
                        // Providers can also prepend temporary helpers under this
                        // home. Its resolved path must be a single search entry.
                        let path = real_path(selected.path())?;
                        if path.to_str().is_none_or(|name| {
                            name.contains(PathRules::NATIVE.search_path_separator())
                        }) || std::fs::read_dir(&path)?.next().is_some()
                        {
                            return Err(UpdateGuard::withdrawn());
                        }
                    }
                    if queued_stop.is_cancelled() || permit.is_some_and(|allow| !allow()) {
                        return Err(UpdateGuard::withdrawn());
                    }
                    Ok(())
                },
            )
        })
        .await??;
    drop(withdraw);
    let mut stdout = child.take_stdout().expect("piped installer output");
    let mut stderr = child.take_stderr().expect("piped installer errors");
    let tail = Mutex::new(OutputTail::<PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN>::new());
    let exited = async {
        let pipes = async {
            tokio::join!(
                read_output_chunks(&mut stdout, "installer output", |bytes| lock(&tail)
                    .push(bytes)),
                read_output_chunks(&mut stderr, "installer errors", |bytes| lock(&tail)
                    .push(bytes)),
            );
        };
        let exit = child.wait_for_exit();
        tokio::pin!(exit);
        tokio::select! {
            ()=pipes=>exit.await,
            result=&mut exit=>result,
        }
    };
    if let Some(result) = stop.run_until_cancelled(exited).await {
        result?;
    } else {
        child.end_tree().await?;
        drop(cleanup.release());
        return Ok(InstallOutcome {
            success: false,
            tail: "Canceled.".to_owned(),
        });
    }
    let mut bytes = Vec::new();
    sidekicks_platforms::read_stdout_left_at_exit(&mut stdout, &mut bytes, 1024 * 1024)
        .await
        .map_err(io::Error::other)?;
    lock(&tail).push(&bytes);
    bytes.clear();
    sidekicks_platforms::read_stderr_left_at_exit(&mut stderr, &mut bytes, 1024 * 1024)
        .await
        .map_err(io::Error::other)?;
    lock(&tail).push(&bytes);
    let status = if private {
        child.end_tree_with_status().await?
    } else {
        child.wait().await?
    };
    drop(cleanup.release());
    let tail = match read_child_exit(&status, None).signal_name {
        Some(signal) => format!("Stopped by {signal}."),
        None => scrub_credentials(&std::mem::take(&mut *lock(&tail)).into_text()),
    };
    Ok(InstallOutcome {
        success: status.success(),
        tail,
    })
}
