//! Finds a provider's command in the folders its own installer, the system's package manager, npm
//! and the Node version and package managers put it, for a spawn whose search path holds none.
//! Where more than one build is found, the newest runs: each build's `--version` is read under a
//! deadline, after the arguments its driver supplies, and a read that printed is kept for that
//! build. A build runs with the folder it was found in first on its search path, where a Node
//! manager keeps the `node` its script's `#!/usr/bin/env node` names.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use semver::Version;
use sidekicks_contracts::machine::settings::{MachineSettings, ProviderRowValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    FileFacts, PathRules, ProgramFolder, Spawner, file_facts, find_executables,
    program_install_folders, real_path, user_programs_folder, windows_drive_mounts,
};
use sidekicks_std::child_run::ChildRunError;
use sidekicks_std::missing_entry::is_gone;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::OnceCell;

use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::driver::install_table::InstallFolderBase;
use crate::installation::command_override;
use crate::program_run::{ProgramRunRequest, run_program_to_end};
use crate::spawn_environment::{place_folder_first_on_search_path, remove_environment_names};
use crate::spawned_version::{parse_cli_version_report, unresolvable};

/// How long one build may take to print its version before it ranks below every build that did.
pub(crate) const VERSION_READ_DEADLINE: Duration = Duration::from_secs(5);

/// The most bytes one stream of a build's `--version` may print; the answer is one short line.
pub(crate) const VERSION_OUTPUT_BOUND: usize = 64 * 1024;

/// The search a provider's command falls back to once the spawn environment's `PATH` holds none.
/// It keeps each build's version for the daemon's life once a read of it printed: a build replaced
/// at the same path, with another modification time or length, is read again, and so is one whose
/// read timed out or could not start.
pub struct ProviderCommandSearch {
    /// The lookup policy shared by the search path and installation folders.
    pub(crate) scope: CommandScope,
    settings: Option<Arc<dyn MachineSettingsReader>>,
    spawner: Spawner,
    // Per canonical path, one entry, so a replaced build takes its place.
    versions: Mutex<HashMap<PathBuf, FoundBuildVersion>>,
}

/// Where this lookup can select a command, including the program behind its launcher.
#[derive(Clone, Default)]
pub(crate) struct CommandScope {
    skipped: Arc<[PathBuf]>,
    guest: Option<crate::wsl::GuestProgram>,
}

/// A configured build and the program to run for both version checks and service launches.
pub(crate) struct SelectedCommand {
    /// The canonical target of the configured command.
    pub(crate) build: PathBuf,
    /// The program that runs this build.
    pub(crate) program: PathBuf,
    /// The launch environment with the build's folder and launcher settings.
    pub(crate) environment: Vec<(String, String)>,
}

/// One build the search found and prepared, including its original command's folder.
pub(crate) struct ProviderCommandSearchHit {
    /// The command selected by this search.
    pub(crate) command: SelectedCommand,
    stamp: BuildStamp,
}

// A build's stamp and its version, set once a read of it printed: `None` for a build that printed
// no version it could be ranked by.
struct FoundBuildVersion {
    stamp: BuildStamp,
    version: Arc<OnceCell<Option<Version>>>,
}

// Which build sits at a canonical path: its modification time and length.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BuildStamp {
    modified: i128,
    size: u64,
}

