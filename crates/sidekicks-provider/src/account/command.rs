//! Choosing where to run a provider's account commands when no session names a place.

use std::sync::Arc;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::{ProviderInstallation, ProviderPlaceReading};
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::account::errors::ProviderAccountRegistryError;
use crate::command_search::ProviderCommandSearch;
use crate::driver::contract::error::DriverError;
use crate::driver::{HelperModeServices, ProviderDescriptor};
use crate::installation::{native_installation, preferred_distribution};
use crate::wsl::{GuestAccountRequest, GuestHome, GuestTarget, account_guest};

/// Prepares the preferred distribution only when the native provider is absent. The provider
/// still resolves its own executable in that distribution, honoring its command override.
pub async fn preferred_guest(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    account: Option<GuestAccountRequest<'_>>,
) -> Result<Option<Arc<GuestHome>>, DriverError> {
    let Some(place) = preferred_account_place(spawner, pool, descriptor).await? else {
        return Ok(None);
    };
    account_guest(spawner, search, descriptor, &place, account)
        .await
        .map(Some)
}

/// Uses the first installed command in the page's existing system order. Capability
/// reads without rows use the usual account selection. Neither can start a guest.
pub async fn passive_guest(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    places: Option<&[ProviderPlaceReading]>,
    account: Option<GuestAccountRequest<'_>>,
) -> Result<Option<Arc<GuestHome>>, DriverError> {
    let selected = match places {
        Some(rows) => rows
            .iter()
            .find(|row| {
                matches!(
                    row.installation,
                    Some(ProviderInstallation::Installed { .. })
                )
            })
            .and_then(|row| match &row.place {
                Some(Place::Wsl(place)) => Some(place.clone()),
                _ => None,
            }),
        None => preferred_account_place(spawner, pool, descriptor).await?,
    };
    let Some(place) = selected else {
        return Ok(None);
    };
    account_guest(
        spawner,
        search,
        descriptor,
        GuestTarget::Running(&place),
        account,
    )
    .await
    .map(Some)
}

/// Chooses the account command's place without preparing a home or starting a distribution.
/// A native command takes precedence. A read failure leaves the choice unknown.
pub async fn preferred_account_place(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    descriptor: &ProviderDescriptor,
) -> Result<Option<WslPlace>, DriverError> {
    if !wsl::is_host(spawner) {
        return Ok(None);
    }
    let native = native_installation(pool, descriptor.provider_id()).await?;
    if matches!(native, Some(ProviderInstallation::Installed { .. })) {
        return Ok(None);
    }
    let distributions = wsl::distributions(spawner)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let provider = descriptor.provider_id();
    pool.read(ReadLength::Short, move |reader| {
        preferred_distribution(reader, &provider, &distributions)
            .map_err(ProviderAccountRegistryError::from)
    })
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))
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
