//! The files and launch inputs behind one version read. Ranking probes run without
//! the selected account, shell secrets, project environment or personal settings.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{
    FileFacts, PathRules, ProgramStart, Spawner, check_private_run_folder, file_facts,
    isolated_service_environment, windows_drive_mounts, wsl,
};
use sidekicks_std::child_run::run_child_to_reap;

use super::{CommandScope, VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::account::read_folder::{ReadFolder, ReadFolderPurpose, ReadFolderSite};
use crate::driver::install_table::ResolveNativeProgram;
use crate::program_run::resolved_command;
use crate::spawn_environment::remove_environment_names;
use crate::spawned_version::start_resolved_build;

/// The selected build, its script interpreter and any native program behind it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct VersionProgram {
    /// The name selected before following links to a specific release.
    pub(crate) candidate: PathBuf,
    build: PathBuf,
    facts: FileFacts,
    /// The launcher's own start, before a native service resolves its vendor program.
    pub(super) launcher: ProgramStart,
    start: ProgramStart,
    launched: Vec<FileFacts>,
    runtime: Vec<(String, String)>,
}

impl VersionProgram {
    /// Capture the configured command, the shim's runtime and script and the effective
    /// provider binary. Only the runtime inputs for an isolated probe are cached.
    pub(super) fn select(
        scope: &CommandScope,
        candidate: &Path,
        build: &Path,
        mut runtime: Vec<(String, String)>,
        native: Option<ResolveNativeProgram>,
    ) -> io::Result<Option<Self>> {
        let facts = file_facts(build)?;
        let mut launcher = start_resolved_build(build, &runtime)?;
        let Some(mut start) = resolve(scope, &launcher, &mut runtime, native)? else {
            return Ok(None);
        };
        // A launcher replaced by its native vendor binary needs no interpreter.
        // The distribution starts its own scripts directly through the guest channel.
        if !scope.guest && start == launcher {
            launcher.resolve_env_node(facts, |name| scope.candidates(name, &runtime).next())?;
            if start != launcher {
                // Keep the script's execute check when invoking Node directly.
                if scope.executable(build)?.as_deref() != Some(build) {
                    return Err(changed());
                }
                start = launcher.clone();
            }
        }
        let launched = std::iter::once(&launcher.program)
            .chain(&launcher.leading_arguments)
            .chain((start.program != launcher.program).then_some(&start.program))
            .filter(|path| *path != build)
            .map(|path| file_facts(path))
            .collect::<io::Result<_>>()?;
        Ok(Some(Self {
            candidate: candidate.to_owned(),
            build: build.to_owned(),
            facts,
            launcher,
            start,
            launched,
            runtime,
        }))
    }

    /// Apply the driver's own launcher settings to the actual process environment.
    pub(crate) fn launch(
        &self,
        scope: &CommandScope,
        environment: &mut Vec<(String, String)>,
        native: Option<ResolveNativeProgram>,
    ) -> io::Result<ProgramStart> {
        resolve(scope, &self.launcher, environment, native)?
            .filter(|start| *start == self.start)
            .ok_or_else(changed)
    }

    /// The installation reading and the guarded run use one observation.
    pub(crate) fn build_facts(&self) -> FileFacts {
        self.facts
    }

    /// Re-resolve the same link, Node shim and vendor package after queueing,
    /// before caching and when consuming an earlier reading.
    pub(crate) fn verify(
        &self,
        spawner: &Spawner,
        native: Option<ResolveNativeProgram>,
    ) -> io::Result<()> {
        let scope = if let Ok(runtime) = wsl::guest_folders(spawner) {
            runtime.verify()?;
            CommandScope {
                skipped: windows_drive_mounts()?.into(),
                guest: true,
            }
        } else {
            CommandScope::default()
        };
        let build = scope.target(&self.candidate)?.ok_or_else(changed)?;
        if build != self.build {
            return Err(changed());
        }
        let now = Self::select(
            &scope,
            &self.candidate,
            &build,
            runtime_environment(&self.runtime),
            native,
        )?;
        if now.as_ref() != Some(self) {
            return Err(changed());
        }
        Ok(())
    }
}

