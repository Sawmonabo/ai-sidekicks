//! Install ownership comes from the resolved file. For a possible system package, query its
//! package manager once per target, never read or reinterpret a package database.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, PathRules, ProgramStart, Spawner, distribution_of, find_executables,
    is_native_command_path,
};
use sidekicks_std::child_run::run_child_to_end;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;

use super::CommandTarget;
use crate::account::credential_home::is_managed_profile;
use crate::command_search::version::{VersionProgram, runtime_environment};
use crate::command_search::{CommandScope, VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::driver::install_table::{
    InstallKindUpdate, LatestVersionAddress, ProviderCommandLookup, ProviderInstallKind,
    ProviderUpdateCommand,
};
use crate::program_run::{ProgramRunRequest, resolved_command, run_program_to_end};
use crate::spawn_environment::remove_environment_names;

type PackagePath = fn(&Path) -> io::Result<Option<PathBuf>>;

/// An update read belongs to the driver's descriptor, also available in a guest without sessions.
#[derive(Clone, Copy)]
pub struct ReadUpdate {
    /// Read the selected command's installer and update preferences.
    pub policy: for<'a> fn(UpdateSource<'a>) -> BoxFuture<'a, io::Result<UpdatePolicy>>,
    /// The provider's own directory prepended to PATH before invoking a package manager.
    pub package_path: Option<PackagePath>,
}

/// The person's own login environment, home and resolved command.
#[derive(Clone, Copy)]
pub struct UpdateSource<'a> {
    /// The spawner on the host that will perform the update.
    pub(super) spawner: &'a Spawner,
    /// The originally selected name, before following shared package links.
    pub command_path: &'a Path,
    /// The resolved command path.
    pub path: &'a Path,
    /// The checked CLI version, when identified.
    pub version: Option<&'a str>,
    /// The selected command's personal environment before installer overrides.
    pub login: &'a [(String, String)],
    /// The person's home.
    pub home: &'a Path,
    /// The managed account root on the disk that will run the command.
    pub data: &'a Path,
}

/// Identity of a package manager the provider's own update will run by name.
/// Only the command name, interpreter requirement and digest cross a guest boundary.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageCommand {
    name: String,
    uses_node: bool,
    identity: [u8; 32],
}

impl PackageCommand {
    fn names(&self) -> Vec<&str> {
        std::iter::once(self.name.as_str())
            .chain(self.uses_node.then_some(ProgramStart::NODE_COMMAND))
            .collect()
    }

    // Prepare the exact search the updater will inherit. Re-read a changed path
    // before recording the runtime digest, without switching managers or scripts.
    fn select(
        scope: &CommandScope,
        name: &str,
        environment: &mut Vec<(String, String)>,
    ) -> io::Result<(Self, VersionProgram)> {
        let (manager, program) = Self::read(scope, name, environment)?;
        let rules = PathRules::NATIVE;
        let Some(path) = rules.native_command_search_path(environment, &manager.names())? else {
            return Ok((manager, program));
        };
        remove_environment_names(environment, &["PATH"], rules);
        environment.push(("PATH".to_owned(), path));
        let (selected, current) = Self::read(scope, name, environment)?;
        if current.candidate != program.candidate || current.start != program.start {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok((selected, current))
    }

    // Skipping an excluded first hit in a guest would verify a different manager
    // than the one that the provider's bare command will run.
    fn read(
        scope: &CommandScope,
        name: &str,
        environment: &[(String, String)],
    ) -> io::Result<(Self, VersionProgram)> {
        let rules = PathRules::NATIVE;
        let path = rules
            .environment_value(environment, "PATH")
            .unwrap_or_default();
        if sidekicks_platforms::is_path_command(name)
            || path.split(rules.search_path_separator()).any(|entry| {
                !Path::new(entry).is_absolute() || Path::new(entry).ends_with("node_modules/.bin")
            })
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let first_hit = |command: &str| {
            let candidate = find_executables(command, environment, Path::new(""), &[])
                .next()
                .ok_or(io::ErrorKind::NotFound)?;
            let build = scope
                .target(&candidate)?
                .ok_or(io::ErrorKind::PermissionDenied)?;
            Ok::<_, io::Error>((candidate, build))
        };
        let (candidate, build) = first_hit(name)?;
        let selected = VersionProgram::select(
            scope,
            &candidate,
            &build,
            runtime_environment(environment),
            None,
            None,
        )?
        .ok_or(io::ErrorKind::PermissionDenied)?;
        // The native updater starts the script by name. Unlike a scoped probe,
        // /usr/bin/env cannot skip a mounted interpreter on the guest PATH.
        if rules == PathRules::Posix
            && selected.start.leading_arguments.first() == Some(&build)
            && first_hit(ProgramStart::NODE_COMMAND)?.1 != selected.start.program
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(&candidate, &build, selected.execution()?))
            .map_err(io::Error::other)?;
        Ok((
            Self {
                name: name.to_owned(),
                uses_node: !selected.start.leading_arguments.is_empty(),
                identity: *hash.finalize().as_bytes(),
            },
            selected,
        ))
    }

