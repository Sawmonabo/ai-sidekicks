//! An offline mode owns the data lock but must not open a second database writer. Record
//! launches in memory until the restore publishes them or the erase removes them.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, InstalledRuntime, RuntimeStore, StorageRemoval};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::connection::writer_open::{DAEMON_DATABASE_FILE_NAME, has_schema};
use sidekicks_store::database::stored_column::text_column;

use super::store::installed_runtime;
use crate::daemon::release_version::this_build_release_version;
use crate::data_acts::mode_outcome::{hold_data_folder, not_started, run_data_folder_mode};

/// An offline operation cannot write a database that it is replacing or deleting. Keep its
/// successful launches until it can publish the new records or remove the installations.
#[derive(Default)]
pub(crate) struct OfflineRuntimes(Mutex<HashMap<WslPlace, InstalledRuntime>>);

impl OfflineRuntimes {
    /// Starts with this computer's installations so an offline launch can roll back too.
    pub(crate) fn configure(
        spawner: &Spawner,
        data: &Path,
        is_isolated: bool,
        installed: HashMap<WslPlace, InstalledRuntime>,
    ) -> io::Result<Arc<Self>> {
        let store = Arc::new(Self(Mutex::new(installed)));
        wsl::configure(
            spawner,
            wsl::RuntimeConfig {
                data: data.to_owned(),
                is_isolated,
                version: this_build_release_version(),
                archive: sidekicks_client::service_update::runtime_archive,
                store: store.clone(),
            },
        )?;
        Ok(store)
    }

    /// The current installations, including those this operation did not need to start.
    pub(crate) fn installed_runtimes(&self) -> HashMap<WslPlace, InstalledRuntime> {
        lock(&self.0).clone()
    }
}

impl RuntimeStore for OfflineRuntimes {
    fn installed(&self, place: WslPlace) -> BoxFuture<'_, io::Result<Option<InstalledRuntime>>> {
        Box::pin(async move { Ok(lock(&self.0).get(&place).cloned()) })
    }

    fn report(&self, change: wsl::Availability) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            // Availability failures already reach the offline caller through the request.
            // There is no live session log to receive a notice.
            if let wsl::Availability::Inventory(places) = change {
                lock(&self.0).retain(|place, _| places.contains(place));
            }
            Ok(())
        })
    }

    fn record(&self, place: WslPlace, runtime: InstalledRuntime) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            lock(&self.0).insert(place, runtime);
            Ok(())
        })
    }
}

/// Removes the guest runtimes under the data lock after the host service has stopped.
pub(crate) fn uninstall() -> ExitCode {
    run_data_folder_mode("uninstall", None, |folders| async move {
        let lock = match hold_data_folder(&folders.data_folder).await {
            Ok(lock) => lock,
            Err(outcome) => return outcome,
        };
        let spawner = match Spawner::new(tokio::runtime::Handle::current()) {
            Ok(spawner) => spawner,
            Err(error) => return not_started("could not start the distribution cleanup", &error),
        };
        let installed = match locked_installations(lock.root()).await {
            Ok(installed) => installed,
            Err(error) => return not_started("could not read the WSL installations", &error),
        };
        match remove_installations(&spawner, lock.root(), &installed, StorageRemoval::Uninstall)
            .await
        {
            Ok(()) => DaemonModeOutcome::Result(()),
            Err(error) => not_started("could not remove the distribution installations", &error),
        }
    })
}

/// Unmounts the host folder before deleting its contents. A failed cleanup keeps the host
/// folder and its runtime records for a retry. Removed distributions no longer have a disk.
pub(crate) async fn remove_installations(
    spawner: &Spawner,
    root: &RemovalRoot,
    installations: &HashMap<WslPlace, InstalledRuntime>,
    action: StorageRemoval<'_>,
) -> io::Result<()> {
    root.verify()?;
    if installations.is_empty() {
        return Ok(());
    }
    let mut failures = Vec::new();
    // Discovery after a stop uses a fresh spawner, independent of the stopped host.
    let cleanup = Spawner::new(tokio::runtime::Handle::current())?;
    for distribution in wsl::cleanup_inventory(&cleanup).await? {
        let place = &distribution.place;
        if let Some(runtime) = installations.get(place)
            && let Err(error) = wsl::remove_storage(
                &cleanup,
                place,
                &runtime.home,
                root.path(),
                root.held()?,
                wsl::is_isolated_host(spawner),
                action,
            )
            .await
        {
            failures.push(format!("{}: {error}", place.distro.as_str()));
        }
    }
    root.verify()?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "could not remove the distribution storage in {}",
            failures.join(", ")
        )))
    }
}

/// Select the offline installation inventory before any guest operation.
pub(crate) async fn locked_installations(
    root: &RemovalRoot,
) -> io::Result<HashMap<WslPlace, InstalledRuntime>> {
    let selected = root.clone();
    tokio::task::spawn_blocking(move || {
        selected.verify()?;
        let installed = read_installations(selected.path())?;
        selected.verify()?;
        Ok(installed)
    })
    .await?
}

/// Read installations for backup destination validation without opening a writer.
pub(crate) fn read_installations(data: &Path) -> io::Result<HashMap<WslPlace, InstalledRuntime>> {
    let database = data.join(DAEMON_DATABASE_FILE_NAME);
    if !database.try_exists()? {
        return Ok(HashMap::new());
    }
    let connection = open_database_reader(&database, 0).map_err(io::Error::other)?;
    if !has_schema(&connection).map_err(io::Error::other)? {
        return Ok(HashMap::new());
    }
    query_installations(&connection)
}

/// Read the installations in an already selected local database. An invalid
/// installation or failed query must not be mistaken for an empty inventory.
pub(crate) fn query_installations(
    connection: &Connection,
) -> io::Result<HashMap<WslPlace, InstalledRuntime>> {
    let mut query = connection
        .prepare("SELECT version, digest, home, distro FROM wsl_runtimes")
        .map_err(io::Error::other)?;
    query
        .query_map([], |row| {
            let distro = text_column(row, 3, |value| {
                DistroName::new(value).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
            })?;
            Ok((WslPlace { distro }, installed_runtime(row)?))
        })
        .map_err(io::Error::other)?
        .collect::<rusqlite::Result<_>>()
        .map_err(io::Error::other)
}
