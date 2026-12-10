//! The daemon start's one pass over the lasting services a stopped daemon left on the switching
//! home and on each account's home: a home whose records keep a service a start may join has its
//! service started, which joins that process, so this daemon owns it from its start under the
//! same idle and crash handling as one it launched; a record whose service ended is retired; a
//! home with nothing to join launches nothing. The person's own folder is left to the terminal
//! reach switch, whose replay at start joins or retires its service.

use std::path::PathBuf;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;

use crate::service::registry::{CodexServiceRegistry, switching_home};
use crate::service::supervisor::start::kept_records::retire_ended_kept_services;

// The home a kept service is looked for on: the switching home, or an account's.
enum KeptServiceHome<'accounts> {
    Switching(PathBuf),
    Account(&'accounts ProviderAccountId),
}

impl CodexServiceRegistry {
    /// Joins each lasting service a stopped daemon left running on the switching home and on the
    /// homes of `accounts`, and retires each record whose service ended, every home at once;
    /// launches nothing. Answers each home's failure, for the caller to log.
    pub(crate) async fn join_kept_services(
        &self,
        accounts: &[ProviderAccountId],
    ) -> Vec<DriverError> {
        let homes = std::iter::once(KeptServiceHome::Switching(switching_home(
            &self.dependencies.data_folder,
        )))
        .chain(accounts.iter().map(KeptServiceHome::Account));
        join_all(homes.map(|home| self.join_kept_service(home)))
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect()
    }

    // Starts the service of `home` where its records keep one to join, after retiring each whose
    // service ended. Fails as the home's resolve, the records' settle or the join fails.
    async fn join_kept_service(&self, home: KeptServiceHome<'_>) -> Result<(), DriverError> {
        let codex_home = match &home {
            KeptServiceHome::Switching(codex_home) => codex_home.clone(),
            KeptServiceHome::Account(account) => {
                self.homes.codex_home_for(account).await?.codex_home
            }
        };
        if !retire_ended_kept_services(&self.dependencies.data_folder, &codex_home).await? {
            return Ok(());
        }
        let service = match home {
            KeptServiceHome::Switching(_) => self.switching_service().await?,
            KeptServiceHome::Account(account) => self.service_for(account).await?,
        };
        Ok(service
            .ensure_started(service.dependencies().startup_timeout)
            .await?)
    }
}
