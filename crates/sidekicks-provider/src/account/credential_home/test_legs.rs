//! Account legs for tests here and in the crates above, which record each sign-out and run none.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;

use crate::account::registry::ProviderAccountRegistry;
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::account::{
    ProviderAccountLegs, ProviderMemoryImportLegs, ProviderObserveLegs, ProviderSignInLegs,
    ProviderSignOutProgress, ProviderSwitchLegs, ProviderTokenLimitsLegs, ProviderTokenStatusLegs,
    ProviderWindowTurnLegs,
};
use crate::driver::contract::error::DriverError;

/// Account legs whose sign-out records the account and folders it ran for and succeeds, but for
/// the accounts `refused` names, whose provider refuses them, and but for hanging legs, whose
/// provider never answers.
#[derive(Default)]
pub struct RecordedSignOuts {
    signed_out: Mutex<Vec<(ProviderAccountId, ProviderAccountFolders)>>,
    refused: Vec<ProviderAccountId>,
    is_hanging: bool,
}

impl RecordedSignOuts {
    /// Legs whose provider refuses the sign-out of each account in `refused`.
    pub fn refusing(refused: impl IntoIterator<Item = ProviderAccountId>) -> Self {
        Self {
            refused: refused.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Legs whose provider never answers a sign-out.
    pub fn hanging() -> Self {
        Self {
            is_hanging: true,
            ..Self::default()
        }
    }

    /// Each sign-out run so far, with the account and the folders it ran in.
    pub fn signed_out(&self) -> Vec<(ProviderAccountId, ProviderAccountFolders)> {
        self.signed_out
            .lock()
            .expect("the record is not poisoned")
            .clone()
    }
}

impl ProviderAccountLegs for RecordedSignOuts {
    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        Box::pin(async move {
            let is_refused = self.refused.contains(&provider_account_id);
            self.signed_out
                .lock()
                .expect("the record is not poisoned")
                .push((provider_account_id, folders));
            progress.started();
            if self.is_hanging {
                std::future::pending::<()>().await;
            }
            if is_refused {
                progress.refused();
                return Err(DriverError::Internal(
                    "the provider refused the sign-out".into(),
                ));
            }
            progress.confirmed();
            Ok(())
        })
    }

    fn forget_account(
        &self,
        _provider_account_id: &ProviderAccountId,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }

    fn remove_sign_in_move_leftovers<'call>(
        &'call self,
        _registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<std::io::Error>, DriverError>> {
        unreachable!("the reset sweeps nothing")
    }

    fn observe_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderObserveLegs>> {
        None
    }

    fn memory_import_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderMemoryImportLegs>> {
        None
    }

    fn switch_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSwitchLegs>> {
        None
    }

    fn window_turn_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderWindowTurnLegs>> {
        None
    }

    fn token_limits_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenLimitsLegs>> {
        None
    }

    fn sign_in_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSignInLegs>> {
        None
    }

    fn token_status_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenStatusLegs>> {
        None
    }
}
