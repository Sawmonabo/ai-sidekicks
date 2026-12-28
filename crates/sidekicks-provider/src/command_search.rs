//! Finds a provider's command in the folders its own installer, the system's package manager, npm
//! and the Node version and package managers put it, after the command search paths.
//! Where more than one build is found, the newest runs: each build's `--version` is read under a
//! deadline, after the arguments its driver supplies, and a read that printed is kept for that
//! build. A build runs with the folder it was found in first on its search path, where a Node
//! manager keeps the `node` its script's `#!/usr/bin/env node` names.

use std::cmp::Ordering;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::StreamExt as _;
use lru::LruCache;
use semver::Version;
use sidekicks_contracts::machine::settings::{MachineSettings, ProviderRowValues};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    FileFacts, LoginEnvironment, PathRules, ProgramFolder, ProgramStart, Spawner, file_facts,
    find_executables, is_native_command_path, is_path_gone, program_install_folders, real_path,
    user_programs_folder, windows_drive_mounts,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::OnceCell;

use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::driver::install_table::{InstallFolderBase, ResolveNativeProgram};
use crate::installation::command_override;
use crate::spawn_environment::{place_folder_first_on_search_path, remove_environment_names};
use crate::spawned_version::{parse_cli_version_report, unresolvable};

pub(crate) mod version;
use version::{VersionProgram, VersionRead};

// Keep simultaneous private probes small even on machines with many Node versions.
// An updated launcher can point at a new canonical path on every upgrade.
const PARALLEL_READS: usize = 4;
const RETAINED_READS: NonZeroUsize = NonZeroUsize::new(64).expect("a nonzero cache capacity");

/// How long one build may take to print its version before it ranks below every build that did.
pub(crate) const VERSION_READ_DEADLINE: Duration = Duration::from_secs(5);

/// The most bytes one stream of a build's `--version` may print; the answer is one short line.
pub(crate) const VERSION_OUTPUT_BOUND: usize = 64 * 1024;

/// The paths searched for a provider command and the fallback to installation folders.
/// A printed version is reused while the selected files, runtime and driver arguments
/// match. Failed reads are tried again on the next search.
pub struct ProviderCommandSearch {
    /// The lookup policy shared by the search path and installation folders.
    pub(crate) scope: CommandScope,
    paths: SearchPaths,
    settings: Option<Arc<dyn MachineSettingsReader>>,
    spawner: Spawner,
    data_folder: PathBuf,
    // Per canonical path, one entry, so a replaced build takes its place.
    versions: VersionCache,
}

type VersionCache = Arc<Mutex<LruCache<PathBuf, FoundBuildVersion>>>;

fn version_cache() -> VersionCache {
    Arc::new(Mutex::new(LruCache::new(RETAINED_READS)))
}

enum SearchPaths {
    Supplied,
    Native {
        service: Option<String>,
        login: LoginEnvironment,
    },
    Guest(Arc<[(String, String)]>),
}

/// Admission needs a runnable command. Only a launch or installation read ranks builds.
#[derive(Clone)]
pub(crate) enum CommandPurpose {
    /// Check for an available program with the captured login environment.
    Admission(Arc<[(String, String)]>),
    /// Select a build for the caller's launch environment.
    Select(Vec<(String, String)>),
}

/// Only the selected launch receives the caller's session environment.
pub(crate) struct CommandEnvironments {
    /// The trusted path and extensions used to search for the command itself.
    pub(crate) runtime: Vec<(String, String)>,
    purpose: CommandPurpose,
}

/// Where this lookup can select a command, including the program behind its launcher.
#[derive(Clone, Default)]
pub(crate) struct CommandScope {
    skipped: Arc<[PathBuf]>,
    guest: bool,
}

/// A configured build and the program to run for both version checks and service launches.
pub(crate) struct SelectedCommand {
    /// The canonical target of the configured command.
    pub(crate) build: PathBuf,
    /// The program that runs this build.
    pub(crate) start: ProgramStart,
    /// Original lookup path and the files selected for version reads.
    pub(crate) program: Arc<VersionProgram>,
    /// The launch environment with the build's folder and launcher settings.
    pub(crate) environment: Vec<(String, String)>,
}

