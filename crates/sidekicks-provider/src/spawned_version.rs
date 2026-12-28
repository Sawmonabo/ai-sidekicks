//! The spawned build's version: the configured command resolved to one build, and the version that
//! build reports in-band through its driver's handshake, so a binding row names the build that ran
//! and never a launcher's idea of it. Any version runs; the reading is recorded.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_platforms::{
    ProgramStart, Spawner, find_executables, is_path_command, program_start,
};

use crate::command_search::version::VersionProgram;
use crate::command_search::{
    CommandEnvironments, CommandPurpose, CommandScope, ProviderCommandSearch, SelectedCommand,
};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::{
    DriverCliVersionReport, SpawnedVersionBindingCarriers,
};
use crate::driver::error_causes::ExecutableUnresolvable;
use crate::driver::install_table::ResolveNativeProgram;
use crate::installation::CommandTarget;

/// One resolution with the original search entry retained for an installation check.
pub struct ResolvedCommand {
    /// The launcher's contract for the selected service.
    pub executable: ResolvedProviderExecutable,
    /// The command, shim and native target selected by this lookup.
    pub(crate) program: Arc<VersionProgram>,
}

impl ResolvedCommand {
    /// Retain a native selection for dispatch and subsequent commands tied to this service.
    pub fn into_launch(mut self) -> io::Result<ResolvedProviderExecutable> {
        self.executable.selection = Some(LaunchSelection {
            target: Arc::new(CommandTarget::capture(&self)?),
            native: Some(self.program),
        });
        Ok(self.executable)
    }
}

/// The installation selected for one launch. Guests verify their files in the distribution.
#[derive(Clone)]
pub struct LaunchSelection {
    /// Compare this target with a later command before attributing its results to the service.
    pub target: Arc<CommandTarget>,
    /// Native files to recheck at spawn. A guest verifies its selection in the distribution.
    pub(crate) native: Option<Arc<VersionProgram>>,
}

impl LaunchSelection {
    /// Recheck both the driver's final launch path and its selected files on the native spawner.
    pub fn verify_native(
        &self,
        spawner: &Spawner,
        descriptor: &ProviderDescriptor,
        program: &Path,
    ) -> io::Result<()> {
        let selected = self
            .native
            .as_ref()
            .filter(|p| p.start.program == program)
            .ok_or_else(|| io::Error::other("the selected provider program changed"))?;
        selected.verify(spawner, descriptor.command.native_program)
    }
}

/// The one build a spawn and its binding row both name, resolved from the configured command.
pub struct ResolvedProviderExecutable {
    /// Present when the resolver carries the verified launch selection through dispatch.
    pub selection: Option<LaunchSelection>,
    /// The distribution serving this build, absent for a native launch.
    pub guest: Option<std::sync::Arc<crate::wsl::GuestHome>>,
    /// The command as configured: a bare name or a path.
    pub requested_command: String,
    /// The build's absolute, symlink-resolved path, recorded as what ran.
    pub resolved_executable_path: PathBuf,
    /// What the system starts to run the build, with no shell.
    pub start: ProgramStart,
    /// The child's whole environment: the provider's spawn environment, with the folder the
    /// command search found the build in first on its `PATH`.
    pub environment: Vec<(String, String)>,
}

/// One spawned-build reading: the build that answered the handshake and what it reported. Never
/// kept across spawns, so a later read sees a build replaced in the meantime.
#[derive(Clone, Debug)]
pub struct SpawnedProviderVersionReading {
    /// The build's absolute, symlink-resolved path, the one that answered.
    pub resolved_executable_path: PathBuf,
    /// The version it reported.
    pub report: DriverCliVersionReport,
}

// Why the search path gave no build: the last candidate's resolve error, or none was found.
struct SearchPathMiss {
    cause: io::Error,
    is_build_found: bool,
}

/// Keeps the bounded output of a standalone version command. Only the entire version or
/// the token left after removing this driver's exact label can identify the build.
pub fn parse_cli_version_report(
    descriptor: &ProviderDescriptor,
    output: Option<&str>,
) -> DriverCliVersionReport {
    DriverCliVersionReport::from_printed_version(output.map(str::trim), |text| {
        (descriptor.command.version_token)(text).unwrap_or(text)
    })
}

/// Resolves the configured command to the build to spawn and how the system starts it, in
/// `spawn_environment`, the provider's own: a command holding a separator is taken as a path, a
/// bare one is searched along the service and login paths for a native capture, then through
/// the installation folders for `home`, competing builds ranked on isolated homes with
/// `version_arguments`, from the driver before `--version`; the build found is resolved to its real
/// path. Fails with [`DriverError::ExecutableUnresolvable`] naming the command as configured when
/// it is blank, names no build, or names one the system cannot start, and with
/// [`DriverError::Internal`] when a blocking task ends before it answers.
pub async fn resolve_provider_executable(
    command_search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    requested_command: String,
    spawn_environment: Vec<(String, String)>,
    home: &Path,
) -> Result<ResolvedCommand, DriverError> {
    resolve_command(
        command_search,
        descriptor,
        requested_command,
        CommandPurpose::Select(spawn_environment),
        home,
    )
    .await
}

