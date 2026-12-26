//! Codex's account legs a helper mode runs, with no daemon serving and no database pool: no
//! sign-in to move, and a home's sign-out by a short-lived `codex logout` in place of the running
//! daemon's request on the home's service.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::KeychainSignIn;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::account::{
    HelperModeAccountLegs, ProviderSignOutProgress,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::{HelperModeServices, ProviderAccountFolders};

use crate::account::sign_out::run_codex_sign_out;
use crate::service::program::{CodexGuestProgram, CodexInstalledProgram};

/// Codex's helper-mode account legs, over the installed build every Codex process of a home runs
/// and what starts it.
pub(crate) struct CodexHelperModeLegs {
    program: CodexInstalledProgram,
    services: HelperModeServices,
}

impl CodexHelperModeLegs {
    /// The legs over `services`; they hold handles and do no I/O.
    pub(crate) fn new(services: &HelperModeServices) -> Self {
        Self {
            program: CodexInstalledProgram::new(
                Arc::clone(&services.command_search),
                services.home_folder.clone(),
                services.base_environment.clone(),
                Arc::clone(&services.reserved_names),
            ),
            services: services.clone(),
        }
    }
}

impl HelperModeAccountLegs for CodexHelperModeLegs {
    // Every Codex process of an account home runs with its sign-in kept in that home's `auth.json`,
    // so no keychain item holds it and nothing moves.
    fn keychain_sign_in(
        &self,
        _folders: &ProviderAccountFolders,
    ) -> Result<Option<KeychainSignIn>, DriverError> {
        Ok(None)
    }

    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            let sources = &self.services;
            let data = &sources.data_folder;
            let spawner = &sources.spawner;
            let Some(guest) = sources
                .sign_out_guest(&crate::DESCRIPTOR, &provider_account_id)
                .await?
            else {
                return run_codex_sign_out(
                    &self.program,
                    spawner,
                    data,
                    provider_account_id,
                    folders,
                    None,
                    progress,
                )
                .await;
            };
            let codex_home = guest
                .mounted_path(data, &folders.configuration_folder)
                .map_err(|error| DriverError::Internal(Box::new(error)))?;
            let sqlite = ReadFolder::create(
                data,
                Some((&guest, spawner)),
                &[crate::DESCRIPTOR.id, "credential-reads"],
            )
            .await?;
            let program = CodexGuestProgram {
                guest,
                command_search: Arc::clone(&sources.command_search),
                spawner: spawner.clone(),
                reserved_names: Arc::clone(&sources.reserved_names),
                codex_home,
                sqlite_home: Some(sqlite.path().to_owned()),
            };
            let signed_out = run_codex_sign_out(
                &program,
                spawner,
                data,
                provider_account_id,
                folders,
                Some(&sqlite),
                progress,
            )
            .await;
            if signed_out.is_ok() {
                return sqlite.try_remove().await;
            }
            sqlite.remove().await;
            signed_out
        }
        .boxed()
    }
}
