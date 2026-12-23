//! Choosing where to run a provider's account commands when no session names a place.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::account::errors::ProviderAccountRegistryError;
use crate::command_search::ProviderCommandSearch;
use crate::driver::contract::error::DriverError;
use crate::driver::{HelperModeServices, ProviderDescriptor};
use crate::installation::{preferred_distribution, read_native_installation};
use crate::wsl::{GuestAccountRequest, GuestHome, account_guest};

/// Prepares the preferred distribution only when the native provider is absent. The provider
/// still resolves its own executable in that distribution, honoring its command override.
pub async fn preferred_guest(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    account: Option<GuestAccountRequest<'_>>,
) -> Result<Option<Arc<GuestHome>>, DriverError> {
    if !wsl::is_host(spawner) {
        return Ok(None);
    }
    let provider = descriptor.provider_id();
    let native = pool
        .read(ReadLength::Short, move |reader| {
            read_native_installation(reader, &provider).map_err(ProviderAccountRegistryError::from)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    if matches!(native, Some((ProviderInstallation::Installed { .. }, _))) {
        return Ok(None);
    }
    let distributions = wsl::distributions(spawner)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let provider = descriptor.provider_id();
    let place = pool
        .read(ReadLength::Short, move |reader| {
            preferred_distribution(reader, &provider, &distributions)
                .map_err(ProviderAccountRegistryError::from)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let Some(place) = place else {
        return Ok(None);
    };
    account_guest(spawner, search, descriptor, &place, account)
        .await
        .map(Some)
}

impl HelperModeServices {
    /// Finds an offline sign-out's command without creating a local account home.
    /// Fails if the configured distribution cannot serve the command.
    pub async fn sign_out_guest(
        &self,
        descriptor: &ProviderDescriptor,
        account: &ProviderAccountId,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let Some(place) = self.account_distributions.get(&descriptor.provider_id()) else {
            return Ok(None);
        };
        let guest =
            account_guest(&self.spawner, &self.command_search, descriptor, place, None).await?;
        guest
            .check_account_home(&self.spawner, descriptor, account)
            .await?;
        Ok(Some(guest))
    }
}
