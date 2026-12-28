//! Provider settings and the commands that change a person's own installation.

use futures::future::BoxFuture;
use sidekicks_contracts::machine::settings::{
    ProviderRowValue, ProviderRowValues, ProviderSettingValues,
};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{
    ProviderChoiceOption, ProviderChoiceOptions, ProviderDeclarationId, ProviderDeclarationText,
    ProviderRow, ProviderSettingControl, ProviderValueText,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use tokio::sync::watch;

use super::error::DriverError;
use super::params_and_results::ApplyRowValueParams;
use crate::driver::session_inspector::{AppliedAutoMemory, UpdateAutoMemoryParams};

/// One default per provider, independent of account, installation and project.
pub const AUTO_MEMORY_ROW_ID: &str = "autoMemory";

fn auto_memory_id() -> ProviderDeclarationId {
    ProviderDeclarationId::new(AUTO_MEMORY_ROW_ID.to_owned()).expect("a valid setting id")
}

/// Read a shared On or Off choice, preserving an unset provider default.
pub fn read_boolean_choice(rows: &ProviderRowValues, id: &ProviderDeclarationId) -> Option<bool> {
    let ProviderRowValue::Value(Some(value)) = rows.as_map().get(id)? else {
        return None;
    };
    value.as_str().parse().ok()
}

/// A session choice wins over the provider default. Leave the provider's own settings
/// untouched when neither has been chosen.
pub fn resolve_auto_memory(
    session: Option<bool>,
    settings: &ProviderSettingValues,
    provider: &ProviderId,
) -> Option<bool> {
    session.or_else(|| read_boolean_choice(settings.as_map().get(provider)?, &auto_memory_id()))
}

/// The same global choice for each driver that supports session memory. A per-place switch
/// would tie a preference to the command that runs the session.
pub fn auto_memory_row(rows: &ProviderRowValues) -> ProviderRow {
    boolean_choice_row(
        rows,
        auto_memory_id(),
        "Auto memory",
        "Applies across accounts when a session starts without its own choice",
        None,
    )
}

/// One On or Off choice across all places. An unset default follows the provider.
pub fn boolean_choice_row(
    rows: &ProviderRowValues,
    id: ProviderDeclarationId,
    label: &str,
    line: &str,
    default: Option<bool>,
) -> ProviderRow {
    let selected = read_boolean_choice(rows, &id).or(default);
    let text =
        |words: &str| ProviderDeclarationText::new(words.to_owned()).expect("short setting text");
    let value = |enabled: bool| {
        ProviderValueText::new(enabled.to_string()).expect("a boolean fits a setting")
    };
    let options = [(true, "On"), (false, "Off")]
        .into_iter()
        .map(|(enabled, label)| ProviderChoiceOption {
            value: value(enabled),
            label: text(label),
            line: None,
            unavailable_reason: None,
        })
        .collect();
    ProviderRow::Setting {
        id,
        label: text(label),
        line: Some(text(line)),
        control: ProviderSettingControl::Choice {
            value: selected.map(value),
            none_label: default.is_none().then(|| text("Use provider settings")),
            options: ProviderChoiceOptions::new(options).expect("two choices fit a setting"),
        },
    }
}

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

    /// Applies one Auto memory choice and hands back any undo needed if the save fails.
    /// Fails if the provider cannot complete or account for the change.
    fn update_auto_memory(
        &self,
        params: UpdateAutoMemoryParams,
    ) -> BoxFuture<'_, Result<AppliedAutoMemory<'_>, DriverError>>;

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

    fn update_auto_memory(
        &self,
        _params: UpdateAutoMemoryParams,
    ) -> BoxFuture<'_, Result<AppliedAutoMemory<'_>, DriverError>> {
        unreachable!("the mock provider has no session memory to update")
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
