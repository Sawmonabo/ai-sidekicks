//! Checks use the same lookup as launches and write only the place that was checked.

use std::io;
use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderVersion};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::build_record::{BuildChange, RecordedProviderBuild, write_observation};
use sidekicks_provider::command_search::typed_command;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::install_table::ProviderCommandLookup;
use sidekicks_provider::driver::session_control::ProviderBuildTarget;
use sidekicks_provider::installation::{
    CheckedBuild, CheckedCloud, CommandTarget, StoredPlaceReading, installation_environment,
    read_build, read_place_reading, record_check, record_update,
};
use sidekicks_provider::spawned_version::resolve_provider_executable;
use sidekicks_provider::wsl::{CommandCheck, inspect};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::watch;

use super::{DriverMethodReadError, Installations, Key};

/// The exact command and version to use for an update.
pub(in crate::ipc::handlers::driver) struct Installed {
    /// Only an identified version can be compared with another release.
    pub(super) parsed_version: Option<ProviderVersion>,
    /// Safe text from the checked reply, including an opaque version label.
    pub(super) display_version: Option<ProviderVersion>,
    /// The exact channel or package release source checked with this command.
    pub(super) marker_source: String,
    /// The resolved target and its update route.
    pub(super) build: CheckedBuild,
}

/// Wakeups for a new login capture on this host.
pub(super) type LoginChanges = watch::Receiver<Arc<[(String, String)]>>;

/// A command reading and the subscription that spans lookup through watch registration.
pub(in crate::ipc::handlers::driver) struct Inspection {
    /// A failed or absent command cannot replace an explicit setting.
    pub(in crate::ipc::handlers::driver) result: io::Result<Option<CheckedBuild>>,
    /// A refresh during the first check must wake its watcher.
    pub(super) login: LoginChanges,
}

