//! Explicit account operations on credits a provider awards to reset usage.

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::methods::{
    ProviderUsageResetOutcome, ProviderUsageResetRequest, ProviderUsageResets,
};
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use tokio_util::sync::CancellationToken;

use crate::account::registry::RegisteredAccount;
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::error::DriverError;

/// The account owner holds the selected home and generation through each operation.
pub trait ProviderUsageResetLegs: Send + Sync {
    /// The sign-in kind on which the provider serves earned usage resets.
    fn auth_mode(&self) -> ProviderAuthMode;

    /// Read the provider's detailed list only on request. Fails if the provider
    /// cannot identify the account or supply its available count.
    fn list<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderUsageResets, DriverError>>;

    /// Redeem the selected credit once, preserving the confirmation key on a retry.
    /// Fails on a lost response or a change of sign-in.
    fn redeem<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        request: &'a ProviderUsageResetRequest,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderUsageResetOutcome, DriverError>>;
}
