//! A command check and an installer both run where their provider lives.

use std::io;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::install::PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN;
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::{
    PathRules, Spawner, find_executables, read_child_exit, start_child_tree,
};
use sidekicks_std::child_run::run_child_to_end;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::{OutputTail, read_output_chunks};
use tokio_util::sync::CancellationToken;

use super::{CommandTarget, UpdateReading};
use crate::account::credential_home::is_managed_profile;
use crate::command_search::version::version_arguments;
use crate::command_search::{CommandScope, VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::params_and_results::DriverCliVersionReport;
use crate::output_validation::safe_version_text;
use crate::program_run::{ProgramRunRequest, program_command, resolved_command};
use crate::spawn_environment::remove_environment_names;
use crate::spawned_version::{ResolvedCommand, parse_cli_version_report};

/// The build found by a check, with its filesystem identity and printed version.
#[derive(Serialize, Deserialize)]
pub struct CheckedBuild {
    /// The entry the command resolved to.
    pub target: CommandTarget,
    version_output: Option<ProviderVersion>,
    /// The search path used to run this command, including its installation's runtime folder.
    pub search_path: Option<String>,
    /// How to check and update the installed command in this place.
    pub update: UpdateReading,
}

impl CheckedBuild {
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
        Self::from_file(
            selected.program.candidate.clone(),
            selected.executable.resolved_executable_path.clone(),
            selected.program.build_facts(),
        )
    }

    fn from_file(
        command_path: std::path::PathBuf,
        path: std::path::PathBuf,
        facts: sidekicks_platforms::FileFacts,
    ) -> io::Result<Self> {
        Ok(Self {
            command_path,
            resolved_path: path,
            identity: facts.identity,
            size: facts.size,
            modified_at: jiff::Timestamp::from_nanosecond(facts.modified)
                .map_err(io::Error::other)?,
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
        if is_managed_profile(data, Path::new(folder)).await? {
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
) -> io::Result<CheckedBuild> {
    let program = selected.program;
    let build = selected.executable;
    let target = CommandTarget::from_file(
        program.candidate.clone(),
        build.resolved_executable_path,
        program.build_facts(),
    )?;
    let worker = spawner.clone();
    let queued = std::sync::Arc::clone(&program);
    let native = descriptor.command.native_program;
    let arguments = version_arguments(&(descriptor.command.version_arguments)());
    let mut environment = build.environment.clone();
    let cancel = CancellationToken::new();
    let _withdraw = cancel.clone().drop_guard();
    let output = run_child_to_end(
        spawner,
        move || {
            let start = if sidekicks_platforms::wsl::guest_folders(&worker).is_ok() {
                build.start
            } else {
                queued.launch(&CommandScope::default(), &mut environment, native)?
            };
            let command = resolved_command(&start, arguments, environment, None);
            queued.verify(&worker, native)?;
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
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
    let update = UpdateReading::read(spawner, descriptor, home, &build.environment, &target).await;
    let worker = spawner.clone();
    tokio::task::spawn_blocking(move || program.verify(&worker, native)).await??;
    Ok(CheckedBuild {
        target,
        update,
        search_path: PathRules::NATIVE
            .environment_value(&build.environment, "PATH")
            .map(str::to_owned),
        version_output: safe_version_text(std::str::from_utf8(&output.stdout).ok().map(str::trim)),
    })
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
    stop: &tokio_util::sync::CancellationToken,
) -> io::Result<InstallOutcome> {
    let program = program.to_owned();
    let arguments = arguments.iter().map(Into::into).collect();
    let environment = environment.to_vec();
    let mut child = spawner
        .run(move || {
            let path = if Path::new(&program).is_absolute() {
                program.into()
            } else {
                find_executables(&program, &environment, Path::new(""), &[])
                    .next()
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, format!("Cannot find {program}."))
                    })?
            };
            let command = program_command(ProgramRunRequest {
                program: path,
                arguments,
                environment,
                working_folder: None,
            })?;
            start_child_tree(command, std::process::id())
        })
        .await??;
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
    let status = child.wait().await?;
    let tail = match read_child_exit(&status, None).signal_name {
        Some(signal) => format!("Stopped by {signal}."),
        None => scrub_credentials(&std::mem::take(&mut *lock(&tail)).into_text()),
    };
    Ok(InstallOutcome {
        success: status.success(),
        tail,
    })
}
