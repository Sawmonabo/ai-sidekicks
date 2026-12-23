//! Install ownership comes from the resolved file. For a possible system package, query its
//! package manager once per target, never read or reinterpret a package database.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_std::mutex_lock::lock;

use super::CommandTarget;
use crate::command_search::{VERSION_OUTPUT_BOUND, VERSION_READ_DEADLINE};
use crate::driver::ProviderDescriptor;
use crate::driver::install_table::{InstallKindUpdate, ProviderCommandLookup, ProviderInstallKind};
use crate::program_run::{ProgramRunRequest, run_program_to_end};

/// An update read belongs to the driver's descriptor, also available in a guest without sessions.
pub type ReadUpdate = for<'a> fn(UpdateSource<'a>) -> BoxFuture<'a, io::Result<UpdatePolicy>>;

/// The person's own login environment, home and resolved command.
#[derive(Clone, Copy)]
pub struct UpdateSource<'a> {
    /// The resolved command path.
    pub path: &'a Path,
    /// The login shell's values before any provider overrides.
    pub login: &'a [(String, String)],
    /// The person's home.
    pub home: &'a Path,
}

/// The choice of update command and the person's update preferences.
pub struct UpdatePolicy {
    /// The driver recognizes the layouts of its installer and global package.
    pub kind: ProviderInstallKind,
    /// The release channel the marker follows.
    pub channel: &'static str,
    /// Whether the person's settings allow unattended updates.
    pub automatic: bool,
}

/// A reference into the descriptor's table, independent of the machine that read it.
#[derive(Serialize, Deserialize)]
pub struct UpdateReading {
    index: Option<usize>,
    /// The channel used by the installed command.
    pub channel: String,
    /// Whether the driver permits the background update.
    pub automatic: bool,
}

impl UpdateReading {
    /// The update and release marker of the kind identified in this place.
    pub fn entry<'a>(&self, lookup: &'a ProviderCommandLookup) -> &'a InstallKindUpdate {
        self.index
            .and_then(|index| lookup.kinds.get(index))
            .unwrap_or(&lookup.unknown)
    }

    pub(super) async fn read(
        spawner: &Spawner,
        descriptor: &ProviderDescriptor,
        home: &Path,
        login: &[(String, String)],
        target: &CommandTarget,
    ) -> Self {
        let lookup = descriptor
            .command_lookup(PathRules::NATIVE)
            .expect("a resolved build has a command table");
        let path = &target.resolved_path;
        let fallback = UpdatePolicy {
            kind: ProviderInstallKind::Unknown,
            channel: "latest",
            automatic: false,
        };
        let mut policy = match descriptor.command.read_update {
            Some(read) => read(UpdateSource { path, login, home })
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error,"the provider’s update preference could not be read");
                    fallback
                }),
            None => fallback,
        };
        for entry in lookup.kinds {
            if let ProviderInstallKind::HomebrewCask(name) = entry.kind
                && path
                    .ancestors()
                    .any(|dir| dir.ends_with(Path::new("Caskroom").join(name)))
            {
                policy.kind = entry.kind;
                break;
            }
        }
        if policy.kind == ProviderInstallKind::Unknown {
            policy.kind = system_package(spawner, descriptor, lookup, login, target).await;
        }
        Self {
            index: lookup
                .kinds
                .iter()
                .position(|entry| entry.kind == policy.kind),
            channel: policy.channel.to_owned(),
            automatic: policy.automatic,
        }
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