    /// Recheck the first PATH hit, links, interpreter and script after the last wait.
    pub(super) fn verify(
        &self,
        scope: &CommandScope,
        environment: &mut Vec<(String, String)>,
    ) -> io::Result<VersionProgram> {
        let (current, program) = Self::select(scope, &self.name, environment)?;
        if current != *self {
            return Err(super::UpdateGuard::withdrawn());
        }
        Ok(program)
    }

    /// Reject a bundled directory shadowing the verified manager or interpreter.
    pub(super) fn check_package_path(
        &self,
        update: Option<ReadUpdate>,
        program: &Path,
        environment: &[(String, String)],
    ) -> io::Result<()> {
        let Some(resolve) = update.and_then(|update| update.package_path) else {
            return Ok(());
        };
        let Some(path) = resolve(program)? else {
            return Ok(());
        };
        UpdateSource::require_native_path(&path)?;
        if !path.is_dir() {
            return Ok(());
        }
        let rules = PathRules::NATIVE;
        let prefix = path
            .to_str()
            .filter(|name| !name.contains(rules.search_path_separator()))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut search = vec![("PATH".to_owned(), prefix.to_owned())];
        if let Some(extensions) = rules.environment_value(environment, "PATHEXT") {
            search.push(("PATHEXT".to_owned(), extensions.to_owned()));
        }
        let names = self.names();
        // The provider prepends this folder itself, so we cannot filter it out.
        if rules.native_command_search_path(&search, &names)?.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for name in names {
            if find_executables(name, &search, Path::new(""), &[])
                .next()
                .is_some()
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }
}

impl UpdateSource<'_> {
    /// Select a package manager in the provider's personal environment.
    pub async fn package_command(&self, name: &'static str) -> io::Result<PackageCommand> {
        let worker = self.spawner.clone();
        let mut environment = self.login.to_vec();
        let (manager, selected) = read_within_ceiling(self.path, move |_| {
            let scope = CommandScope::at_launch(&worker)?;
            PackageCommand::select(&scope, name, &mut environment)
        })
        .await?;
        if Self::is_managed_native_profile(self.data, &selected.candidate).await? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(manager)
    }

    /// Read bounded output from the same package manager the update will use.
    pub async fn package_report(
        &self,
        command: &'static str,
        arguments: &[&str],
        working_folder: &Path,
    ) -> io::Result<(PackageCommand, Vec<u8>)> {
        let installer = self.package_command(command).await?;
        let queued = installer.clone();
        let worker = self.spawner.clone();
        let mut environment = self.login.to_vec();
        let folder = working_folder.to_owned();
        let arguments = arguments.iter().map(Into::into).collect();
        let output = run_child_to_end(
            self.spawner,
            move || {
                Self::require_native_path(&folder)?;
                let scope = CommandScope::at_launch(&worker)?;
                let program = queued.verify(&scope, &mut environment)?;
                Ok(resolved_command(
                    &program.start,
                    arguments,
                    environment,
                    Some(folder),
                ))
            },
            None,
            VERSION_READ_DEADLINE,
            VERSION_OUTPUT_BOUND,
            None,
        )
        .await
        .map_err(io::Error::other)?;
        if !output.status.success() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((installer, output.stdout))
    }

