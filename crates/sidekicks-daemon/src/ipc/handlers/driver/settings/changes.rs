//! One change writes only the provider members of the latest file, then returns a fresh section.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{
    ProviderCommandPath, ProviderCommandPaths, ProviderKnobs, ProviderRowValue,
};
use sidekicks_contracts::provider::declaration::{
    ProviderPlaceSwitch, ProviderPlaceSwitches, ProviderValue,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderPlaceRequest, ProviderProbe, ProviderSettingsResponse,
    ProviderUpdate, ProviderUpdateRequest,
};
use sidekicks_contracts::wire::record::Record;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::contract::params_and_results::{
    ApplyRowValueParams, ListModelsParams,
};
use sidekicks_provider::installation::same_place;
use sidekicks_provider::wsl::CommandCheck;
use sidekicks_session::readings::context::ProviderCompactionStops;
use tokio::sync::watch;

use super::{DriverMethodSources, Installations, SectionSettings, read_section};

/// Services shared by all changes to a provider section.
pub(super) struct Changes {
    /// Registered drivers and the catalog.
    pub(super) sources: Arc<DriverMethodSources>,
    /// The command readings and their progress streams.
    pub(super) installations: Arc<Installations>,
    stops: watch::Receiver<ProviderCompactionStops>,
}

/// Registers changes, manual checks and the terminal plugin switch.
pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
    installations: &Arc<Installations>,
    stops: watch::Receiver<ProviderCompactionStops>,
) -> Result<(), RegistrationError> {
    let updates = Arc::new(Changes {
        sources: Arc::clone(sources),
        installations: Arc::clone(installations),
        stops,
    });
    super::plugin::register(registry, &updates)?;
    let checks = Arc::clone(&updates);
    registry.register::<ProviderProbe, _>(
        move |request: ProviderPlaceRequest, _context: HandlerContext| {
            let checks = Arc::clone(&checks);
            async move {
                let key = checks.installations.key(request).await?;
                checks.installations.check(&key, true).await?;
                checks.section(&key.0).await
            }
            .boxed()
        },
    )?;
    registry.register::<ProviderUpdate, _>(
        move |request: ProviderUpdateRequest, _context: HandlerContext| {
            let updates = Arc::clone(&updates);
            async move {
                let provider = updates.update(request).await?;
                updates.section(&provider).await
            }
            .boxed()
        },
    )
}

impl Changes {
    /// Returns the latest section after the requested change settles.
    pub(super) async fn section(
        &self,
        provider: &ProviderId,
    ) -> Result<ProviderSettingsResponse, HandlerError> {
        let inputs = SectionSettings::from(&self.installations.settings.read().await?.settings);
        let settings = read_section(
            &self.sources,
            &inputs,
            &self.stops,
            &self.installations,
            provider,
        )
        .await?;
        Ok(ProviderSettingsResponse {
            settings,
            stopped_distributions: self.installations.stopped(),
        })
    }

    async fn knobs(
        &self,
        provider: ProviderId,
        change: impl FnOnce(&mut ProviderKnobs) + Send,
    ) -> Result<ProviderId, HandlerError> {
        self.sources.providers.descriptor(&provider)?;
        self.installations
            .settings
            .update_provider(|members| {
                let mut knobs = std::mem::take(members.knobs).into_map();
                change(knobs.entry(provider.clone()).or_default());
                *members.knobs = Record::new(knobs).expect("provider ids are record keys");
            })
            .await?;
        Ok(provider)
    }

