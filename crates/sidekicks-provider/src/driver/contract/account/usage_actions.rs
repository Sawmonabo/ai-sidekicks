//! Explicit account operations for usage resets and workspace limits.

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::methods::{
    ProviderUsageResetOutcome, ProviderUsageResetRequest, ProviderUsageResets,
    ProviderWorkspaceEmailKind, ProviderWorkspaceEmailOutcome,
};
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use tokio_util::sync::CancellationToken;

use crate::account::registry::RegisteredAccount;
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::error::DriverError;

/// The account owner holds the selected home and generation through each operation.
pub trait ProviderUsageActionLegs: Send + Sync {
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

    /// Ask the provider to contact the workspace owner. Fails if the provider does not
    /// acknowledge the request. The app never retries an email automatically.
    fn notify_workspace<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        kind: ProviderWorkspaceEmailKind,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderWorkspaceEmailOutcome, DriverError>>;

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
