//! Provider command preferences follow the place that runs the command.

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_platforms::wsl::Distribution;

use super::read_place_readings;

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

/// The first installed WSL 2 command in the system's order, with its default first, only when
/// no native command is installed. Reads stored results without starting a distribution.
pub fn preferred_distribution(
    reader: &Connection,
    provider: &ProviderId,
    distributions: &[Distribution],
) -> rusqlite::Result<Option<WslPlace>> {
    let readings = read_place_readings(reader, provider)?;
    let installed = |place: Option<&Place>| {
        readings.iter().any(|reading| {
            same_place(reading.place.as_ref(), place)
                && matches!(reading.installation, ProviderInstallation::Installed { .. })
        })
    };
    if installed(None) {
        return Ok(None);
    }
    Ok(distributions
        .iter()
        .filter(|distribution| {
            distribution.version == 2 && installed(Some(&Place::Wsl(distribution.place.clone())))
        })
        .min_by_key(|distribution| !distribution.is_default)
        .map(|distribution| distribution.place.clone()))
}
