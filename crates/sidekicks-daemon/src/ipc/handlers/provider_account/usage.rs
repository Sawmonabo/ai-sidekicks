//! Usage comes from the service's ledger. Opening Settings never asks the provider for a reading.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::provider::account::methods::{
    ProviderAccountUsageList, ProviderAccountUsageListRequest, ProviderAccountUsageScope,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

use super::ProviderAccountMethodSources;
use crate::orchestration::budget_accountant::account_usage::read_account_usage;

/// Registers the usage read. An unknown provider or account gets its usual registry refusal.
pub(super) fn register_account_usage(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<ProviderAccountMethodSources>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    registry.register::<ProviderAccountUsageList, _>(
        move |request: ProviderAccountUsageListRequest, _context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move {
                if let ProviderAccountUsageScope::Provider(scope) = &request.scope {
                    sources.providers.lookup(&scope.provider)?;
                }
                read_account_usage(&sources.database_reads, request).await
            }
            .boxed()
        },
    )
}