// Why a build's `--version` could not be read.
#[derive(Debug, thiserror::Error)]
enum VersionReadError {
    #[error("the build's version read did not run to its end")]
    Run(#[source] ChildRunError),
    #[error("the build exited with {0}")]
    Exited(ExitStatus),
}

impl CommandScope {
    /// Skips excluded search roots before reading their entries.
    pub(crate) fn candidates<'a>(
        &'a self,
        command: &'a str,
        environment: &'a [(String, String)],
    ) -> impl Iterator<Item = PathBuf> + 'a {
        find_executables(command, environment, Path::new(""), &self.skipped)
    }

    // Both paths of a link must lie outside excluded mounts.
    fn target(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let excluded = |path: &Path| self.skipped.iter().any(|root| path.starts_with(root));
        if excluded(path) {
            return Ok(None);
        }
        let target = real_path(path)?;
        Ok((!excluded(&target)).then_some(target))
    }

    // The distribution rechecks the program after selecting it and at launch.
    fn executable(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let Some(target) = self.target(path)? else {
            return Ok(None);
        };
        let name = target.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        if !self.candidates(name, &[]).any(|path| path == target) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the provider's native command is not executable",
            ));
        }
        Ok(Some(target))
    }

    /// Verifies the resolved program against the distribution's current mounts and
    /// returns its identity for a second check immediately before spawn.
    pub(crate) fn guest_launch_file(program: &Path) -> io::Result<FileFacts> {
        let scope = Self {
            skipped: windows_drive_mounts()?.into(),
            guest: None,
        };
        if !program.is_absolute()
            || scope
                .executable(program)?
                .as_ref()
                .map(|path| path.as_os_str())
                != Some(program.as_os_str())
        {
            return Err(io::Error::other(
                "the distribution's provider program changed",
            ));
        }
        file_facts(program)
    }

    /// Resolves the path and any provider launcher on the blocking pool. Returns
    /// no command for an excluded path. No version check can run before this.
    pub(crate) fn select(
        &self,
        candidate: &Path,
        mut environment: Vec<(String, String)>,
    ) -> io::Result<Option<SelectedCommand>> {
        let Some(build) = self.target(candidate)? else {
            return Ok(None);
        };
        let program = if let Some(guest) = self.guest {
            let native = (guest.resolve)(&build, &mut environment)?;
            let Some(program) = self.executable(&native)? else {
                return Ok(None);
            };
            program
        } else {
            build.clone()
        };
        Ok(Some(SelectedCommand {
            build,
            program,
            environment,
        }))
    }
}

impl ProviderCommandSearch {
    /// A distribution's own search, excluding its Windows mounts even from version checks.
    pub(crate) fn guest(
        spawner: Spawner,
        mounts: Vec<PathBuf>,
        program: Option<crate::wsl::GuestProgram>,
    ) -> Self {
        Self {
            scope: CommandScope {
                skipped: mounts.into(),
                guest: program,
            },
            ..Self::new(spawner)
        }
    }

    /// A search with no version read yet, starting each build's version read on `spawner`.
    pub fn new(spawner: Spawner) -> Self {
        Self {
            scope: CommandScope::default(),
            spawner,
            versions: Mutex::new(HashMap::new()),
            settings: None,
        }
    }

    /// Resolve command paths and launch settings from the source that handles Settings edits.
    #[must_use]
    pub fn with_settings(mut self, settings: Arc<dyn MachineSettingsReader>) -> Self {
        self.settings = Some(settings);
        self
    }

    async fn launch_settings(&self) -> Result<MachineSettings, DriverError> {
        let Some(settings) = &self.settings else {
            return Ok(MachineSettings::default());
        };
        settings
            .read_machine_settings()
            .await
            .map_err(DriverError::Internal)
    }

    /// The current machine preferences for a provider, even on a session's relaunch.
    pub async fn provider_rows(
        &self,
        provider: &ProviderId,
    ) -> Result<ProviderRowValues, DriverError> {
        let file = self.launch_settings().await?;
        Ok(file
            .provider_settings
            .into_map()
            .remove(provider)
            .unwrap_or_default())
    }

    /// The path to launch in one place, or automatic lookup. A read error fails the launch.
    pub async fn override_for(
        &self,
        provider: &ProviderId,
        place: Option<&Place>,
    ) -> Result<Option<String>, DriverError> {
        let file = self.launch_settings().await?;
        Ok(
            command_override(&file.provider_command_paths, provider, place)
                .map(|path| path.as_str().to_owned()),
        )
    }

    /// The configured native command, or the driver's name for automatic lookup.
    pub async fn native_command(
        &self,
        descriptor: &ProviderDescriptor,
    ) -> Result<String, DriverError> {
        let provider = descriptor.provider_id();
        if let Some(path) = self.override_for(&provider, None).await? {
            return typed_command(&provider, path);
        }
        Ok(auto_command(descriptor).to_owned())
    }