/// The captured inputs shared by launcher resolution, isolated probes and their rechecks.
pub(super) fn runtime_environment(environment: &[(String, String)]) -> Vec<(String, String)> {
    [
        "PATHEXT",
        "NODE_PATH",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "npm_config_user_agent",
        "npm_execpath",
        // A service or fallback folder can append a missing PATH. Keep that
        // position stable when reconstructing the same stamp after queueing.
        "PATH",
    ]
    .into_iter()
    .filter_map(|name| {
        PathRules::NATIVE
            .environment_value(environment, name)
            .map(|value| (name.to_owned(), value.to_owned()))
    })
    .collect()
}

fn resolve(
    scope: &CommandScope,
    launcher: &ProgramStart,
    environment: &mut Vec<(String, String)>,
    native: Option<ResolveNativeProgram>,
) -> io::Result<Option<ProgramStart>> {
    let mut start = launcher.clone();
    if let Some(resolve) = native {
        resolve(&mut start, environment)?;
    }
    if scope.guest || start.program != launcher.program {
        let Some(program) = scope.executable(&start.program)? else {
            return Ok(None);
        };
        start.program = program;
    }
    Ok(Some(start))
}

fn changed() -> io::Error {
    io::Error::other("the provider command changed during discovery")
}

/// The exact inputs to a ranking read, excluding the account and session environment.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct VersionRead {
    /// File selection retained while faster hits wait for the other reads.
    pub(super) program: Arc<VersionProgram>,
    /// The driver's update policy.
    pub(super) arguments: Vec<String>,
    /// The names redirected to this private profile.
    pub(super) homes: &'static [&'static str],
}

impl VersionRead {
    /// Read the version on a fresh private home, retaining it through teardown.
    pub(super) async fn output(
        &self,
        spawner: &Spawner,
        data: &Path,
        native: Option<ResolveNativeProgram>,
    ) -> io::Result<Vec<u8>> {
        let site = if let Ok(runtime) = wsl::guest_folders(spawner) {
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || runtime.verify()).await??;
            ReadFolderSite::Guest
        } else {
            ReadFolderSite::Native
        };
        let (folder, _) =
            ReadFolder::create_local(data, ReadFolderPurpose::Read(&["command-reads"]), site)
                .await?;
        let home = folder.path().to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let mut environment = isolated_service_environment(folder.path());
        remove_environment_names(&mut environment, &["PATH"], PathRules::NATIVE);
        environment.extend(self.program.runtime.iter().cloned());
        environment.extend(
            self.homes
                .iter()
                .map(|name| ((*name).to_owned(), home.to_owned())),
        );
        let command = resolved_command(
            &self.program.start,
            version_arguments(&self.arguments),
            environment,
            Some(folder.path().to_owned()),
        );
        let selected = folder.selection();
        let program = Arc::clone(&self.program);
        let worker = spawner.clone();
        // The waiter can disappear while queued. Only a refusal or a confirmed
        // reap gives it back the right to remove the original directory.
        let (output, folder) = run_child_to_reap(
            spawner,
            command,
            move || {
                program.verify(&worker, native)?;
                selected.verify_entry()?;
                check_private_run_folder(selected.path()).map_err(io::Error::other)
            },
            VERSION_READ_DEADLINE,
            VERSION_OUTPUT_BOUND,
            folder,
            ReadFolder::leave_unremoved,
        )
        .await?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "the build exited with {}",
                output.status
            )));
        }
        let program = Arc::clone(&self.program);
        let worker = spawner.clone();
        tokio::task::spawn_blocking(move || {
            folder.selection().verify_entry()?;
            program.verify(&worker, native)
        })
        .await??;
        Ok(output.stdout)
    }
}

/// Apply the driver's update policy to ranking and personal installation checks.
pub(crate) fn version_arguments(arguments: &[String]) -> Vec<OsString> {
    arguments
        .iter()
        .map(OsString::from)
        .chain(["--version".into()])
        .collect()
}
