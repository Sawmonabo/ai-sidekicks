//! The start's sweep of the homes minted for new accounts that a stop left with no row: each such
//! home is signed out through its provider and removed, then its mark. Interrupted cleanup
//! resumes without launching the provider again. An account a row names only loses its
//! minted mark. A removal in progress or a retained home with a removed mark
//! gets the same protection. Read the marks before another sign-in can mint an account.
//! The sign-outs then run in the background, all at once.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::account::credential_home::marks::{
    MarkedHome, clear_minted_mark, has_removed_mark, read_minted_homes,
};
use sidekicks_provider::account::credential_home::remove_unadmitted_home;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::contract::account::ProviderAccountLegs;
use sidekicks_std::file::run_on_blocking_thread;

/// The homes a stop left minted for new accounts, each with its provider's descriptor as the
/// registry finds it and whether a row names its account, read at the start before any sign-in
/// can mint another.
pub struct LeftoverMintedHomes {
    data_folder: PathBuf,
    homes: Vec<(MarkedHome, Option<&'static ProviderDescriptor>, bool)>,
}

impl LeftoverMintedHomes {
    /// Reads the marked homes under `data_folder`, the rows of `registry` and each home's
    /// provider's descriptor through it. Logs a failed read and then holds no home, as a later
    /// start sweeps again.
    pub async fn read(registry: &ProviderAccountRegistry, data_folder: PathBuf) -> Self {
        let marks_folder = data_folder.clone();
        let minted = match run_on_blocking_thread(move || read_minted_homes(&marks_folder)).await {
            Ok(minted) => minted,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the marks of new accounts were not read; the next start sweeps their homes"
                );
                Vec::new()
            }
        };
        if minted.is_empty() {
            return Self {
                data_folder,
                homes: Vec::new(),
            };
        }
        let accounts = match registry.read_account_ids_by_removal_intent().await {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the accounts were not read; the next start sweeps the homes of new accounts"
                );
                return Self {
                    data_folder,
                    homes: Vec::new(),
                };
            }
        };
        // A removal publishes its mark before deleting the row. Check the rows first
        // so a removal completing during this read cannot slip between both checks.
        let registered: HashSet<_> = accounts.registered.into_iter().collect();
        let removing: HashSet<_> = accounts.marked.into_iter().collect();
        let mut checked = Vec::with_capacity(minted.len());
        for home in minted {
            if registered.contains(&home.account_id) {
                if let Err(error) = registry.reconcile_minted_home(&home).await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a registered home's recovery could not finish"
                    );
                }
                continue;
            }
            if !removing.contains(&home.account_id) && home.replaces().is_some() {
                // A replacement belongs to a previously registered account. Absence
                // of its row can never turn it into an abandoned first sign-in.
                continue;
            }
            checked.push(home);
        }
        let folder = data_folder.clone();
        let homes = run_on_blocking_thread(move || {
            checked
                .into_iter()
                .map(|home| {
                    let retained = has_removed_mark(&folder, &home.account_id)?;
                    if !retained && removing.contains(&home.account_id) {
                        return Ok(None);
                    }
                    Ok(Some((home, retained)))
                })
                .collect::<std::io::Result<Vec<_>>>()
        })
        .await;
        let homes = match homes {
            Ok(rows) => rows
                .into_iter()
                .flatten()
                .map(|(home, retained)| {
                    let descriptor = registry.provider_descriptor(&home.provider);
                    (home, descriptor, retained)
                })
                .collect(),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the next start will retry the check for retained account homes"
                );
                Vec::new()
            }
        };
        Self { data_folder, homes }
    }

    /// Signs out and removes every unadmitted, unretained home, all at once and each
    /// sign-out within `bound` in the folders its provider's descriptor names, then clears its
    /// mark; a home whose sign-out fails stays marked for the next start, and an account a row
    /// names loses its mark. Logs each failure and never fails, as a later start sweeps again.
    pub async fn remove_unadmitted<S: BuildHasher>(
        self,
        legs: &HashMap<ProviderId, Arc<dyn ProviderAccountLegs>, S>,
        bound: Duration,
    ) {
        let data_folder = &self.data_folder;
        let sweeps = self
            .homes
            .into_iter()
            .map(|(home, descriptor, retained)| async move {
                let to_clear = if retained {
                    Some(home)
                } else {
                    remove_unadmitted_home(data_folder, home, descriptor, Some(legs), bound).await
                };
                if let Some(home) = to_clear {
                    let data_folder = data_folder.clone();
                    if let Err(error) =
                        run_on_blocking_thread(move || clear_minted_mark(&data_folder, &home)).await
                    {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a new account's mark stays; the next start clears it"
                        );
                    }
                }
            });
        futures::future::join_all(sweeps).await;
    }
}

#[cfg(test)]
mod tests;