    /// The newest build `command` names in `folders`, searched in order, or `None` where none holds
    /// it. A build whose version cannot be read ranks below every build whose can; among equal
    /// versions the earlier folder wins; the same build found twice keeps its first folder. Builds
    /// run in `spawn_environment`, the provider's own, with `version_arguments`, its driver's,
    /// before `--version`. Fails if the task ends or all the builds found fail to resolve.
    pub(crate) async fn find(
        &self,
        provider: &ProviderId,
        command: &str,
        folders: Vec<ProgramFolder>,
        spawn_environment: &[(String, String)],
        version_arguments: &[String],
    ) -> Result<Option<ProviderCommandSearchHit>, DriverError> {
        let (owned_command, owned_environment) = (command.to_owned(), spawn_environment.to_vec());
        let scope = self.scope.clone();
        let hits = tokio::task::spawn_blocking(move || {
            list_builds(&scope, &owned_command, folders, owned_environment)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| unresolvable(provider, command.to_owned(), error, true))?;
        if hits.len() <= 1 {
            return Ok(hits.into_iter().next());
        }
        let versions = futures::future::join_all(
            hits.iter()
                .map(|hit| self.read_version(hit, version_arguments)),
        )
        .await;
        // Replaced only by a strictly newer version, so equal versions keep the earlier folder.
        let mut newest = 0;
        for (index, version) in versions.iter().enumerate() {
            if let Some(version) = version
                && versions[newest].as_ref().is_none_or(|best| version > best)
            {
                newest = index;
            }
        }
        Ok(hits.into_iter().nth(newest))
    }

    // The build's version, kept once a read of it printed; a read that failed is tried again by
    // the next search.
    async fn read_version(
        &self,
        hit: &ProviderCommandSearchHit,
        version_arguments: &[String],
    ) -> Option<Version> {
        let version = {
            let mut versions = lock(&self.versions);
            match versions.get(&hit.command.build) {
                Some(found) if found.stamp == hit.stamp => Arc::clone(&found.version),
                Some(_) | None => {
                    let version = Arc::new(OnceCell::new());
                    versions.insert(
                        hit.command.build.clone(),
                        FoundBuildVersion {
                            stamp: hit.stamp,
                            version: Arc::clone(&version),
                        },
                    );
                    version
                }
            }
        };
        match version
            .get_or_try_init(|| self.read_build_version(hit, version_arguments))
            .await
        {
            Ok(version) => version.clone(),
            Err(error) => {
                tracing::warn!(
                    build = %hit.command.build.display(),
                    error = &error as &(dyn Error + 'static),
                    "a provider build did not print its version, so it runs only where no build \
                     that did is found, and is read again by the next search"
                );
                None
            }
        }
    }

    // Starts the build for its `--version` and parses what it printed; a build that prints no
    // version it can be ranked by is logged and answers `None`. Fails as the read does.
    async fn read_build_version(
        &self,
        hit: &ProviderCommandSearchHit,
        version_arguments: &[String],
    ) -> Result<Option<Version>, VersionReadError> {
        let output = self.read_version_output(hit, version_arguments).await?;
        let parsed = parse_cli_version_report(&String::from_utf8_lossy(&output))
            .parsed_version
            .and_then(|parsed| Version::parse(&parsed).ok());
        if parsed.is_none() {
            tracing::warn!(
                build = %hit.command.build.display(),
                "a provider build printed no version it could be ranked by, so it runs only where \
                 no build that did is found"
            );
        }
        Ok(parsed)
    }

    // What the build printed for `version_arguments` then `--version`, run to its end with its
    // folder first on its search path; a run past the deadline or the output bound has its tree
    // ended by the runner.
    async fn read_version_output(
        &self,
        hit: &ProviderCommandSearchHit,
        version_arguments: &[String],
    ) -> Result<Vec<u8>, VersionReadError> {
        let arguments = version_arguments
            .iter()
            .map(OsString::from)
            .chain([OsString::from("--version")])
            .collect();
        let request = ProgramRunRequest {
            program: hit.command.program.clone(),
            arguments,
            environment: hit.command.environment.clone(),
            working_folder: None,
        };
        let output = run_program_to_end(
            &self.spawner,
            request,
            VERSION_READ_DEADLINE,
            VERSION_OUTPUT_BOUND,
            None,
        )
        .await
        .map_err(VersionReadError::Run)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(VersionReadError::Exited(output.status))
        }
    }
}

/// The native program name when a provider is set to auto-detect.
pub fn auto_command(descriptor: &ProviderDescriptor) -> &'static str {
    descriptor
        .command_lookup(PathRules::NATIVE)
        .and_then(|lookup| lookup.names.first())
        .copied()
        .unwrap_or_default()
}

/// A typed path is never searched for as a program name.
pub fn typed_command(provider: &ProviderId, path: String) -> Result<String, DriverError> {
    if sidekicks_platforms::is_path_command(&path) {
        return Ok(path);
    }
    Err(crate::driver::error_causes::ExecutableUnresolvable {
        provider: provider.clone(),
        requested_command: path,
        is_typed_path: true,
        is_build_found: false,
        cause: io::Error::new(io::ErrorKind::InvalidInput, "The command needs a path."),
    }
    .into())
}

