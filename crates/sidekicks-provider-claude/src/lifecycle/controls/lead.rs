//! One control-only process reports the draft's running model, effort and window. Its own
//! initialize reply decides whether that model can run Reviewed on this account.

use sidekicks_contracts::agent::definition::binding::ProviderToken;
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
use crate::session::transport::readings::{ClaudeDraftRead, ClaudeModelContextRead};
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;

impl ClaudeDriver {
    /// Reads a draft on its current account without a model turn. Fails if the process cannot
    /// report its model, settings or permissions.
    pub(crate) async fn read_lead(
        &self,
        params: LeadReadParams,
    ) -> Result<LeadReading, DriverError> {
        let environment = self
            .sources
            .account_environment(&params.provider_account_id)
            .await?;
        let (catalog, repository) = tokio::join!(
            self.starts.read_model_catalog(
                environment.clone(),
                params.provider_account_id.clone(),
                Some(ClaudeDraftRead {
                    folder: params.working_folder.clone(),
                    model: params.model_id.clone(),
                }),
            ),
            async {
                match params.working_folder.as_deref() {
                    Some(folder) => self.sources.read_repository(folder).await,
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
            .or_else(|| params.model_id.as_ref().map(|model| model.as_str()))
            .ok_or_else(|| unreadable("get_context_usage", "no running model"))?;
        let model_id = ProviderToken::new(claude_full_model_id(&declaration, model))
            .map_err(|_| unreadable("get_context_usage", "unreadable model id"))?;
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
            .map_err(|_| unreadable("get_settings", "unreadable applied effort"))?;
        let figures = self.figures.current();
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
        let places = ClaudeAddedFolderPlaces::of(&folders, &environment);
        let additional_writable_folders = read_claude_added_folders(&settings, &places)
            .map_err(internal)?
            .into_iter()
            .map(|added| added.folder.path)
            .collect();
        let bound = context.and_then(|value| value.compaction);
        Ok(LeadReading {
            top_stop_percent: bound.as_ref().map(|value| value.top_stop_percent),
            bottom_stop_percent: bound.as_ref().and_then(|value| value.bottom_stop_percent),
            lead: ProviderLeadReadResponse {
                model_id,
                larger_window,
                effort,
                permission_level: starting.level,
                session_mode: starting.session_mode,
                modes,
                provider_warning: None,
                waiting_changes: None,
                sandbox_unavailable_reason: offered.sandbox_unavailable_reason,
                bound_percent: bound.map(|value| value.bound_percent),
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