    /// Check a profile or policy path on a disk worker before any read that
    /// could follow it into a stopped distribution.
    pub fn require_native_path(path: &Path) -> io::Result<()> {
        if !is_native_command_path(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Check the actual terminal or installation profile before following its
    /// links to determine whether it belongs to an app account.
    pub async fn is_managed_native_profile(data: &Path, folder: &Path) -> io::Result<bool> {
        read_within_ceiling(folder, Self::require_native_path).await?;
        is_managed_profile(data, folder).await
    }

    /// Resolve a local profile entry, allowing a not-yet-created file or folder.
    /// Run on a disk worker.
    pub fn profile_location(path: &Path) -> io::Result<PathBuf> {
        Self::require_native_path(path)?;
        real_location(path)
    }

    /// Bind the provider's chosen personal folder and settings paths without
    /// relaying a private path to the host. A fresh install may lack the folder.
    pub async fn personal_profile(&self, folder: &Path, files: &[&Path]) -> io::Result<[u8; 32]> {
        if !folder.is_absolute() || distribution_of(folder).is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let paths: Vec<_> = files.iter().map(|file| file.to_path_buf()).collect();
        let (root, identity, files) = read_within_ceiling(folder, move |folder| {
            let root = Self::profile_location(folder)?;
            let identity = DirectoryIdentity::read(&root).none_if_missing()?;
            let resolved = paths
                .iter()
                .map(|file| Self::profile_location(file))
                .collect::<io::Result<Vec<_>>>()?;
            Ok((root, identity, resolved))
        })
        .await?;
        for path in std::iter::once(&root).chain(&files) {
            if distribution_of(path).is_some() || is_managed_profile(self.data, path).await? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(root, identity, files)).map_err(io::Error::other)?;
        Ok(*hash.finalize().as_bytes())
    }
}

/// The choice of update command and the person's update preferences.
pub struct UpdatePolicy {
    /// External package manager invoked by the provider, if any.
    pub installer: Option<PackageCommand>,
    /// The selected personal profile verified for this policy.
    pub profile: [u8; 32],
    /// The driver recognizes the layouts of its installer and global package.
    pub kind: ProviderInstallKind,
    /// The release channel the marker follows.
    pub channel: &'static str,
    /// Whether a manual update or administrator command is allowed.
    pub manual: bool,
    /// Whether the package manager may run without a press.
    pub package_automatic: bool,
    /// Additional installer guards for unattended updates, or `None` when forbidden.
    pub automatic_environment: Option<Vec<(String, String)>>,
}

/// A reference into the descriptor's table, independent of the machine that read it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateReading {
    /// The manager selected at the original check, verified again at launch.
    pub(super) installer: Option<PackageCommand>,
    index: Option<usize>,
    profile: Option<[u8; 32]>,
    /// The channel used by the installed command.
    pub channel: String,
    /// Whether a manual update can safely run or be suggested.
    pub manual: bool,
    automatic_environment: Option<Vec<(String, String)>>,
}

// A driver's error can name private settings files. Only this description crosses
// the guest channel or appears in the update result.
#[derive(Debug, thiserror::Error)]
#[error("Couldn't check update settings")]
struct PolicyReadError(#[source] io::Error);

impl UpdateReading {
    /// The update and release marker of the kind identified in this place.
    pub fn entry<'a>(&self, lookup: &'a ProviderCommandLookup) -> &'a InstallKindUpdate {
        self.index
            .and_then(|index| lookup.kinds.get(index))
            .unwrap_or(&lookup.unknown)
    }

    /// The address a cached answer belongs to, including the selected channel.
    pub fn marker_source(&self, lookup: &ProviderCommandLookup) -> String {
        match self.entry(lookup).marker.address {
            LatestVersionAddress::Fixed(address) => address.to_owned(),
            LatestVersionAddress::PerChannel(base) => format!("{base}{}", self.channel),
        }
    }

    /// The variables for an eligible unattended update. An empty slice means the
    /// provider's own command needs no additional guards. A refusal leaves manual
    /// updates and administrator instructions available.
    pub fn automatic_environment(
        &self,
        lookup: &ProviderCommandLookup,
        enabled: bool,
    ) -> Option<&[(String, String)]> {
        if !enabled
            || !self.manual
            || matches!(self.entry(lookup).command, ProviderUpdateCommand::Shown(_))
        {
            return None;
        }
        self.automatic_environment.as_deref()
    }

    pub(super) async fn read(
        descriptor: &ProviderDescriptor,
        source: UpdateSource<'_>,
        target: &CommandTarget,
        program: &Path,
    ) -> Self {
        let lookup = descriptor
            .command_lookup(PathRules::NATIVE)
            .expect("a resolved build has a command table");
        Self::provider_policy(descriptor, lookup, source, Some((target, program)))
            .await
            .unwrap_or_else(|_reported| Self::unconfirmed())
    }

    // Re-read dynamic provider settings after queueing. Ownership of a system
    // package is fixed for the checked file and needs no second package query.
    pub(super) async fn verify(
        &self,
        descriptor: &ProviderDescriptor,
        source: UpdateSource<'_>,
        automatic: bool,
    ) -> io::Result<()> {
        let lookup = descriptor
            .command_lookup(PathRules::NATIVE)
            .ok_or(io::ErrorKind::Unsupported)?;
        let reading = Self::provider_policy(descriptor, lookup, source, None).await?;
        if reading != *self
            || !reading.manual
            || (automatic && reading.automatic_environment(lookup, true).is_none())
        {
            return Err(super::UpdateGuard::withdrawn());
        }
        Ok(())
    }