/// Resolve through the same typed path, trusted runtime and fallback folders for
/// both admission and launch. Admission never executes competing candidates.
pub(crate) async fn resolve_command(
    command_search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    requested_command: String,
    purpose: CommandPurpose,
    home: &Path,
) -> Result<ResolvedCommand, DriverError> {
    let provider = &descriptor.provider_id();
    if requested_command.chars().all(is_ecmascript_whitespace) {
        let cause = io::Error::new(
            io::ErrorKind::InvalidInput,
            "the configured provider command is empty",
        );
        return Err(unresolvable(provider, requested_command, cause, false));
    }
    let command = requested_command.clone();
    let scope = command_search.scope.clone();
    let native = descriptor.command.native_program;
    let typed = is_path_command(&command);
    let (environments, search_folders) = command_search.lookup(descriptor, home, purpose, typed);
    let (along_search_path, environments) = tokio::task::spawn_blocking(move || {
        (
            resolve_along_search_path(&scope, &command, &environments, native),
            environments,
        )
    })
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let selected = match along_search_path {
        Ok(selected) => selected,
        Err(SearchPathMiss {
            cause,
            is_build_found,
        }) => {
            if typed {
                return Err(unresolvable(
                    provider,
                    requested_command,
                    cause,
                    is_build_found,
                ));
            }
            let found = command_search
                .find(descriptor, &requested_command, search_folders, environments)
                .await?;
            let Some(hit) = found else {
                return Err(unresolvable(
                    provider,
                    requested_command,
                    cause,
                    is_build_found,
                ));
            };
            hit.command
        }
    };
    Ok(ResolvedCommand {
        program: selected.program,
        executable: ResolvedProviderExecutable {
            selection: None,
            guest: None,
            requested_command,
            resolved_executable_path: selected.build,
            start: selected.start,
            environment: selected.environment,
        },
    })
}

/// How the system starts `build` in `environment`, any program it names found along that
/// environment's `PATH`. Reads files, so it runs on the daemon's spawner thread or in
/// `spawn_blocking`. Fails as [`program_start`] does for a build the system cannot start without
/// a shell.
pub fn start_resolved_build(
    build: &Path,
    environment: &[(String, String)],
) -> io::Result<ProgramStart> {
    program_start(build, |program| {
        find_executables(program, environment, Path::new(""), &[]).next()
    })
}

impl SpawnedProviderVersionReading {
    /// Pairs the selected executable with its own connection's version report.
    pub fn new(executable: &Path, report: DriverCliVersionReport) -> Self {
        Self {
            resolved_executable_path: executable.to_owned(),
            report,
        }
    }
}

/// The two binding carriers of one reading, so a binding row never pairs one build's version with
/// another build's path.
pub fn to_binding_version_carriers(
    reading: &SpawnedProviderVersionReading,
) -> SpawnedVersionBindingCarriers {
    SpawnedVersionBindingCarriers {
        cli_version: reading.report.clone(),
        resolved_executable_path: reading.resolved_executable_path.clone(),
    }
}

// The first build on the lookup path, prepared for the child's own environment. Fails
// with the last candidate's resolve error, or `NotFound` when no candidate is found. Reads the
// file system, so it runs in `spawn_blocking`.
fn resolve_along_search_path(
    scope: &CommandScope,
    command: &str,
    environments: &CommandEnvironments,
    native: Option<ResolveNativeProgram>,
) -> Result<SelectedCommand, SearchPathMiss> {
    let mut failure = None;
    for candidate in scope.candidates(command, &environments.runtime) {
        match scope.select(&candidate, environments, None, native) {
            Ok(Some(build)) => return Ok(build),
            Ok(None) => {}
            // Gone between the search and the resolve: the next candidate is tried, never the
            // launcher's own path.
            Err(error) => failure = Some(error),
        }
    }
    Err(match failure {
        Some(cause) => SearchPathMiss {
            cause,
            is_build_found: true,
        },
        None => SearchPathMiss {
            cause: io::Error::new(
                io::ErrorKind::NotFound,
                "the configured provider command names no executable file",
            ),
            is_build_found: false,
        },
    })
}

/// The refusal for a command that resolves to no build, naming it as configured.
pub(crate) fn unresolvable(
    provider: &ProviderId,
    requested_command: String,
    cause: io::Error,
    is_build_found: bool,
) -> DriverError {
    DriverError::from(ExecutableUnresolvable {
        provider: provider.clone(),
        is_typed_path: is_path_command(&requested_command),
        is_build_found,
        requested_command,
        cause,
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_platforms::Spawner;

    use super::resolve_provider_executable;
    use crate::command_search::ProviderCommandSearch;
    use crate::driver::contract::error::DriverError;
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;

    // A typed command path that names nothing is refused as a path the person typed, never as a
    // provider not installed, and a bare name no search finds is not installed. Killed by reading
    // every command as a bare name, or a typed path as one.
    #[rstest]
    #[case::typed_path("/sidekicks-test-missing/provider", true)]
    #[case::bare_name("sidekicks-test-missing-provider", false)]
    #[tokio::test]
    async fn a_command_that_names_no_build_is_refused_by_how_it_was_typed(
        #[case] command: &str,
        #[case] is_typed_path: bool,
    ) {
        let empty_search_path = tempfile::tempdir().expect("the temporary folder is made");
        let search = ProviderCommandSearch::new(
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts"),
            empty_search_path.path().to_owned(),
        );
        let environment = vec![(
            "PATH".to_owned(),
            empty_search_path.path().to_string_lossy().into_owned(),
        )];

        let resolved = resolve_provider_executable(
            &search,
            STAND_IN_PROVIDERS[0],
            command.to_owned(),
            environment,
            empty_search_path.path(),
        )
        .await;

        let Err(DriverError::ExecutableUnresolvable(unresolvable)) = resolved else {
            panic!("the command resolves to no build");
        };
        assert_eq!(unresolvable.is_typed_path, is_typed_path);
        assert_eq!(unresolvable.is_not_installed(), !is_typed_path);
        let expected_code = if is_typed_path {
            RefusalCode::ProviderCommandPathNotRunnable
        } else {
            RefusalCode::ProviderUnavailable
        };
        assert_eq!(unresolvable.into_refusal().code, expected_code);
    }
}
