//! The daemon start's one pass over the lasting services a stopped daemon left on the switching
//! home and on each account's home: a home whose records keep a service a start may join has its
//! service started, which joins that process, so this daemon owns it from its start under the
//! same idle and crash handling as one it launched; a record whose service ended is retired; a
//! home with nothing to join launches nothing. A kept process that ends between the records' read
//! and the join is no longer joined: that start launches the home's service, which the idle stop
//! ends as any other. The person's own folder is left to the terminal reach switch: off, its kept
//! service is joined only to be retired once free.

use std::path::PathBuf;

use futures::future::join_all;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;

use super::personal_folder::{check_personal_folder, internal};
use crate::service::registry::{CodexServiceRegistry, switching_home};
use crate::service::supervisor::start::kept_records::retire_ended_kept_services;

// The home a kept service is looked for on: the switching home, or an account's.
enum KeptServiceHome<'accounts> {
    Switching(PathBuf),
    Account(&'accounts ProviderAccountId),
}

impl CodexServiceRegistry {
    /// Joins each lasting service a stopped daemon left running on the switching home and on the
    /// homes of `accounts`, and retires each record whose service ended, every home at once; a home
    /// with nothing to join launches nothing. Answers each home's failure, for the caller to log.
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

    /// Joins the terminal service a stopped daemon left running on the person's own folder, where
    /// its records keep one to join, after retiring each whose service ended; launches nothing
    /// otherwise. A kept process that ends before the join has the start launch the service. Run
    /// as terminal reach is off with no terminal service held, so the switch-off's retirement then
    /// ends it once no terminal session is inside it. Fails as the records' settle or the join
    /// fails.
    pub(crate) async fn join_kept_terminal_service(&self) -> Result<(), DriverError> {
        let home = self.homes.terminal_reach_home();
        check_personal_folder(&self.dependencies.data_folder, &home.codex_home)
            .await
            .map_err(internal)?;
        if !retire_ended_kept_services(&self.dependencies.data_folder, &home.codex_home).await? {
            return Ok(());
        }
        let service = self.service_on_home(home, None, None)?;
        let _retirement = service.retire_terminal();
        Ok(service
            .ensure_started(self.dependencies.startup_timeout)
            .await?)
    }

    // Starts the service of `home` where its records keep one to join, after retiring each whose
    // service ended. Fails as the home's resolve, the records' settle or the join fails.
    async fn join_kept_service(&self, home: KeptServiceHome<'_>) -> Result<(), DriverError> {
        let data = &self.dependencies.data_folder;
        let service = match home {
            KeptServiceHome::Switching(path) => {
                if !retire_ended_kept_services(data, &path).await? {
                    return Ok(());
                }
                self.switching_service(None).await?
            }
            KeptServiceHome::Account(account) => {
                let lookup = self.lock().begin_lookup(account)?;
                let (home, folders) = self.resolve_home(account, None).await?;
                if !retire_ended_kept_services(data, &home.codex_home).await? {
                    return Ok(());
                }
                // The record inspection must authorize only the home it actually inspected.
                self.service_on_home(home, Some(lookup), Some(&folders))?
            }
        };
        Ok(service
            .ensure_started(service.dependencies().startup_timeout)
            .await?)
    }
}
