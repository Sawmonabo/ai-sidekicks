//! Claude Code's account legs a helper mode runs, with no daemon serving and no database pool: the
//! names of a home's sign-in, and the home's sign-out through the one the running daemon's legs
//! run.

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::KeychainSignIn;
use sidekicks_provider::driver::contract::account::{
    HelperModeAccountLegs, ProviderSignOutProgress,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::{HelperModeServices, ProviderAccountFolders};

use crate::DESCRIPTOR;
use crate::account::ClaudeAccountProcessSources;
use crate::account::sign_in_move::claude_keychain_sign_in;
use crate::spawn::environment::{ClaudeAccountFolders, ClaudeProcessHome};

/// Claude Code's helper-mode account legs, over the sources a session's process on an account's
/// home starts from, so each name they answer is the one a Claude Code process on that home files
/// under, and its sign-out runs the build such a process runs.
pub(crate) struct ClaudeHelperModeLegs {
    sources: ClaudeAccountProcessSources,
}

impl ClaudeHelperModeLegs {
    /// The legs over `services`; they hold handles and do no I/O.
    pub(crate) fn new(services: &HelperModeServices) -> Self {
        Self {
            sources: ClaudeAccountProcessSources(services.clone()),
        }
    }
}

impl HelperModeAccountLegs for ClaudeHelperModeLegs {
    // Claude Code keeps each account's sign-in in the login keychain, in the item its process on
    // the account's home names.
    fn keychain_sign_in(
        &self,
        folders: &ProviderAccountFolders,
    ) -> Result<Option<KeychainSignIn>, DriverError> {
        let claude_folders = ClaudeAccountFolders::from(folders);
        let environment = self.sources.environment_sources().compose_on(
            ClaudeProcessHome::Account {
                folders: &claude_folders,
            },
            &[],
            &[],
            &[],
        )?;
        Ok(Some(claude_keychain_sign_in(&environment, folders)))
    }

    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            let guest = self
                .sources
                .0
                .sign_out_guest(&DESCRIPTOR, &provider_account_id)
                .await?;
            self.sources.sign_out(guest, &folders, progress).await
        }
        .boxed()
    }
}