/// The folders a provider's command is looked for in once the spawn environment's `PATH` holds
/// none, in search order: the provider's own installer's folders from `descriptor`, then the
/// folders the system's package manager, npm and the Node managers use, each moved by its variable
/// in `spawn_environment` (an empty one counts as unset). `home` is the person's home folder; a
/// folder under the person's programs folder is left out where the system has none. Never fails.
pub fn list_command_folders(
    descriptor: &ProviderDescriptor,
    home: &Path,
    spawn_environment: &[(String, String)],
) -> Vec<ProgramFolder> {
    let install_folders = descriptor
        .command_lookup(PathRules::NATIVE)
        .map_or(&[][..], |lookup| lookup.install_folders);
    let user_programs = install_folders
        .iter()
        .any(|folder| folder.base == InstallFolderBase::UserPrograms)
        .then(user_programs_folder)
        .flatten();
    let own_folders = install_folders.iter().filter_map(|folder| {
        let base = match folder.base {
            InstallFolderBase::Home => home.to_path_buf(),
            InstallFolderBase::UserPrograms => user_programs.clone()?,
        };
        Some(ProgramFolder::Folder(
            folder
                .components
                .iter()
                .fold(base, |path, component| path.join(component)),
        ))
    });
    let read_variable = |name: &str| {
        PathRules::NATIVE
            .environment_value(spawn_environment, name)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    own_folders
        .chain(program_install_folders(home, read_variable))
        .collect()
}

// Every distinct build `command` names in `folders`, in search order, each with the folder it was
// first found in. Reads the file system, so it runs in `spawn_blocking`.
fn list_builds(
    scope: &CommandScope,
    command: &str,
    folders: Vec<ProgramFolder>,
    spawn_environment: Vec<(String, String)>,
) -> io::Result<Vec<ProviderCommandSearchHit>> {
    let rules = PathRules::NATIVE;
    let mut search_folders = Vec::new();
    for folder in folders.into_iter().flat_map(expand_folder) {
        match folder.into_os_string().into_string() {
            Ok(folder) => search_folders.push(folder),
            // A child's environment holds text alone, so this folder can be on no search path.
            Err(folder) => tracing::warn!(
                folder = %folder.to_string_lossy(),
                "a folder that is not text is not searched for a provider command"
            ),
        }
    }
    // The folders as a `PATH` of their own, searched the way the shell's is; `PATHEXT` and the
    // rest stay the provider's.
    let separator = rules.search_path_separator().to_string();
    let mut environment = spawn_environment.clone();
    remove_environment_names(&mut environment, &["PATH"], rules);
    environment.push(("PATH".to_owned(), search_folders.join(separator.as_str())));
    let mut hits: Vec<ProviderCommandSearchHit> = Vec::new();
    let mut failure = None;
    for candidate in scope.candidates(command, &environment) {
        let folder = candidate
            .parent()
            .and_then(Path::to_str)
            .expect("each folder searched is text, so a candidate's folder is too");
        let mut launch = spawn_environment.clone();
        place_folder_first_on_search_path(&mut launch, folder, rules);
        let read = scope.select(&candidate, launch).and_then(|selected| {
            let Some(selected) = selected else {
                return Ok(None);
            };
            let facts = file_facts(&selected.program)?;
            Ok(Some((selected, facts)))
        });
        let (selected, facts) = match read {
            Ok(Some(read)) => read,
            Ok(None) => continue,
            // A broken installation must not hide a working one later in the search.
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        };
        if hits.iter().any(|hit| hit.command.build == selected.build) {
            continue;
        }
        hits.push(ProviderCommandSearchHit {
            command: selected,
            stamp: BuildStamp {
                modified: facts.modified,
                size: facts.size,
            },
        });
    }
    if hits.is_empty()
        && let Some(error) = failure
    {
        return Err(error);
    }
    Ok(hits)
}

/// The concrete search folders, a version manager’s newest version first.
pub(crate) fn expand_folder(folder: ProgramFolder) -> Vec<PathBuf> {
    let (versions, child) = match folder {
        ProgramFolder::Folder(folder) => return vec![folder],
        ProgramFolder::EachVersion { versions, child } => (versions, child),
    };
    let entries = match std::fs::read_dir(&versions) {
        Ok(entries) => entries,
        Err(error) if is_gone(&error) => return Vec::new(),
        Err(error) => {
            log_unlisted_folder(&versions, &error);
            return Vec::new();
        }
    };
    let mut names: Vec<(Option<Version>, OsString)> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let name = entry.file_name();
                names.push((parse_version_folder_name(&name), name));
            }
            Err(error) => log_unlisted_folder(&versions, &error),
        }
    }
    names.sort_by(|(left_version, left_name), (right_version, right_name)| {
        // Newest first; a name that is no version goes after every one that is.
        let by_version = match (left_version, right_version) {
            (Some(left), Some(right)) => right.cmp(left),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        by_version.then_with(|| {
            let (left, right) = (left_name.to_string_lossy(), right_name.to_string_lossy());
            left.encode_utf16().cmp(right.encode_utf16())
        })
    });
    names
        .into_iter()
        .map(|(_, name)| versions.join(name).join(child))
        .collect()
}

