//! The model a new session of a provider starts on, read from that provider's own catalog.

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::domain_error::DomainError;

use crate::driver::contract::error::DriverError;

/// The row of `provider`'s catalog `rows` that the catalog marks as the model a new session starts
/// on. Fails with a `provider.capability.unsupported` refusal naming the provider when no row is
/// marked, since the provider then offers no default model.
pub fn read_default_model<'rows>(
    provider: &ProviderId,
    rows: &'rows [ProviderModel],
) -> Result<&'rows ProviderModel, DriverError> {
    rows.iter().find(|row| row.is_default).ok_or_else(|| {
        DomainError::new(
            "The provider's model catalog marks no default model",
            RefusalCode::ProviderCapabilityUnsupported,
        )
        .with_detail(json!({ "providerId": provider.as_str() }))
        .into()
    })
}
