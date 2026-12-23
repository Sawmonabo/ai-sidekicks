//! Checks use the same lookup as launches and write only the place that was checked.

use std::io;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderVersion};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{PathRules, wsl};
use sidekicks_provider::command_search::{list_command_folders, typed_command};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::install_table::ProviderCommandLookup;
use sidekicks_provider::driver::session_control::ProviderBuildChange;
use sidekicks_provider::installation::{
    CheckedBuild, StoredPlaceReading, installation_environment, read_build, read_place_reading,
    record_check,
};
use sidekicks_provider::spawned_version::{parse_cli_version_report, resolve_provider_executable};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{DriverMethodReadError, Installations, Key};

/// The exact command and version to use for an update.
pub(in crate::ipc::handlers::driver) struct Installed {
    /// The version used for comparisons and progress.
    pub(super) version: ProviderVersion,
    /// The resolved target and its update route.
    pub(super) build: CheckedBuild,
}

impl Installations {
    /// The install table for the system running the command.
    pub(super) fn lookup(
        &self,
        key: &Key,
    ) -> Result<Option<&'static ProviderCommandLookup>, HandlerError> {
        let rules = if key.1.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        Ok(self.providers.descriptor(&key.0)?.command_lookup(rules))
    }

    /// Takes one login snapshot for the command, failing if its profile cannot be resolved.
    pub(super) async fn environment(
        &self,
        descriptor: &ProviderDescriptor,
    ) -> io::Result<Vec<(String, String)>> {
        let login = Arc::clone(&self.environment.borrow());
        installation_environment(&login, descriptor, &self.data).await
    }

    /// The last check of one command, without starting it.
    pub(super) async fn stored(
        &self,
        key: &Key,
    ) -> Result<Option<StoredPlaceReading>, HandlerError> {
        let (provider, place) = key.clone();
        Ok(self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DriverMethodReadError>(read_place_reading(
                    reader,
                    &provider,
                    place.as_ref(),
                )?)
            })
            .await?)
    }

    /// Resolves an explicit path before it can replace the person's last working path.
    pub(in crate::ipc::handlers::driver) async fn inspect(
        &self,
        key: &Key,
        path: Option<String>,
    ) -> io::Result<Option<CheckedBuild>> {
        let descriptor = self
            .providers
            .descriptor(&key.0)
            .map_err(io::Error::other)?;
        if let Some(Place::Wsl(place)) = &key.1 {
            if path.as_ref().is_some_and(|name| !name.contains('/')) {
                return Ok(None);
            }
            return sidekicks_provider::wsl::inspect(
                &self.spawner,
                place,
                descriptor,
                path.as_deref(),
            )
            .await;
        }
        let Some(build) = self.resolve_native(key, descriptor, path).await? else {
            return Ok(None);
        };
        read_build(&self.spawner, build, descriptor, &self.home)
            .await
            .map(Some)
    }

    /// Resolves a native override or searches the provider’s command names in order.
    pub(super) async fn resolve_native(
        &self,
        key: &Key,
        descriptor: &ProviderDescriptor,
        path: Option<String>,
    ) -> io::Result<Option<sidekicks_provider::spawned_version::ResolvedProviderExecutable>> {
        let Some(lookup) = descriptor.command_lookup(PathRules::NATIVE) else {
            return Ok(None);
        };
        let names = if let Some(path) = path {
            vec![typed_command(&key.0, path).map_err(io::Error::other)?]
        } else {
            lookup.names.iter().map(ToString::to_string).collect()
        };
        for name in names {
            let environment = self.environment(descriptor).await?;
            let folders = list_command_folders(descriptor, &self.home, &environment);
            match resolve_provider_executable(&self.search, &key.0, name, environment, folders, &[])
                .await
            {
                Ok(build) => return Ok(Some(build)),
                Err(DriverError::ExecutableUnresolvable(_)) => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        Ok(None)
    }

    /// Rechecks the command that a session in this place would run.
    pub(in crate::ipc::handlers::driver) async fn check(
        self: &Arc<Self>,
        key: &Key,
        refresh: bool,
    ) -> Result<Option<Installed>, HandlerError> {
        let _guard = self.check_lock(key).lock_owned().await;
        let path = self.search.override_for(&key.0, key.1.as_ref()).await?;
        let build = self.inspect(key, path).await;
        self.commit_check(key, build, refresh || key.1.is_some())
            .await
    }

    /// Background checks never reconnect to a guest that stopped during an update.
    pub(super) async fn check_if_running(
        self: &Arc<Self>,
        key: &Key,
    ) -> Result<Option<Installed>, HandlerError> {
        let Some(Place::Wsl(place)) = &key.1 else {
            return self.check(key, false).await;
        };
        let _guard = self.check_lock(key).lock_owned().await;
        let request = sidekicks_provider::wsl::Request::Inspect {
            provider: key.0.clone(),
            command: self.search.override_for(&key.0, key.1.as_ref()).await?,
        };
        let Some(result) = wsl::request_if_running(&self.spawner, place, &request)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
        else {
            return Ok(None);
        };
        self.commit_check(key, Ok(result), false).await
    }

    /// Stores an observation under the command lock and moves sessions if the build changed.
    pub(in crate::ipc::handlers::driver) async fn commit_check(
        self: &Arc<Self>,
        key: &Key,
        result: io::Result<Option<CheckedBuild>>,
        refresh: bool,
    ) -> Result<Option<Installed>, HandlerError> {
        let previous = self.stored(key).await?;
        let previous_version = previous
            .as_ref()
            .and_then(|row| version_of(&row.installation));
        let (installation, installed) = match result {
            Ok(Some(build)) => {
                let report = parse_cli_version_report(&build.version_output);
                let parsed_version = report
                    .parsed_version
                    .and_then(|value| ProviderVersion::new(value).ok());
                if let Ok(raw_version) = ProviderVersion::new(report.raw_version) {
                    let version = parsed_version
                        .clone()
                        .unwrap_or_else(|| raw_version.clone());
                    let latest = previous.and_then(|previous| {
                        let ProviderInstallation::Installed { latest_version, .. } =
                            previous.installation
                        else {
                            return None;
                        };
                        latest_version.filter(|latest| {
                            matches!(
                                sidekicks_provider::installation::is_newer(&version, latest),
                                Ok(true)
                            )
                        })
                    });
                    (
                        ProviderInstallation::Installed {
                            raw_version,
                            parsed_version,
                            latest_version: latest,
                        },
                        Some(Installed { version, build }),
                    )
                } else {
                    (ProviderInstallation::Indeterminate {}, None)
                }
            }
            Ok(None) if self.lookup(key)?.is_none() => {
                (ProviderInstallation::NoBuildForSystem {}, None)
            }
            Ok(None) => (ProviderInstallation::NotInstalled {}, None),
            Err(error) => {
                tracing::warn!(%error,provider=%key.0,"the command check could not settle");
                (ProviderInstallation::Indeterminate {}, None)
            }
        };
        let target = installed.as_ref().map(|current| &current.build.target);
        let statement = record_check(
            &key.0,
            key.1.as_ref(),
            &installation,
            target,
            &WireInstant::now(),
        );
        self.writer
            .write(vec![statement])
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let inputs = self.settings.read().await?.settings;
        let path = sidekicks_provider::installation::command_override(
            &inputs.provider_command_paths,
            &key.0,
            key.1.as_ref(),
        )
        .map(|path| path.as_str().to_owned());
        self.arm_watch(key, path.clone(), target.cloned());
        // A driver's settings refresh can launch a terminal service and wake a stopped guest.
        if installed.is_some() && (key.1.is_none() || refresh) {
            let values = inputs
                .provider_settings
                .as_map()
                .get(&key.0)
                .cloned()
                .unwrap_or_default();
            if let Err(error) = self
                .providers
                .lookup(&key.0)?
                .refresh_place_settings(key.1.clone(), path, values)
                .await
            {
                tracing::warn!(%error,provider=%key.0,"the provider's place settings could not be read");
            }
        }
        self.changes.send_replace(());
        let change = previous_version
            .zip(installed.as_ref())
            .filter(|(old, new)| *old != new.version);
        if key.1.is_none() && (refresh || change.is_some()) {
            self.refresher.refresh_now().await;
        }
        if let Some((from_version, current)) = change {
            self.providers
                .lookup(&key.0)?
                .move_to_provider_build(ProviderBuildChange {
                    place: match &key.1 {
                        Some(Place::Wsl(place)) => Some(place.clone()),
                        None | Some(Place::Windows(_)) => None,
                    },
                    from_version,
                    to_version: current.version.clone(),
                })
                .await?;
        }
        Ok(installed)
    }

    /// Lists distributions only on demand. Streaming cached state never launches a guest.
    pub(in crate::ipc::handlers::driver) async fn refresh_running(
        self: &Arc<Self>,
    ) -> Result<(), HandlerError> {
        self.discover().await?;
        let running = lock(&self.distributions)
            .iter()
            .filter(|row| row.version == 2 && row.is_running)
            .map(|row| Some(Place::Wsl(row.place.clone())))
            .chain([None])
            .collect::<Vec<_>>();
        for (id, _) in self.providers.drivers() {
            for place in &running {
                let key = (id.clone(), place.clone());
                let Ok(guard) = self.check_lock(&key).try_lock_owned() else {
                    continue;
                };
                lock(&self.checking).insert(key.clone());
                let checks = Arc::clone(self);
                tokio::spawn(async move {
                    let _guard = guard;
                    let run = async {
                        let path = checks.search.override_for(&key.0, key.1.as_ref()).await?;
                        let build = checks.inspect(&key, path).await;
                        checks.commit_check(&key, build, key.1.is_some()).await
                    };
                    if let Some(Err(error)) = checks.stop.run_until_cancelled(run).await {
                        tracing::warn!(?error, "a provider check failed");
                    }
                    lock(&checks.checking).remove(&key);
                    checks.changes.send_replace(());
                });
            }
        }
        self.changes.send_replace(());
        Ok(())
    }
}

/// The installed build’s version, preserving unparsed versions.
pub(super) fn version_of(installation: &ProviderInstallation) -> Option<ProviderVersion> {
    let ProviderInstallation::Installed {
        raw_version,
        parsed_version,
        ..
    } = installation
    else {
        return None;
    };
    Some(parsed_version.as_ref().unwrap_or(raw_version).clone())
}
