//! A draft's Codex settings, resolved without starting a conversation or measuring a window.

use std::collections::HashSet;
use std::path::Path;

use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{LeadReadParams, LeadReading};
use sidekicks_provider::driver::session_control::StartingLevel;

use super::CodexDriver;
use crate::capabilities::{CodexLeadModel, read_codex_lead_model};
use crate::compaction::bound::{CodexCompactionSettings, CodexWindowConfig};
use crate::config_read::read_codex_config;
use crate::model_windows::CodexModelWindow;
use crate::service::command::catalog::CatalogLogin;
use crate::session::starting_level::{
    compose_starting_level, read_allowed_levels, read_codex_session_config, settle_refusal,
};

impl CodexDriver {
    /// The draft's personal picks and the target account's available settings for its folder.
    /// Fails if either home or a required catalog cannot be read.
    pub(crate) async fn read_lead(
        &self,
        params: LeadReadParams,
    ) -> Result<LeadReading, DriverError> {
        let guest = if params.place.is_none() && params.working_folder.is_none() {
            self.registry
                .preferred_guest(Some(&params.provider_account_id))
                .await?
        } else {
            self.registry
                .account_guest(params.place.as_ref(), Some(&params.provider_account_id))
                .await?
        };
        let folder = params.working_folder.as_deref();
        let (read, mut refused) =
            match read_codex_session_config(&self.registry, guest.as_ref(), folder).await {
                Ok(read) => (Some(read), None),
                Err(error) => (None, Some(settle_refusal(error)?)),
            };
        let requested = match params.requested_level {
            Some(level) => level,
            None => read
                .as_ref()
                .map(compose_starting_level)
                .transpose()?
                .unwrap_or(PermissionLevel::Readonly),
        };
        // Compare guest paths by case, with Linux filenames escaped for host components.
        let components = |path: &Path| {
            let native;
            let (rules, path) = if let Some(guest) = &guest {
                native = guest.host_path(path);
                (PathRules::Posix, native.as_path())
            } else {
                (PathRules::NATIVE, path)
            };
            rules
                .comparable_components(path)
                .into_iter()
                .map(std::borrow::Cow::into_owned)
                .collect::<Vec<_>>()
        };
        let worktree = folder.map(components);
        let mut seen = HashSet::new();
        let additional_writable_folders = read
            .as_ref()
            .map(super::super::config_read::CodexConfigRead::personal_writable_roots)
            .transpose()?
            .unwrap_or_default()
            .into_iter()
            .filter(|root| {
                let path = components(Path::new(root.as_str()));
                worktree
                    .as_ref()
                    .is_none_or(|worktree| !path.starts_with(worktree))
                    && seen.insert(path)
            })
            .collect();
        let selected = params.model_id.is_some();
        let (model, effort, window) = match read {
            Some(read) => (
                params.model_id.or(read.config.model),
                read.config.model_reasoning_effort,
                read.config.window,
            ),
            None => (params.model_id, None, CodexWindowConfig::default()),
        };
        let account = &params.provider_account_id;
        let (login, response, model_offered) = self
            .registry
            .read_on_account_home(account, guest.as_ref(), |service| async move {
                let connection = service.connection()?;
                let (login, chosen) =
                    CatalogLogin::read(&service, &connection, account, async move |requests| {
                        read_codex_lead_model(requests, model, effort).await
                    })
                    .await?;
                let CodexLeadModel {
                    id: model_id,
                    effort,
                    listed,
                } = chosen;
                let selection = login.selection(&service, &connection);
                let windows = self
                    .model_windows
                    .read(&service, selection.as_ref(), None)
                    .await;
                let larger_window = if selected {
                    params.larger_window
                } else {
                    window.model_context_window.and_then(|configured| {
                        windows
                            .get(model_id.as_str())?
                            .configured_larger_window(configured)
                    })
                };
                // The session runs under this account. Its window and threshold apply unless
                // the person picked a larger window or a provider compaction setting.
                let account_window = match read_codex_config::<CodexWindowConfig>(
                    &connection,
                    folder,
                    folder.is_some(),
                )
                .await
                {
                    Ok(read) if folder.is_some() => read
                        .config
                        .for_thread(read.layers.as_deref(), selected && larger_window.is_some()),
                    Ok(read) => read.config,
                    Err(error) => {
                        refused.get_or_insert(settle_refusal(error)?);
                        CodexWindowConfig::default()
                    }
                };
                // A settings error can leave a draft at Read-only, but it cannot
                // confirm any choice for a hand-off. Only list successful readings.
                let modes = if refused.is_some() {
                    Vec::new()
                } else {
                    match read_allowed_levels(&connection, folder, Some(model_id.as_str()), None)
                        .await
                    {
                        Ok(allowed) => allowed,
                        Err(error) => {
                            refused = Some(settle_refusal(error)?);
                            Vec::new()
                        }
                    }
                };
                let requested_window =
                    account_window.requested_window(larger_window.map(SafeInt::get));
                let measured = self
                    .model_windows
                    .read_measured_limit(
                        selection.as_ref(),
                        &windows,
                        model_id.as_str(),
                        requested_window,
                    )
                    .await;
                let sandbox = if modes.contains(&PermissionLevel::Sandboxed) {
                    service.sandbox_readiness(account).await
                } else {
                    SandboxReadiness::Unread
                };
                let sandbox_unavailable_reason = sandbox.reason();
                login.verify(&service)?;
                let (larger_window, requested_window, measured, model_window) = if selection
                    .as_ref()
                    .is_some_and(|current| current.is_current(&service))
                {
                    (
                        larger_window,
                        requested_window,
                        measured,
                        windows.get(model_id.as_str()),
                    )
                } else {
                    let picked = selected.then_some(params.larger_window).flatten();
                    (
                        picked,
                        account_window.requested_window(picked.map(SafeInt::get)),
                        None,
                        None,
                    )
                };
                let compaction = CodexCompactionSettings {
                    config: account_window,
                    percent: params.auto_compact_percent.map(CompactionSetting::Provider),
                    ..CodexCompactionSettings::default()
                }
                .bound(model_window, requested_window, measured);
                let model_offered = listed.map(|found| {
                    found
                        && (larger_window.is_none()
                            || model_window
                                .and_then(CodexModelWindow::larger_window)
                                .and_then(SafeInt::<1>::new)
                                .is_some())
                });
                Ok::<_, DriverError>((
                    login,
                    ProviderLeadReadResponse {
                        session_start: None,
                        effort_scope: None,
                        model_id,
                        larger_window,
                        effort,
                        permission_level: StartingLevel::nearest_available(
                            requested,
                            &modes,
                            sandbox_unavailable_reason.is_none(),
                        ),
                        provider_warning: refused.and_then(|fallback| fallback.provider_warning),
                        session_mode: SessionMode::Build,
                        modes,
                        compaction: compaction.map(|bound| bound.reading),
                        additional_writable_folders,
                        sandbox_unavailable_on_windows: sandbox_unavailable_reason.is_some()
                            && service.uses_windows_sandbox(),
                        sandbox_unavailable_reason,
                    },
                    model_offered,
                ))
            })
            .await?;
        login.verify_credential()?;
        Ok(LeadReading {
            requested_level: requested,
            response,
            model_offered,
        })
    }
}
