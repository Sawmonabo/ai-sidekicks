//! The installed provider choices and account order for authoring workflows.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_workflow::engine::{DefaultProvider, WorkflowEngine};

use crate::daemon::process::providers::Providers;

/// Registers library and builder requests. Fails on a duplicate method.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    engine: &Arc<WorkflowEngine>,
    sources: &Providers,
) -> Result<(), RegistrationError> {
    let installed = Arc::clone(&sources.registry);
    engine.register_definitions(builder, default_provider(sources), move |provider| {
        installed
            .descriptor(provider)
            .map(|_| ())
            .map_err(HandlerError::from)
    })
}

/// The default provider for the first save, shared by the desktop and the workflow tools.
pub(super) fn default_provider(sources: &Providers) -> DefaultProvider {
    let accounts = Arc::clone(&sources.ports.provider_account_registry);
    let providers = Arc::clone(&sources.registry);
    Arc::new(move || {
        let accounts = Arc::clone(&accounts);
        let providers = Arc::clone(&providers);
        async move {
            let accounts = accounts
                .require_port()
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
                .list(None)
                .await?;
            Ok(providers.drivers().find_map(|(id, _)| {
                accounts
                    .iter()
                    .any(|account| account.is_default && account.provider == *id)
                    .then(|| id.clone())
            }))
        }
        .boxed()
    })
}