    async fn update(&self, request: ProviderUpdateRequest) -> Result<ProviderId, HandlerError> {
        let installations = &self.installations;
        match request {
            ProviderUpdateRequest::CommandPath {
                provider,
                place,
                command_path,
            } => {
                let key = installations
                    .key(ProviderPlaceRequest {
                        provider: provider.clone(),
                        place: place.clone(),
                    })
                    .await?;
                let _guard = installations.check_lock(&key).lock_owned().await;
                let checked = installations
                    .inspect(
                        &key,
                        command_path.as_ref().map(|path| path.as_str().to_owned()),
                        CommandCheck::RunningDistribution,
                    )
                    .await?;
                if command_path.is_some() && !matches!(checked.result, Ok(Some(_))) {
                    return Err(DomainError::new(
                        "This command could not run.",
                        RefusalCode::ProviderCommandPathNotRunnable,
                    )
                    .into());
                }
                installations
                    .settings
                    .update_provider(|members| {
                        let mut paths = std::mem::take(members.command_paths).into_map();
                        let mut entries = paths
                            .remove(&provider)
                            .map_or_default(|values| values.into_iter().collect::<Vec<_>>());
                        entries.retain(|entry| !same_place(entry.place.as_ref(), place.as_ref()));
                        if let Some(path) = command_path {
                            entries.push(ProviderCommandPath { place, path });
                        }
                        if !entries.is_empty() {
                            paths.insert(
                                provider.clone(),
                                ProviderCommandPaths::new(entries).expect("one command per place"),
                            );
                        }
                        *members.command_paths =
                            Record::new(paths).expect("provider ids are record keys");
                    })
                    .await?;
                let found = installations
                    .commit_check(&key, checked, true)
                    .await?
                    .is_some();
                if found && key.1.is_none() {
                    let driver = self.sources.providers.lookup(&provider)?;
                    if let Err(error) = driver
                        .list_models(ListModelsParams {
                            independent_agent: None,
                            session_id: None,
                            provider_account_id: None,
                        })
                        .await
                    {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            %provider,
                            "the changed command could not list its models"
                        );
                    }
                }
                Ok(provider)
            }
            ProviderUpdateRequest::AvailableForNewSessions {
                provider,
                available_for_new_sessions,
            } => {
                if available_for_new_sessions {
                    let paths = installations
                        .settings
                        .read()
                        .await?
                        .settings
                        .provider_command_paths;
                    if !installations
                        .readings(&provider, &paths)
                        .await?
                        .places
                        .iter()
                        .any(|reading| {
                            matches!(
                                reading.installation,
                                Some(ProviderInstallation::Installed { .. })
                            )
                        })
                    {
                        return Err(DomainError::new(
                            "Install the provider first.",
                            RefusalCode::ProviderNotInstalled,
                        )
                        .into());
                    }
                }
                self.knobs(provider, move |knobs| {
                    knobs.available_for_new_sessions = Some(available_for_new_sessions);
                })
                .await
            }
            ProviderUpdateRequest::HelpersAtOnce {
                provider,
                helpers_at_once,
            } => {
                self.knobs(provider, move |knobs| {
                    knobs.helpers_at_once = Some(helpers_at_once);
                })
                .await
            }
            ProviderUpdateRequest::HelperDepth {
                provider,
                helper_depth,
            } => {
                if !self
                    .sources
                    .providers
                    .descriptor(&provider)?
                    .offers_helper_depth
                {
                    return Err(invalid_value().into());
                }
                self.knobs(provider, move |knobs| {
                    knobs.helper_depth = Some(helper_depth);
                })
                .await
            }
            ProviderUpdateRequest::AutoCompactPercent {
                provider,
                auto_compact_percent,
            } => {
                self.sources.providers.descriptor(&provider)?;
                let Some(bound) = self
                    .stops
                    .borrow()
                    .bound_for(&provider, Some(auto_compact_percent))
                else {
                    return Err(invalid_value().into());
                };
                if bound.value != auto_compact_percent {
                    return Err(invalid_value().into());
                }
                self.knobs(provider, move |knobs| {
                    knobs.auto_compact_percent = Some(auto_compact_percent);
                })
                .await
            }
            ProviderUpdateRequest::DeclaredRow {
                provider,
                row_id,
                place,
                value,
            } => {
                let driver = self.sources.providers.lookup(&provider)?;
                let inputs = installations.settings.read().await?.settings;
                let places = installations
                    .readings(&provider, &inputs.provider_command_paths)
                    .await?
                    .places;
                let current = inputs
                    .provider_settings
                    .as_map()
                    .get(&provider)
                    .cloned()
                    .unwrap_or_default();
                let rows = driver.read_rows(current, &places).await?;
                let row = rows.iter().find(|row| *row.id() == row_id).ok_or_else(|| {
                    DomainError::new(
                        "This setting is no longer offered.",
                        RefusalCode::ProviderRowNotFound,
                    )
                })?;
                row.check_value(place.as_ref(), value.as_ref())
                    .map_err(|error| invalid_value().with_source(error))?;
                let place = if matches!(value, Some(ProviderValue::Switch(_))) {
                    installations
                        .key(ProviderPlaceRequest {
                            provider: provider.clone(),
                            place,
                        })
                        .await?
                        .1
                } else {
                    place
                };
                installations
                    .settings
                    .update_provider(|members| {
                        let mut providers = std::mem::take(members.settings).into_map();
                        let mut values = providers.remove(&provider).unwrap_or_default().into_map();
                        let stored = match &value {
                            Some(ProviderValue::Switch(enabled)) => {
                                let mut switches = match values.get(&row_id) {
                                    Some(ProviderRowValue::Places(entries)) => {
                                        entries.as_slice().to_vec()
                                    }
                                    _ => Vec::new(),
                                };
                                switches.retain(|entry| {
                                    !same_place(entry.place.as_ref(), place.as_ref())
                                });
                                switches.push(ProviderPlaceSwitch {
                                    place: place.clone(),
                                    enabled: *enabled,
                                });
                                ProviderRowValue::Places(
                                    ProviderPlaceSwitches::new(switches)
                                        .expect("one switch per place"),
                                )
                            }
                            Some(ProviderValue::Text(text)) => {
                                ProviderRowValue::Value(Some(text.clone()))
                            }
                            None => ProviderRowValue::Value(None),
                        };
                        values.insert(row_id.clone(), stored);
                        providers.insert(
                            provider.clone(),
                            Record::new(values).expect("declared rows have valid keys"),
                        );
                        *members.settings =
                            Record::new(providers).expect("provider ids are record keys");
                    })
                    .await?;
                driver
                    .apply_row_value(ApplyRowValueParams {
                        row_id,
                        place,
                        value,
                    })
                    .await?;
                installations.changes.send_replace(());
                Ok(provider)
            }
            ProviderUpdateRequest::ActionRun {
                provider,
                row_id,
                place,
                enabled,
            } => self.action(provider, row_id, place, Some(enabled)).await,
            ProviderUpdateRequest::ActionStop {
                provider,
                row_id,
                place,
                ..
            } => self.action(provider, row_id, place, None).await,
        }
    }
}

fn invalid_value() -> DomainError {
    DomainError::new(
        "This value is outside the setting’s range.",
        RefusalCode::ProviderRowValueInvalid,
    )
}
