//! Install ownership comes from the resolved file. For a possible system package, query its
//! package manager once per target, never read or reinterpret a package database.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, PathRules, Spawner, distribution_of, is_native_command_path,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;

use super::CommandTarget;
use crate::account::credential_home::is_managed_profile;
use crate::command_search::{CommandScope, VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::driver::install_table::{
    InstallKindUpdate, LatestVersionAddress, ProviderCommandLookup, ProviderInstallKind,
    ProviderUpdateCommand,
};
use crate::program_run::{ProgramRunRequest, run_program_to_end};

/// An update read belongs to the driver's descriptor, also available in a guest without sessions.
pub type ReadUpdate = for<'a> fn(UpdateSource<'a>) -> BoxFuture<'a, io::Result<UpdatePolicy>>;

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

impl UpdateSource<'_> {
    /// Read bounded output from the package manager on the command's own PATH.
    /// Resolve the first match, even in a guest. Skipping an excluded match would
    /// inspect a different manager from the one that the update command starts.
    pub async fn package_report(
        &self,
        command: &'static str,
        arguments: &[&str],
        working_folder: &Path,
    ) -> io::Result<(PathBuf, Vec<u8>)> {
        let worker = self.spawner.clone();
        let environment = self.login.to_vec();
        let program = read_within_ceiling(working_folder, move |folder| {
            Self::require_native_path(folder)?;
            let scope = CommandScope::at_launch(&worker)?;
            let program = sidekicks_platforms::find_executables(command, &environment, folder, &[])
                .next()
                .ok_or(io::ErrorKind::NotFound)?;
            if scope.target(&program)?.is_none() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(program)
        })
        .await?;
        let output = run_program_to_end(
            self.spawner,
            ProgramRunRequest {
                program: program.clone(),
                arguments: arguments.iter().map(Into::into).collect(),
                environment: self.login.to_vec(),
                working_folder: Some(working_folder.to_owned()),
            },
            VERSION_READ_DEADLINE,
            VERSION_OUTPUT_BOUND,
            None,
        )
        .await
        .map_err(io::Error::other)?;
        if !output.status.success() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((program, output.stdout))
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
    index: Option<usize>,
    profile: Option<[u8; 32]>,
    /// The channel used by the installed command.
    pub channel: String,
    /// Whether a manual update can safely run or be suggested.
    pub manual: bool,
    automatic_environment: Option<Vec<(String, String)>>,
}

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
        spawner: &Spawner,
        descriptor: &ProviderDescriptor,
        home: &Path,
        data: &Path,
        login: &[(String, String)],
        target: &CommandTarget,
        version: Option<&str>,
    ) -> Self {
        let lookup = descriptor
            .command_lookup(PathRules::NATIVE)
            .expect("a resolved build has a command table");
        let source = UpdateSource {
            spawner,
            command_path: &target.command_path,
            path: &target.resolved_path,
            version,
            login,
            home,
            data,
        };
        Self::provider_policy(descriptor, lookup, source, Some((spawner, target))).await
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
        let reading = Self::provider_policy(descriptor, lookup, source, None).await;
        if reading != *self
            || !reading.manual
            || (automatic && reading.automatic_environment(lookup, true).is_none())
        {
            return Err(super::UpdateGuard::withdrawn());
        }
        Ok(())
    }

    async fn provider_policy(
        descriptor: &ProviderDescriptor,
        lookup: &ProviderCommandLookup,
        source: UpdateSource<'_>,
        ownership_query: Option<(&Spawner, &CommandTarget)>,
    ) -> Self {
        let fallback = Self {
            index: None,
            profile: None,
            channel: "latest".to_owned(),
            manual: false,
            automatic_environment: None,
        };
        let Some(read) = descriptor.command.read_update else {
            return fallback;
        };
        let mut policy = match read(source).await {
            Ok(policy) => policy,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the provider’s update preference could not be confirmed"
                );
                return fallback;
            }
        };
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
            && let Some((spawner, target)) = ownership_query
        {
            policy.kind = system_package(spawner, descriptor, lookup, source.login, target).await;
        }
        let mut reading = Self {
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
        reading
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
