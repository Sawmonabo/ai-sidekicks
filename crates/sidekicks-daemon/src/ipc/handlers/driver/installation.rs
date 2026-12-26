//! One check per command at a time. Settings, install jobs and file events share its result.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{DistributionRefusalDetails, Place, WindowsPlace, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderPlaceReading, ProviderPlaceRequest,
};
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl::{self, Distribution};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::build_record::BuildRecordReaders;
use sidekicks_provider::capability::refresh::CapabilityRefresher;
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::installation::{
    StoredPlaceReading, UpdateReading, command_override, read_native_installation,
    read_place_readings,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

use super::DriverMethodReadError;
use crate::daemon::machine_settings::file::MachineSettingsFile;

mod check;
mod jobs;
mod progress;
mod refresh;
mod watch_commands;

type Key = (ProviderId, Option<Place>);

/// The settings rows and any saved distributions left out of this list.
pub(super) struct InstallationReadings {
    /// The entries for the native host and the distributions currently known.
    pub(super) places: Vec<ProviderPlaceReading>,
    /// Previously checked distributions with no current WSL 2 row.
    pub(super) missing_distributions: Vec<StoredPlaceReading>,
}

// A page may refresh the command during a marker request. Serialize competing
// marker requests separately so a slow network never blocks command discovery.
#[derive(Default)]
struct CommandChecks {
    command: Arc<AsyncMutex<()>>,
    marker: Arc<AsyncMutex<()>>,
    policy: Option<UpdateReading>,
}

/// The latest reading lives in the database. Only the running checks and jobs need a lock.
pub(crate) struct Installations {
    providers: Arc<ProviderRegistry>,
    search: Arc<ProviderCommandSearch>,
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    refresher: Arc<CapabilityRefresher>,
    scheduler: Arc<Scheduler>,
    readers: Arc<dyn BuildRecordReaders>,
    attempted: Mutex<HashMap<Key, jobs::Attempt>>,
    /// The same file the launchers read for command overrides.
    pub(super) settings: Arc<MachineSettingsFile>,
    spawner: Spawner,
    home: PathBuf,
    data: PathBuf,
    environment: watch::Sender<Arc<[(String, String)]>>,
    distributions: Mutex<Vec<Distribution>>,
    fetching: AsyncMutex<()>,
    checks: Mutex<HashMap<Key, CommandChecks>>,
    checking: Mutex<HashMap<Key, refresh::PlaceCheck>>,
    watchers: Mutex<HashMap<Key, watch_commands::CommandWatcher>>,
    jobs: Mutex<HashMap<Key, progress::Job>>,
    stop: CancellationToken,
    /// Sent after every committed change, including a distribution starting or stopping.
    pub(super) changes: watch::Sender<()>,
}

impl Installations {
    /// Shares command lookup and capability refresh with every provider session.
    pub(crate) fn new(
        services: &DriverServices,
        providers: Arc<ProviderRegistry>,
        writer: Arc<DatabaseWriter>,
        refresher: Arc<CapabilityRefresher>,
        settings: Arc<MachineSettingsFile>,
        environment: watch::Sender<Arc<[(String, String)]>>,
        readers: Arc<dyn BuildRecordReaders>,
    ) -> Arc<Self> {
        Arc::new(Self {
            providers,
            search: Arc::clone(&services.command_search),
            pool: Arc::clone(&services.pool),
            writer,
            refresher,
            settings,
            scheduler: Arc::clone(&services.scheduler),
            readers,
            attempted: Mutex::default(),
            spawner: services.spawner.clone(),
            home: services.home_folder.clone(),
            data: services.data_folder.clone(),
            environment,
            distributions: Mutex::default(),
            fetching: AsyncMutex::default(),
            checks: Mutex::default(),
            checking: Mutex::default(),
            jobs: Mutex::default(),
            watchers: Mutex::default(),
            stop: CancellationToken::new(),
            changes: services.ports.installation_changes.clone(),
        })
    }

    /// Places stopped at the latest list, which a Settings read must leave stopped.
    pub(super) fn stopped(&self) -> Option<UniqueList<WslPlace, 1, { usize::MAX }>> {
        let stopped = lock(&self.distributions)
            .iter()
            .filter(|distribution| distribution.version == 2 && !self.is_running(distribution))
            .map(|distribution| distribution.place.clone())
            .collect::<Vec<_>>();
        (!stopped.is_empty())
            .then(|| UniqueList::new(stopped).expect("distinct stopped distributions"))
    }

    /// Reads the current installation and last check in each place without invoking a provider.
    pub(super) async fn readings(
        &self,
        id: &ProviderId,
        paths: &ProviderCommandPathValues,
    ) -> Result<InstallationReadings, HandlerError> {
        // Sample before reading the store so a finishing check cannot clear its indicator on
        // an older reading. Its completion wakes the feed for the committed result.
        let checking: HashSet<_> = lock(&self.checking)
            .iter()
            .filter(|(_, state)| state.requested_by_page())
            .map(|(key, _)| key.clone())
            .collect();
        let provider = id.clone();
        let (native, rows) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let rows = read_place_readings(reader, &provider)?;
                let native = if let Some(native) = rows.iter().find(|row| row.place.is_none()) {
                    Some((native.installation.clone(), native.checked_at.clone()))
                } else {
                    read_native_installation(reader, &provider)?
                };
                Ok::<_, DriverMethodReadError>((native, rows))
            })
            .await?;
        let descriptor = self.providers.descriptor(id)?;
        let distributions = lock(&self.distributions);
        let multiple = distributions
            .iter()
            .any(|distribution| distribution.version == 2);
        let place = multiple.then_some(Place::Windows(WindowsPlace::Value));
        let (mut installation, checked_at) = native.unzip();
        if descriptor.command_lookup(PathRules::NATIVE).is_none() {
            installation = Some(ProviderInstallation::NoBuildForSystem {});
        }
        let mut readings = vec![ProviderPlaceReading {
            is_checking: checking
                .contains(&(id.clone(), None))
                .then(Default::default),
            command_path: command_override(paths, id, place.as_ref()).cloned(),
            place,
            installation,
            checked_at,
        }];
        if multiple {
            for distribution in distributions.iter() {
                let place = Some(Place::Wsl(distribution.place.clone()));
                let stored = rows.iter().find(|row| row.place == place);
                let installation = if distribution.version != 2 {
                    Some(ProviderInstallation::DistributionNeedsWsl2 {})
                } else if descriptor.command_lookup(PathRules::Posix).is_none() {
                    Some(ProviderInstallation::NoBuildForSystem {})
                } else {
                    stored.map(|row| row.installation.clone())
                };
                let command_path = command_override(paths, id, place.as_ref()).cloned();
                readings.push(ProviderPlaceReading {
                    is_checking: checking
                        .contains(&(id.clone(), place.clone()))
                        .then(Default::default),
                    place,
                    installation,
                    command_path,
                    checked_at: stored.map(|row| row.checked_at.clone()),
                });
            }
        }
        let missing_distributions = rows
            .into_iter()
            .filter(|row| {
                matches!(&row.place, Some(Place::Wsl(place)) if !distributions
                    .iter()
                    .any(|current| current.version == 2 && current.place == *place))
            })
            .collect();
        Ok(InstallationReadings {
            places: readings,
            missing_distributions,
        })
    }

    fn is_running(&self, distribution: &Distribution) -> bool {
        distribution.is_running || wsl::is_live(&self.spawner, &distribution.place)
    }

    async fn discover(&self) -> Result<(), HandlerError> {
        let _fetch = self.fetching.lock().await;
        let distributions = wsl::distributions(&self.spawner)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        lock(&self.watchers).retain(|(_, place), _| match place {
            Some(Place::Wsl(place)) => distributions
                .iter()
                .any(|row| row.place == *place && self.is_running(row)),
            _ => true,
        });
        *lock(&self.distributions) = distributions;
        self.changes.send_replace(());
        Ok(())
    }

    /// Validates a command row, then returns its storage key. Native readings survive changes to
    /// the list of distributions and never get a second row when Windows gains a label.
    pub(super) async fn key(&self, request: ProviderPlaceRequest) -> Result<Key, HandlerError> {
        self.providers.descriptor(&request.provider)?;
        if PathRules::NATIVE == PathRules::Windows {
            self.discover().await?;
        }
        self.known_key(request)
    }

    fn subscription_key(&self, request: ProviderPlaceRequest) -> Result<Key, HandlerError> {
        self.providers.descriptor(&request.provider)?;
        self.known_key(request)
    }

    fn known_key(&self, request: ProviderPlaceRequest) -> Result<Key, HandlerError> {
        let distributions = lock(&self.distributions);
        let multiple = distributions
            .iter()
            .any(|distribution| distribution.version == 2);
        let place = match request.place {
            None if multiple => {
                return Err(DomainError::new(
                    "Choose where to run this command.",
                    RefusalCode::ProviderPlaceRequired,
                )
                .into());
            }
            Some(_) if PathRules::NATIVE != PathRules::Windows => {
                return Err(DomainError::new(
                    "This computer has only one place.",
                    RefusalCode::ProviderPlaceNotOffered,
                )
                .into());
            }
            Some(Place::Wsl(place)) => {
                let details = DistributionRefusalDetails {
                    distro: place.distro.clone(),
                };
                match distributions
                    .iter()
                    .find(|distribution| distribution.place == place)
                {
                    None => {
                        return Err(DomainError::new(
                            "The distribution was removed.",
                            RefusalCode::ProviderDistributionNotFound,
                        )
                        .with_detail(details)
                        .into());
                    }
                    Some(distribution) if distribution.version != 2 => {
                        return Err(DomainError::new(
                            "This distribution needs WSL 2.",
                            RefusalCode::ProviderDistributionNeedsWsl2,
                        )
                        .with_detail(details)
                        .into());
                    }
                    Some(_) => Some(Place::Wsl(place)),
                }
            }
            _ => None,
        };
        Ok((request.provider, place))
    }

    /// Serializes a launch, file change and manual check of the same command.
    pub(super) fn check_lock(&self, key: &Key) -> Arc<AsyncMutex<()>> {
        Arc::clone(&lock(&self.checks).entry(key.clone()).or_default().command)
    }

    fn policy_matches(&self, key: &Key, policy: &UpdateReading) -> bool {
        lock(&self.checks)
            .get(key)
            .and_then(|check| check.policy.as_ref())
            == Some(policy)
    }
}
