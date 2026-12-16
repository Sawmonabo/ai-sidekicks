//! Provider settings and the commands that change a person's own installation.

use futures::future::BoxFuture;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{ProviderDeclarationId, ProviderRow};
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use tokio::sync::watch;

use super::error::DriverError;
use super::params_and_results::ApplyRowValueParams;

/// A switch backed by a provider command. Its progress belongs to the declared row.
pub trait ProviderAction: Send + Sync {
    /// The row drawn for this command.
    fn row_id(&self) -> ProviderDeclarationId;

    /// Starts or stops the command in one place. A stop with no running command is refused.
    /// The driver notifies every subscriber when the row changes.
    fn update(
        &self,
        place: Option<Place>,
        enabled: Option<bool>,
        changes: watch::Sender<()>,
    ) -> Result<(), DriverError>;
}

/// Each driver's declarations, stored values and installed actions.
pub trait ProviderSettings: Send + Sync {
    /// Reads the provider's own rows in the same order as its command readings.
    fn read_rows<'a>(
        &'a self,
        app_values: ProviderRowValues,
        places: &'a [ProviderPlaceReading],
    ) -> BoxFuture<'a, Result<Vec<ProviderRow>, DriverError>>;

    /// Refreshes an installed command's settings after a check, leaving unchecked places asleep.
    fn refresh_place_settings(
        &self,
        place: Option<Place>,
        command: Option<String>,
        app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<(), DriverError>>;

    /// The values applied at startup where the app has stored none.
    fn row_defaults(&self) -> ProviderRowValues {
        ProviderRowValues::default()
    }

    /// Applies a checked value in its place. A stored choice read only at session start needs no act.
    fn apply_row_value(
        &self,
        _params: ApplyRowValueParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// The optional command that installs or removes the terminal plugin.
    fn terminal_plugin(&self) -> Option<&dyn ProviderAction> {
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ProviderSettings for super::MockProviderDriver {
    fn read_rows<'a>(
        &'a self,
        _app_values: ProviderRowValues,
        _places: &'a [ProviderPlaceReading],
    ) -> BoxFuture<'a, Result<Vec<ProviderRow>, DriverError>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }

    fn refresh_place_settings(
        &self,
        _place: Option<Place>,
        _command: Option<String>,
        _app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}