/// One build the search found and prepared, including its original command's folder.
pub(crate) struct ProviderCommandSearchHit {
    /// The command selected by this search.
    pub(crate) command: SelectedCommand,
    stamp: Arc<VersionRead>,
}

// A build's stamp and its version, set once a read of it printed: `None` for a build that printed
// no version it could be ranked by.
struct FoundBuildVersion {
    provider: &'static str,
    stamp: Arc<VersionRead>,
    version: Arc<OnceCell<Option<Version>>>,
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

    /// Recheck the current guest mounts on the worker that is about to launch.
    pub(crate) fn at_launch(spawner: &Spawner) -> io::Result<Self> {
        if let Ok(runtime) = sidekicks_platforms::wsl::guest_folders(spawner) {
            runtime.verify()?;
            Self::guest()
        } else {
            Ok(Self::default())
        }
    }

    fn guest() -> io::Result<Self> {
        Ok(Self {
            skipped: windows_drive_mounts()?.into(),
            guest: true,
        })
    }

    /// Both paths of a link must lie outside excluded mounts.
    pub(crate) fn target(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let excluded = |path: &Path| self.skipped.iter().any(|root| path.starts_with(root));
        if excluded(path) || !is_native_command_path(path) {
            return Ok(None);
        }
        let target = real_path(path)?;
        Ok((!excluded(&target) && is_native_command_path(&target)).then_some(target))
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
        let scope = Self::guest()?;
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
        environments: &CommandEnvironments,
        folder: Option<&str>,
        native: Option<ResolveNativeProgram>,
    ) -> io::Result<Option<SelectedCommand>> {
        let Some(build) = self.target(candidate)? else {
            return Ok(None);
        };
        let prepare = |base: &[(String, String)]| {
            let mut variables = base.to_vec();
            if let Some(folder) = folder {
                place_folder_first_on_search_path(&mut variables, folder, PathRules::NATIVE);
            }
            variables
        };
        let runtime = prepare(&environments.runtime);
        let Some(program) =
            VersionProgram::select(self, candidate, &build, runtime, folder, native)?
        else {
            return Ok(None);
        };
        let mut environment = match &environments.purpose {
            CommandPurpose::Admission(_) => prepare(&environments.runtime),
            CommandPurpose::Select(launch) => prepare(launch),
        };
        // Return the same effective program and launcher settings to every consumer.
        let start = program.launch(self, &mut environment, native)?;
        Ok(Some(SelectedCommand {
            build,
            start,
            program: Arc::new(program),
            environment,
        }))
    }
}

impl ProviderCommandSearch {
    /// A distribution's own search, excluding its Windows mounts even from version checks.
    pub(crate) fn guest(
        spawner: Spawner,
        data_folder: PathBuf,
        mounts: Vec<PathBuf>,
        login: Arc<[(String, String)]>,
    ) -> Self {
        // Each distribution server is a separate process for one connection.
        // Keep the bounded rankings across its requests, never the mounts or login.
        static GUEST_VERSIONS: LazyLock<VersionCache> = LazyLock::new(version_cache);
        Self {
            paths: SearchPaths::Guest(login),
            scope: CommandScope {
                skipped: mounts.into(),
                guest: true,
            },
            spawner,
            data_folder,
            versions: Arc::clone(&GUEST_VERSIONS),
            settings: None,
        }
    }

    /// A search with no version read yet, starting each build's version read on `spawner`.
    pub fn new(spawner: Spawner, data_folder: PathBuf) -> Self {
        Self {
            scope: CommandScope::default(),
            paths: SearchPaths::Supplied,
            spawner,
            data_folder,
            versions: version_cache(),
            settings: None,
        }
    }