// The version a version manager's folder is named for, `v22.11.0` read as 22.11.0.
fn parse_version_folder_name(name: &OsStr) -> Option<Version> {
    let name = name.to_str()?;
    Version::parse(name.strip_prefix('v').unwrap_or(name)).ok()
}

fn log_unlisted_folder(folder: &Path, error: &io::Error) {
    tracing::warn!(
        folder = %folder.display(),
        error = error as &(dyn Error + 'static),
        "a folder could not be listed, so no provider command is looked for in it"
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;
    use sidekicks_platforms::{
        PathRules, ProgramFolder, Spawner, StandInAnswer, StandInProgram, write_stand_in_program,
    };

    use super::ProviderCommandSearch;
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;

    // A build's first version read waits this long, past the read's deadline, where a case asks.
    const FIRST_READ_WAIT: Duration = Duration::from_secs(30);

    // Fails when an older build beats a newer one (by folder order or by text order of versions),
    // when a build that prints no version beats one that does, when the later of two builds of
    // equal version wins, or when a read that timed out is kept, so no later search reads that
    // build again. Each build prints its report, its first read first waiting past the deadline
    // where its case says; each search in turn finds the build `winners` names.
    #[rstest]
    #[case::newest_readable_first_of_a_tie(
        &[("tool \n", false), ("tool 1.2.3\n", false), ("tool 1.10.0\n", false),
          ("tool 1.10.0\n", false)],
        &[2]
    )]
    #[case::timed_out_read_again(&[("tool 2.0.0\n", true), ("tool 1.0.0\n", false)], &[1, 0])]
    #[tokio::test]
    async fn the_newest_readable_build_wins_and_ties_keep_the_earlier_folder(
        #[case] builds: &[(&str, bool)],
        #[case] winners: &[usize],
    ) {
        let root = tempfile::tempdir().expect("the temporary folder is made");
        let mut folders = Vec::new();
        for (index, (report, is_first_read_slow)) in builds.iter().enumerate() {
            let folder = root.path().join(index.to_string());
            tokio::fs::create_dir(&folder)
                .await
                .expect("the folder is made");
            write_stand_in_program(
                &folder,
                "tool",
                &StandInProgram {
                    answers_by_argument: Vec::new(),
                    otherwise: StandInAnswer {
                        standard_output: (*report).to_owned(),
                        exit_code: 0,
                        argument_record: None,
                        ..StandInAnswer::default()
                    },
                    first_call_wait: is_first_read_slow.then_some(FIRST_READ_WAIT),
                },
            )
            .expect("the build is written");
            folders.push(folder);
        }
        let search = ProviderCommandSearch::new(
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts"),
        );
        let environment: Vec<(String, String)> = std::env::vars().collect();

        for &winner in winners {
            let hit = search
                .find(
                    &STAND_IN_PROVIDERS[0].provider_id(),
                    "tool",
                    folders.iter().cloned().map(ProgramFolder::Folder).collect(),
                    &environment,
                    &[],
                )
                .await
                .expect("the search runs")
                .expect("a build is found");

            let rules = PathRules::NATIVE;
            let path = rules
                .environment_value(&hit.command.environment, "PATH")
                .expect("the chosen build has a search path");
            assert_eq!(
                path.split(rules.search_path_separator()).next(),
                folders[winner].to_str(),
                "{builds:?}"
            );
        }
    }
}
