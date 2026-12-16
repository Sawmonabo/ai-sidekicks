//! A command check and an installer both run where their provider lives.

use std::io;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::install::PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::{
    Spawner, file_facts, find_executables, read_child_exit, start_child_tree,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::{OutputTail, read_output_chunks};

use super::{CommandTarget, UpdateReading};
use crate::command_search::{VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::program_run::{ProgramRunRequest, program_command, run_program_to_end};
use crate::spawned_version::ResolvedProviderExecutable;

/// The build found by a check, with its filesystem identity and printed version.
#[derive(Serialize, Deserialize)]
pub struct CheckedBuild {
    /// The entry the command resolved to.
    pub target: CommandTarget,
    /// What the command printed.
    pub version_output: String,
    /// How to check and update the installed command in this place.
    pub update: UpdateReading,
}

impl CommandTarget {
    /// Reads the exact target of a resolved build without running it.
    pub async fn read(path: std::path::PathBuf) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let facts = file_facts(&path)?;
            Ok(Self {
                resolved_path: path,
                identity: facts.identity,
                size: facts.size,
                modified_at: jiff::Timestamp::from_nanosecond(facts.modified)
                    .map_err(io::Error::other)?,
            })
        })
        .await?
    }
}

/// Checks one resolved command without opening a provider session.
pub async fn read_build(
    spawner: &Spawner,
    build: ResolvedProviderExecutable,
    descriptor: &ProviderDescriptor,
    home: &Path,
    login: &[(String, String)],
) -> io::Result<CheckedBuild> {
    let target = CommandTarget::read(build.resolved_executable_path).await?;
    let request = ProgramRunRequest {
        program: target.resolved_path.clone(),
        arguments: vec!["--version".into()],
        environment: build.environment,
        working_folder: None,
    };
    let output = run_program_to_end(
        spawner,
        request,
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
    let update = UpdateReading::read(spawner, descriptor, home, login, &target).await;
    Ok(CheckedBuild {
        target,
        update,
        version_output: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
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
