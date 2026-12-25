//! The dedicated terminal plugin request and the settings row share a single driver action.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::ProviderDeclarationId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderPlaceRequest, ProviderTerminalPluginUpdate,
    ProviderTerminalPluginUpdateRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::installation::same_place;

use super::changes::Changes;

/// Registers the terminal plugin method, failing startup on a duplicate.
pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    updates: &Arc<Changes>,
) -> Result<(), RegistrationError> {
    let updates = Arc::clone(updates);
    registry.register::<ProviderTerminalPluginUpdate, _>(
        move |request: ProviderTerminalPluginUpdateRequest, _context: HandlerContext| {
            let updates = Arc::clone(&updates);
            async move {
                let row = updates
                    .sources
                    .providers
                    .lookup(&request.provider)?
                    .terminal_plugin()
                    .ok_or_else(|| {
                        DomainError::new(
                            "This provider has no terminal plugin.",
                            RefusalCode::ProviderCapabilityUnsupported,
                        )
                    })?
                    .row_id();
                let provider = updates
                    .action(request.provider, row, request.place, Some(request.enabled))
                    .await?;
                updates.section(&provider).await
            }
            .boxed()
        },
    )
}

impl Changes {
    /// Starts or stops the named action in the checked place without writing a machine setting.
    pub(super) async fn action(
        &self,
        provider: ProviderId,
        row_id: ProviderDeclarationId,
        place: Option<Place>,
        enabled: Option<bool>,
    ) -> Result<ProviderId, HandlerError> {
        let driver = self.sources.providers.lookup(&provider)?;
        let action = driver
            .terminal_plugin()
            .filter(|action| action.row_id() == row_id)
            .ok_or_else(|| {
                DomainError::new(
                    "This action is no longer offered.",
                    RefusalCode::ProviderRowNotFound,
                )
            })?;
        let (_, place) = self
            .installations
            .key(ProviderPlaceRequest {
                provider: provider.clone(),
                place,
            })
            .await?;
        if enabled.is_some() {
            let paths = self
                .installations
                .settings
                .read()
                .await?
                .settings
                .provider_command_paths;
            let places = self.installations.readings(&provider, &paths).await?.places;
            if !places.iter().any(|reading| {
                same_place(reading.place.as_ref(), place.as_ref())
                    && matches!(
                        reading.installation,
                        Some(ProviderInstallation::Installed { .. })
                    )
            }) {
                return Err(DomainError::new(
                    "Install the provider first.",
                    RefusalCode::ProviderNotInstalled,
                )
                .into());
            }
        }
        action.update(place, enabled, self.installations.changes.clone())?;
        Ok(provider)
    }
}