impl Installations {
    // Both release markers and command checks reach here under the command lock.
    // The path names the selected command, not the file a versioned shim ran.
    pub(super) async fn build_change(
        &self,
        key: &Key,
        target: &CommandTarget,
        version: &ProviderVersion,
        from: Option<&ProviderVersion>,
    ) -> io::Result<Option<BuildChange>> {
        let build = RecordedProviderBuild {
            provider: key.0.clone(),
            place: key.1.clone(),
            command_path: target.command_path.to_string_lossy().into_owned(),
            version: version.as_str().to_owned(),
            from_version: from.map(|version| version.as_str().to_owned()),
            recorded_at: WireInstant::now(),
        };
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DriverMethodReadError>(
                    build
                        .needs_recording(reader)?
                        .then_some(BuildChange::Record(build)),
                )
            })
            .await
            .map_err(io::Error::other)
    }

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

    /// Reads the command under the caller's launch policy. A lost guest refuses a path
    /// edit before it can replace the last setting, even when returning to auto-detect.
    pub(in crate::ipc::handlers::driver) async fn inspect(
        &self,
        key: &Key,
        path: Option<String>,
        check: CommandCheck<'_>,
    ) -> Result<Inspection, HandlerError> {
        let login = self.environment.subscribe();
        let descriptor = self.providers.descriptor(&key.0)?;
        let cloud = self
            .stored(key)
            .await?
            .and_then(|prior| prior.checked_cloud(matches!(check, CommandCheck::Requested)));
        let result = if let Some(Place::Wsl(place)) = &key.1 {
            match inspect(
                &self.spawner,
                place,
                descriptor,
                path.as_deref(),
                check,
                cloud,
            )
            .await
            {
                Ok(reading) => reading.into_build(),
                Err(error) if matches!(check, CommandCheck::Requested) => Err(error),
                Err(error) => {
                    return Err(DomainError::new(
                        "The distribution could not be reached.",
                        RefusalCode::ProviderUnavailable,
                    )
                    .with_source(error)
                    .into());
                }
            }
        } else {
            self.read_native_command(key, descriptor, path, cloud).await
        };
        Ok(Inspection { result, login })
    }

    async fn read_native_command(
        &self,
        key: &Key,
        descriptor: &ProviderDescriptor,
        path: Option<String>,
        cloud: Option<CheckedCloud>,
    ) -> io::Result<Option<CheckedBuild>> {
        let Some(build) = self.resolve_native(key, descriptor, path).await? else {
            return Ok(None);
        };
        read_build(
            &self.spawner,
            build,
            descriptor,
            &self.home,
            &self.data,
            cloud,
        )
        .await
        .map(Some)
    }

    /// Resolves a native override or searches the provider’s command names in order.
    pub(super) async fn resolve_native(
        &self,
        key: &Key,
        descriptor: &ProviderDescriptor,
        path: Option<String>,
    ) -> io::Result<Option<sidekicks_provider::spawned_version::ResolvedCommand>> {
        let Some(lookup) = descriptor.command_lookup(PathRules::NATIVE) else {
            return Ok(None);
        };
        let names = if let Some(path) = path {
            vec![typed_command(&key.0, path).map_err(io::Error::other)?]
        } else {
            lookup.names.iter().map(ToString::to_string).collect()
        };
        let mut damaged = None;
        for name in names {
            let environment = self.environment(descriptor).await?;
            match resolve_provider_executable(
                &self.search,
                descriptor,
                name,
                environment,
                &self.home,
            )
            .await
            {
                Ok(build) => return Ok(Some(build)),
                Err(DriverError::ExecutableUnresolvable(error)) => {
                    if error.is_build_found {
                        damaged = Some(DriverError::ExecutableUnresolvable(error));
                    }
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        match damaged {
            Some(error) => Err(io::Error::other(error)),
            None => Ok(None),
        }
    }

    /// Rechecks the command that a session in this place would run.
    pub(in crate::ipc::handlers::driver) async fn check(
        self: &Arc<Self>,
        key: &Key,
        refresh: bool,
    ) -> Result<Option<Installed>, HandlerError> {
        let _guard = self.check_lock(key).lock_owned().await;
        let path = self.search.override_for(&key.0, key.1.as_ref()).await?;
        let build = self.inspect(key, path, CommandCheck::Requested).await?;
        self.commit_check(key, build, refresh || key.1.is_some())
            .await
    }

    /// Background checks never reconnect to a guest that stopped during an update.
    pub(super) async fn check_if_running(
        self: &Arc<Self>,
        key: &Key,
        check: CommandCheck<'_>,
    ) -> Result<Option<Installed>, HandlerError> {
        let _guard = self.check_lock(key).lock_owned().await;
        self.check_running_locked(key, check).await
    }

    // The command lock is held. A stopped place keeps its last reading. A check
    // from the page can restore terminal settings through that live channel.
    pub(super) async fn check_running_locked(
        self: &Arc<Self>,
        key: &Key,
        check: CommandCheck<'_>,
    ) -> Result<Option<Installed>, HandlerError> {
        let path = self.search.override_for(&key.0, key.1.as_ref()).await?;
        let login = self.environment.subscribe();
        let descriptor = self.providers.descriptor(&key.0)?;
        let cloud = self
            .stored(key)
            .await?
            .and_then(|prior| prior.checked_cloud(false));
        let result = if let Some(Place::Wsl(place)) = &key.1 {
            match inspect(
                &self.spawner,
                place,
                descriptor,
                path.as_deref(),
                check,
                cloud,
            )
            .await
            {
                Ok(reading) => reading.into_build(),
                Err(error) => {
                    if !sidekicks_platforms::wsl::is_live(&self.spawner, place) {
                        // A scheduler follows its original server only. A page
                        // joining it may still check a running distribution.
                        let inventory = self.discover().await;
                        let running = lock(&self.distributions)
                            .iter()
                            .any(|row| &row.place == place && self.is_running(row));
                        if let Err(failure) = inventory {
                            // An inconclusive inventory does not establish
                            // that a dated reading has been replaced.
                            tracing::warn!(
                                error = &failure as &(dyn std::error::Error + 'static),
                                "could not confirm the distribution's state"
                            );
                            return Ok(None);
                        }
                        if matches!(check, CommandCheck::RunningServer) || !running {
                            return Ok(None);
                        }
                    }
                    Err(error)
                }
            }
        } else {
            self.read_native_command(key, descriptor, path, cloud).await
        };
        let page = key.1.is_some() && matches!(check, CommandCheck::RunningDistribution);
        self.commit_check(key, Inspection { result, login }, page)
            .await
    }

    /// Stores an observation under the command lock and reconciles live builds.
    pub(in crate::ipc::handlers::driver) async fn commit_check(
        self: &Arc<Self>,
        key: &Key,
        inspection: Inspection,
        refresh: bool,
    ) -> Result<Option<Installed>, HandlerError> {
        let previous = self.stored(key).await?;
        let prior_target = previous.as_ref().and_then(|row| row.target.as_ref());
        let prior = previous.as_ref().map(|row| &row.installation);
        let checked_at = WireInstant::now();
        let (installation, installed) = match inspection.result {
            Ok(Some(build)) => {
                let report = build.version_report(self.providers.descriptor(&key.0)?);
                let parsed_version = report
                    .parsed_version
                    .and_then(|value| ProviderVersion::new(value).ok());
                let marker_source = build.update.marker_source(
                    self.lookup(key)?
                        .expect("a resolved command has an install table"),
                );
                let latest_version = prior.and_then(|prior| {
                    let ProviderInstallation::Installed { latest_version, .. } = prior else {
                        return None;
                    };
                    let version = parsed_version.as_ref().filter(|_| build.update.manual)?;
                    latest_version.clone().filter(|latest| {
                        prior_target == Some(&build.target)
                            && previous
                                .as_ref()
                                .and_then(|reading| reading.marker_source.as_ref())
                                == Some(&marker_source)
                            && matches!(
                                sidekicks_provider::installation::is_newer(version, latest),
                                Ok(true)
                            )
                    })
                });
                let display_version = parsed_version
                    .clone()
                    .or_else(|| report.raw_version.clone());
                (
                    ProviderInstallation::Installed {
                        can_update: build.update.manual,
                        raw_version: report.raw_version,
                        parsed_version: parsed_version.clone(),
                        latest_version,
                    },
                    Some(Installed {
                        parsed_version,
                        display_version,
                        marker_source,
                        build,
                    }),
                )
            }
            Ok(None) if self.lookup(key)?.is_none() => {
                (ProviderInstallation::NoBuildForSystem {}, None)
            }
            Ok(None) => (ProviderInstallation::NotInstalled {}, None),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    provider = %key.0, "the command check could not settle"
                );
                (ProviderInstallation::Indeterminate {}, None)
            }
        };
        let target = installed.as_ref().map(|current| &current.build.target);
        let source = installed
            .as_ref()
            .map(|current| current.marker_source.as_str());
        let statement = record_check(
            &key.0,
            key.1.as_ref(),
            &installation,
            target,
            installed
                .as_ref()
                .and_then(|current| current.build.cloud_commands),
            source,
            &checked_at,
        );
        let same_command = target
            .zip(prior_target)
            .is_some_and(|(new, old)| new.command_path == old.command_path);
        let before = prior.and_then(identified_version);
        let after = identified_version(&installation);
        let changed_build = target != prior_target || before != after;
        let policy_changed = matches!((prior, &installation),
            (Some(ProviderInstallation::Installed { can_update: old, .. }),
            ProviderInstallation::Installed { can_update: new, .. }) if old != new
        );
        let replaced = changed_build
            || policy_changed
            || source
                != previous
                    .as_ref()
                    .and_then(|reading| reading.marker_source.as_deref());
        let mut statements = vec![statement];
        if replaced && previous.is_some() {
            statements.push(record_update(&key.0, key.1.as_ref(), None));
        }
        let change = before
            .zip(after)
            .filter(|(old, new)| same_command && old != new);
        let record = match (target, change) {
            (Some(target), Some((from, to))) => self
                .build_change(key, target, to, Some(from))
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?,
            _ if prior.is_some_and(has_offer) && !has_offer(&installation) => {
                Some(BuildChange::Withdraw(key.0.clone(), key.1.clone()))
            }
            _ => None,
        };
        write_observation(&self.writer, &self.readers, statements, record)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        lock(&self.checks).entry(key.clone()).or_default().policy = installed
            .as_ref()
            .map(|current| current.build.update.clone());
        if replaced {
            self.clear_settled_update(key);
        }
        let inputs = self.settings.read().await?.settings;
        self.arm_watch(
            key,
            command_path(key, &inputs),
            installed.as_ref().map(|current| &current.build),
            inspection.login,
        );
        if installed.is_some() && (key.1.is_none() || refresh) {
            self.refresh_settings(key, &inputs).await?;
        }
        self.changes.send_replace(());
        // A new command, a replaced file or a first identifiable version needs a
        // fresh capability reading even when no session move can be established.
        let refresh_build = installed.is_some()
            && (changed_build || self.providers.contract_version(&key.0)?.is_none());
        if refresh_build || (refresh && (key.1.is_none() || installed.is_some())) {
            self.refresher.refresh_now().await;
        }
        // A session can still run an earlier build after a failed move. The
        // installation history alone cannot identify the session's version.
        if let Some(to_version) = after {
            self.providers
                .lookup(&key.0)?
                .move_to_provider_build(ProviderBuildTarget {
                    place: match &key.1 {
                        Some(Place::Wsl(place)) => Some(place.clone()),
                        None | Some(Place::Windows(_)) => None,
                    },
                    to_version: to_version.clone(),
                });
        }
        Ok(installed)
    }

    // A page joining an automatic check can request this after the reading has started.
    pub(super) async fn refresh_settings(
        &self,
        key: &Key,
        inputs: &MachineSettings,
    ) -> Result<(), HandlerError> {
        let values = inputs
            .provider_settings
            .as_map()
            .get(&key.0)
            .cloned()
            .unwrap_or_default();
        let path = command_path(key, inputs);
        if let Err(error) = self
            .providers
            .lookup(&key.0)?
            .refresh_place_settings(key.1.clone(), path, values)
            .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                provider = %key.0, "the provider's place settings could not be read"
            );
        }
        Ok(())
    }

    /// Lists distributions only on demand. Streaming cached state never launches a guest.
    pub(in crate::ipc::handlers::driver) async fn refresh_running(
        self: &Arc<Self>,
    ) -> Result<(), HandlerError> {
        self.discover().await?;
        let running = lock(&self.distributions)
            .iter()
            .filter(|row| row.version == 2 && self.is_running(row))
            .map(|row| Some(Place::Wsl(row.place.clone())))
            .chain([None])
            .collect::<Vec<_>>();
        self.queue_checks(&running, super::refresh::CheckRequest::Page);
        self.changes.send_replace(());
        Ok(())
    }
}

fn command_path(key: &Key, inputs: &MachineSettings) -> Option<String> {
    sidekicks_provider::installation::command_override(
        &inputs.provider_command_paths,
        &key.0,
        key.1.as_ref(),
    )
    .map(|path| path.as_str().to_owned())
}

fn has_offer(installation: &ProviderInstallation) -> bool {
    matches!(
        installation,
        ProviderInstallation::Installed {
            latest_version: Some(_),
            ..
        }
    )
}

fn identified_version(installation: &ProviderInstallation) -> Option<&ProviderVersion> {
    match installation {
        ProviderInstallation::Installed { parsed_version, .. } => parsed_version.as_ref(),
        ProviderInstallation::NotInstalled { .. }
        | ProviderInstallation::Indeterminate { .. }
        | ProviderInstallation::NoBuildForSystem { .. }
        | ProviderInstallation::DistributionNeedsWsl2 { .. } => None,
    }
}
