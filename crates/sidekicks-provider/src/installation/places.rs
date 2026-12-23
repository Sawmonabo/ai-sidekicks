//! Provider command preferences follow the place that runs the command.

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_platforms::wsl::Distribution;

use super::{StoredPlaceReading, read_place_readings};
use crate::account::errors::ProviderAccountRegistryError;
use crate::driver::contract::error::DriverError;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

/// The person's path, or auto-detection. The native place can gain or lose its Windows label
/// when distributions are added or removed.
pub fn command_override<'a>(
    paths: &'a ProviderCommandPathValues,
    provider: &ProviderId,
    place: Option<&Place>,
) -> Option<&'a FilesystemPath> {
    let paths = paths.as_map().get(provider)?.as_slice();
    paths
        .iter()
        .find(|entry| entry.place.as_ref() == place)
        .or_else(|| {
            paths
                .iter()
                .find(|entry| same_place(entry.place.as_ref(), place))
        })
        .map(|entry| &entry.path)
}

/// Whether two command readings refer to the same place, independent of the native row's label.
pub fn same_place(left: Option<&Place>, right: Option<&Place>) -> bool {
    matches!(
        (left, right),
        (
            None | Some(Place::Windows(_)),
            None | Some(Place::Windows(_))
        )
    ) || left == right
}

/// The last native check without starting a provider. Fails if the store cannot be read.
pub async fn native_installation(
    pool: &DatabaseReadPool,
    provider: ProviderId,
) -> Result<Option<ProviderInstallation>, DriverError> {
    pool.read(ReadLength::Short, move |reader| {
        super::read_native_installation(reader, &provider)
            .map(|found| found.map(|(installation, _)| installation))
            .map_err(ProviderAccountRegistryError::from)
    })
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))
}

/// The first installed WSL 2 command in the system's order, with its default first, only when
/// no native command is installed. Reads stored results without starting a distribution.
pub fn preferred_distribution(
    reader: &Connection,
    provider: &ProviderId,
    distributions: &[Distribution],
) -> rusqlite::Result<Option<WslPlace>> {
    let readings = read_place_readings(reader, provider)?;
    if installed(&readings, None) {
        return Ok(None);
    }
    Ok(distributions
        .iter()
        .filter(|distribution| {
            distribution.version == 2
                && installed(&readings, Some(&Place::Wsl(distribution.place.clone())))
        })
        .min_by_key(|distribution| !distribution.is_default)
        .map(|distribution| distribution.place.clone()))
}

fn installed(readings: &[StoredPlaceReading], place: Option<&Place>) -> bool {
    readings.iter().any(|reading| {
        same_place(reading.place.as_ref(), place)
            && matches!(reading.installation, ProviderInstallation::Installed { .. })
    })
}

/// The installations whose conversation stores an explicit import opens, including stopped
/// distributions. A single-place machine reads the native store directly.
pub async fn import_places(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    provider: &ProviderId,
) -> Result<Vec<Option<WslPlace>>, DriverError> {
    if !wsl::is_host(spawner) {
        return Ok(vec![None]);
    }
    let distributions = wsl::distributions(spawner)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    if !distributions
        .iter()
        .any(|distribution| distribution.version == 2)
    {
        return Ok(vec![None]);
    }
    let provider = provider.clone();
    let (readings, native) = pool
        .read(ReadLength::Short, move |reader| {
            let readings = read_place_readings(reader, &provider)?;
            let native = match readings
                .iter()
                .find(|row| same_place(row.place.as_ref(), None))
            {
                Some(row) => matches!(row.installation, ProviderInstallation::Installed { .. }),
                None => matches!(
                    super::read_native_installation(reader, &provider)?,
                    Some((ProviderInstallation::Installed { .. }, _))
                ),
            };
            Ok::<_, ProviderAccountRegistryError>((readings, native))
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let mut places = Vec::new();
    if native {
        places.push(None);
    }
    for distribution in distributions {
        if distribution.version == 2
            && installed(&readings, Some(&Place::Wsl(distribution.place.clone())))
        {
            places.push(Some(distribution.place));
        }
    }
    Ok(places)
}
