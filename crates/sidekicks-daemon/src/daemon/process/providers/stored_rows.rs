//! The providers' Settings rows applied at the daemon's start: each row's stored value over its
//! driver's default, place by place, before anything provider-facing runs.

use std::collections::BTreeSet;

use futures::future::join_all;
use serde_json::{Map, Value};
use sidekicks_contracts::machine::settings::{ProviderRowValue, ProviderSettingValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{ProviderDeclarationId, ProviderValue};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderInstallation;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ApplyRowValueParams;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::installation::native_installation;
use sidekicks_std::error_description::describe_error;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio_util::sync::CancellationToken;

use crate::daemon::machine_settings::file::MachineSettingsFile;

/// Applies to every driver its Settings rows' values, all drivers at once, each one
/// `settings_file` stores over the driver's default, before anything provider-facing runs: a
/// provider with a lasting service joins it here, or starts it on the same socket, before any
/// session's recovery or capability read reaches for it. Each driver's own start bound is the only
/// bound, and `stop` ends the wait where it stands. A row that fails to apply, or a settings file
/// that cannot be read, is logged and the start goes on. A value changed later is applied by the
/// provider settings' update, through the same driver call.
pub(crate) async fn apply_stored_rows(
    registry: &ProviderRegistry,
    settings_file: &MachineSettingsFile,
    pool: &DatabaseReadPool,
    stop: &CancellationToken,
) {
    let applying = async {
        match settings_file.read().await {
            Ok(reading) => {
                apply_row_values(registry, &reading.settings.provider_settings, pool).await;
            }
            Err(error) => tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "the providers' stored settings could not be read, so none was applied"
            ),
        }
    };
    tokio::select! {
        () = applying => {}
        () = stop.cancelled() => {}
    }
}

// Applies to every driver its rows' values, all drivers at once: each value `stored` holds for a
// row over the driver's default for it, place by place.
async fn apply_row_values(
    registry: &ProviderRegistry,
    stored: &ProviderSettingValues,
    pool: &DatabaseReadPool,
) {
    join_all(registry.drivers().map(|(provider, driver)| async move {
        // A successful command check applies these switches when an installation appears.
        // Still retire disabled services, even if the program was removed in the meantime.
        let absent = match native_installation(pool, provider.clone()).await {
            Ok(installation) => matches!(
                installation,
                None | Some(ProviderInstallation::NotInstalled {})
            ),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Could not read the provider installation before applying settings"
                );
                false
            }
        };
        let stored_rows = stored
            .as_map()
            .get(provider)
            .map_or_default(|rows| rows.as_map().clone());
        let mut defaults = driver.row_defaults().into_map();
        let row_ids: BTreeSet<ProviderDeclarationId> =
            defaults.keys().chain(stored_rows.keys()).cloned().collect();
        for row_id in row_ids {
            let mut values = defaults.remove(&row_id).map_or_default(placed_values);
            let stored_row = stored_rows.get(&row_id).cloned();
            for (place, value) in stored_row.map_or_default(placed_values) {
                // A distribution applies its rows only once its own command is checked.
                // Starting the native daemon must leave a stopped distribution asleep.
                if matches!(place, Some(Place::Wsl(_))) {
                    continue;
                }
                match values.iter_mut().find(|(placed, _)| {
                    sidekicks_provider::installation::same_place(placed.as_ref(), place.as_ref())
                }) {
                    Some(placed) => placed.1 = value,
                    None => values.push((place, value)),
                }
            }
            for (place, value) in values {
                if absent && matches!(value, Some(ProviderValue::Switch(true))) {
                    continue;
                }
                let applied = driver
                    .apply_row_value(ApplyRowValueParams {
                        row_id: row_id.clone(),
                        place,
                        value,
                    })
                    .await;
                if let Err(error) = applied {
                    report_row_apply_failure(provider, &row_id, &error);
                }
            }
        }
    }))
    .await;
}

// A row's value as each place's value: a switch's entry in each place it names, else one value
// naming no place.
fn placed_values(value: ProviderRowValue) -> Vec<(Option<Place>, Option<ProviderValue>)> {
    match value {
        ProviderRowValue::Places(switches) => switches
            .as_slice()
            .iter()
            .map(|switch| {
                (
                    switch.place.clone(),
                    Some(ProviderValue::Switch(switch.enabled)),
                )
            })
            .collect(),
        ProviderRowValue::Value(text) => vec![(None, text.map(ProviderValue::Text))],
    }
}

fn report_row_apply_failure(
    provider: &ProviderId,
    row_id: &ProviderDeclarationId,
    error: &DriverError,
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: provider.clone(),
        provider_account_id: None,
        kind: DriverDiagnosticKind::SettingsRowApplyFailed,
        raw_wire_type: None,
        disposition_reason: "settings row value not applied at the start; applied again at the \
                             next change"
            .to_owned(),
        details: Map::from_iter([
            ("rowId".to_owned(), Value::from(row_id.as_str())),
            ("message".to_owned(), Value::from(describe_error(error))),
        ]),
    });
}