    fn unconfirmed() -> Self {
        Self {
            installer: None,
            index: None,
            profile: None,
            channel: "latest".to_owned(),
            manual: false,
            automatic_environment: None,
        }
    }

    async fn provider_policy(
        descriptor: &ProviderDescriptor,
        lookup: &ProviderCommandLookup,
        source: UpdateSource<'_>,
        ownership_query: Option<(&CommandTarget, &Path)>,
    ) -> io::Result<Self> {
        let Some(read) = descriptor.command.read_update else {
            return Ok(Self::unconfirmed());
        };
        let mut policy = match (read.policy)(source).await {
            Ok(policy) => policy,
            Err(error) if super::UpdateGuard::was_withdrawn(&error) => return Err(error),
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the provider’s update preference could not be confirmed"
                );
                return Err(io::Error::other(PolicyReadError(error)));
            }
        };
        if let Some((_, program)) = ownership_query
            && let Some(installer) = policy.installer.clone()
        {
            let environment = runtime_environment(source.login);
            if read_within_ceiling(program, move |path| {
                installer.check_package_path(Some(read), path, &environment)
            })
            .await
            .is_err()
            {
                return Ok(Self::unconfirmed());
            }
        }
        for entry in lookup.kinds {
            if let ProviderInstallKind::HomebrewCask(name) = entry.kind
                && source
                    .path
                    .ancestors()
                    .any(|dir| dir.ends_with(Path::new("Caskroom").join(name)))
            {
                policy.kind = entry.kind;
                break;
            }
        }
        if policy.kind == ProviderInstallKind::Unknown
            && let Some((target, _)) = ownership_query
        {
            policy.kind =
                system_package(source.spawner, descriptor, lookup, source.login, target).await;
        }
        let mut reading = Self {
            installer: policy.installer,
            profile: Some(policy.profile),
            index: lookup
                .kinds
                .iter()
                .position(|entry| entry.kind == policy.kind),
            channel: policy.channel.to_owned(),
            manual: policy.manual,
            automatic_environment: policy.automatic_environment,
        };
        if !policy.package_automatic
            && matches!(
                reading.entry(lookup).command,
                ProviderUpdateCommand::Program(_)
            )
        {
            reading.automatic_environment = None;
        }
        Ok(reading)
    }
}

type LastQuery = HashMap<&'static str, (CommandTarget, ProviderInstallKind)>;
static LAST_QUERY: LazyLock<Mutex<LastQuery>> = LazyLock::new(Mutex::default);

async fn system_package(
    spawner: &Spawner,
    descriptor: &ProviderDescriptor,
    lookup: &ProviderCommandLookup,
    login: &[(String, String)],
    target: &CommandTarget,
) -> ProviderInstallKind {
    if let Some((last, kind)) = lock(&LAST_QUERY).get(descriptor.id)
        && last == target
    {
        return *kind;
    }
    let mut found = ProviderInstallKind::Unknown;
    for entry in lookup.kinds {
        let Some((program, arguments)) =
            PathRules::NATIVE.package_owner_command(match entry.kind {
                ProviderInstallKind::Dpkg => "dpkg-query",
                ProviderInstallKind::Rpm => "rpm",
                ProviderInstallKind::Apk => "apk",
                ProviderInstallKind::Native
                | ProviderInstallKind::PinnedNative
                | ProviderInstallKind::GlobalPackage
                | ProviderInstallKind::HomebrewCask(_)
                | ProviderInstallKind::WinGet
                | ProviderInstallKind::Unknown => continue,
            })
        else {
            continue;
        };
        let request = ProgramRunRequest {
            program: program.into(),
            arguments: arguments
                .iter()
                .map(Into::into)
                .chain([target.resolved_path.clone().into_os_string()])
                .collect(),
            environment: login.to_vec(),
            working_folder: None,
        };
        if let Ok(output) = run_program_to_end(
            spawner,
            request,
            VERSION_READ_DEADLINE,
            VERSION_OUTPUT_BOUND,
            None,
        )
        .await
            && output.status.success()
        {
            found = entry.kind;
            break;
        }
    }
    lock(&LAST_QUERY).insert(descriptor.id, (target.clone(), found));
    found
}
