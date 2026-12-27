//! Only installed, already running distributions can take a terminal lookup.
//! Keep the provider's config folder in its own spelling through the whole exchange.

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_platforms::{PathRules, wsl};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::installation::read_place_readings;
use sidekicks_provider::wsl::{GuestTarget, account_guest};
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::live_sessions::{ClaudeRegistryHome, read_driver_registry_homes};
use crate::plugins::command::guest_plugin_folder;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;

/// Query the same distribution installations as the inbox listener. A host-only
/// command must not be used as a fallback for a distribution's missing command.
pub(super) async fn terminal_homes(
    sources: &ClaudeSpawnSources,
) -> Result<Vec<ClaudeRegistryHome>, DriverError> {
    let spawner = &sources.spawner;
    if !wsl::is_host(spawner) || wsl::is_isolated_host(spawner) {
        return read_driver_registry_homes(sources).await;
    }
    let readings = sources
        .pool
        .read(ReadLength::Short, |reader| {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(read_place_readings(
                reader,
                &DESCRIPTOR.provider_id(),
            )?)
        })
        .await
        .map_err(DriverError::Internal)?;
    let mut homes = if readings.is_empty()
        || readings.iter().any(|row| {
            !matches!(row.place, Some(Place::Wsl(_)))
                && matches!(row.installation, ProviderInstallation::Installed { .. })
        }) {
        read_driver_registry_homes(sources).await?
    } else {
        Vec::new()
    };
    let running = wsl::running_distributions(spawner).borrow().clone();
    let registry = &sources.ports.provider_account_registry;
    let accounts = registry
        .require_port()
        .map_err(internal)?
        .list(Some(DESCRIPTOR.provider_id()))
        .await
        .map_err(internal)?;
    for reading in readings {
        let Some(Place::Wsl(place)) = reading.place else {
            continue;
        };
        if !running.contains(&place)
            || !matches!(reading.installation, ProviderInstallation::Installed { .. })
        {
            continue;
        }
        let target = GuestTarget::Running(&place);
        let guest =
            account_guest(spawner, &sources.command_search, &DESCRIPTOR, target, None).await?;
        let folder = guest_plugin_folder(&guest);
        if folder
            .to_str()
            .is_some_and(|path| PathRules::Posix.is_absolute(path))
            && !guest
                .is_managed_profile(spawner, &folder)
                .await
                .map_err(internal)?
        {
            homes.push(ClaudeRegistryHome::Distribution { guest, folder });
        }
        for account in accounts
            .iter()
            .filter(|account| account.distribution_homes.contains(&place))
        {
            let guest = account_guest(
                spawner,
                &sources.command_search,
                &DESCRIPTOR,
                target,
                Some((&account.account_id, registry)),
            )
            .await?;
            let folder = guest
                .account
                .as_ref()
                .expect("an account home was requested")
                .local
                .clone();
            homes.push(ClaudeRegistryHome::Distribution { guest, folder });
        }
    }
    Ok(homes)
}