    /// Search the service's own path before the latest native login capture.
    #[must_use]
    pub fn with_native_paths(mut self, login: LoginEnvironment) -> Self {
        let service = match std::env::var("PATH") {
            Ok(path) => Some(path),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                tracing::warn!("the service PATH is not text, so command discovery skips it");
                None
            }
        };
        self.paths = SearchPaths::Native { service, login };
        self
    }

    /// Include the service path in native discovery and its file watch only.
    pub fn include_service_path(&self, environment: &mut Vec<(String, String)>) {
        if let SearchPaths::Native {
            service: Some(path),
            ..
        } = &self.paths
        {
            place_folder_first_on_search_path(environment, path, PathRules::NATIVE);
        }
    }

    /// Select the folders, launcher runtime and isolated probes from one login snapshot.
    /// A command specified as a path still needs its launcher's trusted runtime.
    pub(crate) fn lookup(
        &self,
        descriptor: &ProviderDescriptor,
        home: &Path,
        purpose: CommandPurpose,
        typed: bool,
    ) -> (CommandEnvironments, Vec<ProgramFolder>) {
        let captured = match &self.paths {
            SearchPaths::Native { login, .. } => Some(login.snapshot()),
            SearchPaths::Guest(login) => Some(Arc::clone(login)),
            SearchPaths::Supplied => None,
        };
        let source = captured.as_deref().unwrap_or(match &purpose {
            CommandPurpose::Select(launch) => launch,
            CommandPurpose::Admission(login) => login,
        });
        let folders = if typed {
            Vec::new()
        } else {
            list_command_folders(descriptor, home, source)
        };
        let mut runtime = version::runtime_environment(source);
        self.include_service_path(&mut runtime);
        (CommandEnvironments { runtime, purpose }, folders)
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

    /// Checks a new session launch in its original place. A stopped guest cannot be
    /// inspected until the actual start. No provider or version probe runs here.
    pub async fn check_session_command(
        &self,
        descriptor: &ProviderDescriptor,
        home: &Path,
        login: &LoginEnvironment,
        distribution: Option<&WslPlace>,
    ) -> Result<(), DriverError> {
        if let Some(place) = distribution {
            let command = self
                .override_for(&descriptor.provider_id(), Some(&Place::Wsl(place.clone())))
                .await?;
            return crate::wsl::check_command(&self.spawner, place, descriptor, command).await;
        }
        let command = self.native_command(descriptor).await?;
        crate::spawned_version::resolve_command(
            self,
            descriptor,
            command,
            CommandPurpose::Admission(login.snapshot()),
            home,
        )
        .await
        .map(drop)
    }

    /// Admission checks for any runnable build. A launch chooses the newest build in
    /// `folders`, searched in order, or `None` where none holds
    /// it. A build whose version cannot be read ranks below every build whose can; among equal
    /// versions the earlier folder wins. Only isolated version probes run during
    /// discovery. The winning command keeps its full provider environment.
    pub(crate) async fn find(
        &self,
        descriptor: &ProviderDescriptor,
        command: &str,
        folders: Vec<ProgramFolder>,
        environments: CommandEnvironments,
    ) -> Result<Option<ProviderCommandSearchHit>, DriverError> {
        let provider = &descriptor.provider_id();
        let native = descriptor.command.native_program;
        let arguments = (descriptor.command.version_arguments)();
        let homes = descriptor.credential_home_environment_names;
        let owned_command = command.to_owned();
        let scope = self.scope.clone();
        let admission = matches!(environments.purpose, CommandPurpose::Admission(_));
        let hits = tokio::task::spawn_blocking(move || {
            list_builds(
                &scope,
                &owned_command,
                folders,
                &environments,
                native,
                &arguments,
                homes,
            )
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| unresolvable(provider, command.to_owned(), error, true))?;
        if admission || hits.len() <= 1 {
            return Ok(hits.into_iter().next());
        }
        let ranked = futures::stream::iter(hits)
            .map(|hit| async move {
                let version = self.read_version(&hit, descriptor).await;
                (hit, version)
            })
            .buffered(PARALLEL_READS)
            .collect::<Vec<_>>()
            .await;
        // A cache hit or a fast probe can wait behind another candidate. Keep
        // the first equal version, but never return a changed build as unreadable.
        let worker = self.spawner.clone();
        tokio::task::spawn_blocking(move || {
            let mut best: Option<(ProviderCommandSearchHit, Option<Version>)> = None;
            let mut failure = None;
            for (hit, version) in ranked {
                if let Err(error) = hit.stamp.program.verify(&worker, native) {
                    failure.get_or_insert(error);
                    continue;
                }
                if best.as_ref().is_none_or(|(_, current)| version > *current) {
                    best = Some((hit, version));
                }
            }
            if best.is_none()
                && let Some(error) = failure
            {
                return Err(error);
            }
            Ok(best.map(|(hit, _)| hit))
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| unresolvable(provider, command.to_owned(), error, true))
    }

    // The build's version, kept once a read of it printed; a read that failed is tried again by
    // the next search.
    async fn read_version(
        &self,
        hit: &ProviderCommandSearchHit,
        descriptor: &ProviderDescriptor,
    ) -> Option<Version> {
        let version = {
            let mut versions = lock(&self.versions);
            match versions.get(&hit.command.build) {
                Some(found) if found.provider == descriptor.id && found.stamp == hit.stamp => {
                    Arc::clone(&found.version)
                }
                Some(_) | None => {
                    let version = Arc::new(OnceCell::new());
                    versions.put(
                        hit.command.build.clone(),
                        FoundBuildVersion {
                            provider: descriptor.id,
                            stamp: Arc::clone(&hit.stamp),
                            version: Arc::clone(&version),
                        },
                    );
                    version
                }
            }
        };
        match version
            .get_or_try_init(|| self.read_build_version(hit, descriptor))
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
        descriptor: &ProviderDescriptor,
    ) -> io::Result<Option<Version>> {
        let output = hit
            .stamp
            .output(
                &self.spawner,
                &self.data_folder,
                descriptor.command.native_program,
            )
            .await?;
        let parsed = parse_cli_version_report(descriptor, std::str::from_utf8(&output).ok())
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

/// The folders a provider's command is looked for in once the command search paths hold
/// none, in search order: the provider's own installer's folders from `descriptor`, then the
/// folders the system's package manager, npm and the Node managers use, each moved by its variable
/// in `lookup_environment` (an empty one counts as unset). `home` is the person's home folder. A
/// folder under the person's programs folder is left out where the system has none. Never fails.
pub(crate) fn list_command_folders(
    descriptor: &ProviderDescriptor,
    home: &Path,
    lookup_environment: &[(String, String)],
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
            .environment_value(lookup_environment, name)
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
    environments: &CommandEnvironments,
    native: Option<ResolveNativeProgram>,
    arguments: &[String],
    homes: &'static [&'static str],
) -> io::Result<Vec<ProviderCommandSearchHit>> {
    let rules = PathRules::NATIVE;
    let mut search_folders = Vec::new();
    for folder in folders.into_iter().flat_map(expand_folder) {
        match folder.into_os_string().into_string() {
            // A name containing a separator would add unrelated search roots.
            Ok(folder) if !folder.contains(rules.search_path_separator()) => {
                search_folders.push(folder);
            }
            Ok(_) => {}
            // A child's environment holds text alone, so this folder can be on no search path.
            Err(folder) => tracing::warn!(
                folder = %folder.to_string_lossy(),
                "a folder that is not text is not searched for a provider command"
            ),
        }
    }
    // Search the fallback folders alone, keeping the captured extensions and runtime.
    let separator = rules.search_path_separator().to_string();
    let mut environment = environments.runtime.clone();
    remove_environment_names(&mut environment, &["PATH"], rules);
    environment.push(("PATH".to_owned(), search_folders.join(separator.as_str())));
    let mut hits: Vec<ProviderCommandSearchHit> = Vec::new();
    let mut failure = None;
    for candidate in scope.candidates(command, &environment) {
        let folder = candidate
            .parent()
            .and_then(Path::to_str)
            .expect("each folder searched is text, so a candidate's folder is too");
        let selected = match scope.select(&candidate, environments, Some(folder), native) {
            Ok(Some(selected)) => selected,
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
        let stamp = VersionRead {
            program: Arc::clone(&selected.program),
            arguments: arguments.to_vec(),
            homes,
        };
        hits.push(ProviderCommandSearchHit {
            command: selected,
            stamp: Arc::new(stamp),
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
    if !is_native_command_path(&versions) {
        return Vec::new();
    }
    let entries = match std::fs::read_dir(&versions) {
        Ok(entries) => entries,
        Err(error) if is_path_gone(&error) => return Vec::new(),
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
            root.path().to_owned(),
        );
        let environment: Vec<(String, String)> = std::env::vars().collect();

        for &winner in winners {
            let (environments, _) = search.lookup(
                STAND_IN_PROVIDERS[0],
                root.path(),
                super::CommandPurpose::Select(environment.clone()),
                false,
            );
            let hit = search
                .find(
                    STAND_IN_PROVIDERS[0],
                    "tool",
                    folders.iter().cloned().map(ProgramFolder::Folder).collect(),
                    environments,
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
