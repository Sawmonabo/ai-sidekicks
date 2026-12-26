//! One control-only process reports the draft's running model, effort and window. Its own
//! initialize reply decides whether that model can run Reviewed on this account.

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{LeadReadParams, LeadReading};
use sidekicks_provider::driver::error_causes::ModelCatalogUnreadable;
use strum::VariantArray as _;

use super::{ClaudeDriver, ClaudeOfferedLevels, internal};
use crate::DESCRIPTOR;
use crate::capabilities::has_larger_window_mark;
use crate::session::added_folders::{ClaudeAddedFolderPlaces, read_claude_added_folders};
use crate::session::context_reading::read_claude_draft_context;
use crate::session::controls::claude_full_model_id;
use crate::session::permission_level::read_claude_starting_level;
use crate::session::transport::readings::{ClaudeCatalogRead, ClaudeModelContextRead};
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;

impl ClaudeDriver {
    /// Reads a draft on its current account without a model turn. Fails if the process cannot
    /// report its model, settings or permissions.
    pub(crate) async fn read_lead(
        &self,
        params: LeadReadParams,
    ) -> Result<LeadReading, DriverError> {
        let guest = match &params.place {
            Some(Place::Wsl(place)) => Some(
                sidekicks_provider::wsl::account_guest(
                    &self.sources.spawner,
                    &self.sources.command_search,
                    &DESCRIPTOR,
                    place,
                    Some((
                        &params.provider_account_id,
                        &self.sources.ports.provider_account_registry,
                    )),
                )
                .await?,
            ),
            Some(Place::Windows(_)) => None,
            None => {
                self.sources
                    .read_guest(None, Some(&params.provider_account_id))
                    .await?
            }
        };
        let environment = self
            .sources
            .account_read_environment(&params.provider_account_id, guest.as_deref())
            .await?;
        let (catalog, repository) = tokio::join!(
            self.starts.read_model_catalog(
                guest.clone(),
                environment.clone(),
                params.provider_account_id.clone(),
                ClaudeCatalogRead::Draft {
                    folder: params.working_folder.clone(),
                    model: params.model_id.clone(),
                },
            ),
            async {
                match params.working_folder.as_deref() {
                    Some(folder) => match &guest {
                        Some(guest) => {
                            crate::session::distribution::Request::Repository(folder.to_owned())
                                .send(&self.sources.spawner, guest)
                                .await
                        }
                        None => self
                            .sources
                            .read_repository(folder)
                            .await
                            .map_err(DriverError::from),
                    },
                    None => Ok(None),
                }
            },
        );
        let catalog = catalog?;
        let declaration = read_claude_initialize_declaration(catalog.initialize.as_deref());
        let settings = catalog
            .settings
            .ok_or_else(|| unreadable("get_settings", "missing reply"))?;
        let context = read_claude_draft_context(
            catalog.context_usage.as_deref(),
            params.auto_compact_percent,
        );
        let model = context
            .as_ref()
            .and_then(|value| value.model.as_deref())
            .or_else(|| {
                params
                    .model_id
                    .as_ref()
                    .map(sidekicks_contracts::wire::text::FreeFormText::as_str)
            })
            .ok_or_else(|| unreadable("get_context_usage", "no running model"))?;
        let model_id = ProviderToken::new(claude_full_model_id(&declaration, model))
            .map_err(|_invalid| unreadable("get_context_usage", "unreadable model id"))?;
        // Claude Code can report the base id even when the requested id carried a window mark.
        let marked = has_larger_window_mark(model_id.as_str())
            || params
                .model_id
                .as_ref()
                .is_some_and(|id| has_larger_window_mark(id.as_str()));
        let larger_window = if marked {
            context
                .as_ref()
                .and_then(|value| value.window)
                .or(params.larger_window)
        } else {
            None
        };
        let effort = settings
            .applied_effort()
            .map(ProviderToken::new)
            .transpose()
            .map_err(|_invalid| unreadable("get_settings", "unreadable applied effort"))?;
        let figures = self.figures.for_build(guest.as_deref(), None);
        figures.record_context_reads(
            &environment,
            vec![ClaudeModelContextRead {
                requested_model: None,
                usage: catalog.context_usage,
            }],
        );
        let current_mode = declaration.current_permission_mode;
        let offered =
            ClaudeOfferedLevels::from_declaration(declaration, catalog.sandbox_unavailable_reason);
        figures.record_levels(params.provider_account_id, offered.clone());
        let offers = |level| offered.offers(level, Some(model_id.as_str()));
        let starting = read_claude_starting_level(&settings, current_mode, offers);
        let modes = PermissionLevel::VARIANTS
            .iter()
            .copied()
            .filter(|&level| {
                offers(level)
                    || (level == PermissionLevel::Sandboxed
                        && offered.sandbox_unavailable_reason.is_some())
            })
            .collect();
        let mut folders: Vec<_> = params.working_folder.into_iter().collect();
        if let Some((repository, _)) = repository? {
            folders.push(repository.common_git_folder);
        }
        let rules = guest
            .as_ref()
            .map_or(sidekicks_platforms::PathRules::NATIVE, |_| {
                sidekicks_platforms::PathRules::Posix
            });
        let places = ClaudeAddedFolderPlaces::of(&folders, &environment, rules);
        let additional_writable_folders = read_claude_added_folders(&settings, &places)
            .map_err(internal)?
            .into_iter()
            .map(|added| added.folder.path)
            .collect();
        let bound = context.and_then(|value| value.compaction);
        Ok(LeadReading {
            model_offered: None,
            requested_level: starting.requested_level,
            response: ProviderLeadReadResponse {
                model_id,
                larger_window,
                effort,
                permission_level: starting.level,
                session_mode: starting.session_mode,
                modes,
                provider_warning: None,
                sandbox_unavailable_on_windows: rules == sidekicks_platforms::PathRules::Windows
                    && !offered.sandbox_enabled,
                sandbox_unavailable_reason: offered.sandbox_unavailable_reason,
                compaction: bound,
                additional_writable_folders,
            },
        })
    }
}

fn unreadable(reply_name: &'static str, detail: &'static str) -> DriverError {
    ModelCatalogUnreadable {
        provider: DESCRIPTOR.provider_id(),
        reply_name,
        detail: detail.to_owned(),
    }
    .into()
}
