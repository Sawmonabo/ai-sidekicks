//! A distribution prunes its diagnostics on first use and on the daemon's hourly pass.
//! Only the server on the same disk as the provider opens its SQLite databases.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_provider::account::credential_home::{home_path, is_account_home};
use sidekicks_provider::account::homes::{account_home_diagnostic_folders, read_account_homes};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::{metered_job, run_blocking};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{DIAGNOSTIC_EXPIRY_BUDGET, DiagnosticExpiryDeps, ExpiryCount, cutoff, expire_folder};
use crate::provider_table::{PROVIDERS, descriptor_of};

/// One pass over just the registered homes in this distribution and its switching homes.
/// Folder names are resolved locally from the provider table.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ExpireDiagnostics {
    cutoff: SystemTime,
    accounts: Vec<(ProviderId, ProviderAccountId)>,
}

impl wsl::Operation for ExpireDiagnostics {
    const SERVICE: &'static str = "expire-diagnostics";
}

/// Watches guest starts and coalesces hourly requests until the scheduler drops the job.
pub(super) struct DistributionExpiry {
    _task: AbortOnDropHandle<()>,
    hourly: Arc<Notify>,
}

impl DistributionExpiry {
    /// Coalesces a scheduled pass with one already waiting for the current work to end.
    pub(super) fn request_pass(&self) {
        self.hourly.notify_one();
    }
}

/// Watches the host's active distributions without starting or holding one open.
pub(super) fn follow(deps: &Arc<DiagnosticExpiryDeps>) -> Option<DistributionExpiry> {
    if !wsl::is_host(&deps.spawner) {
        return None;
    }
    let mut running = wsl::running_distributions(&deps.spawner);
    running.mark_changed();
    let hourly = Arc::new(Notify::new());
    let wake = Arc::clone(&hourly);
    let deps = Arc::clone(deps);
    let task = tokio::spawn(async move {
        let mut previous = Vec::<WslPlace>::new();
        loop {
            let all = tokio::select! {
                () = wake.notified() => true,
                changed = running.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    false
                }
            };
            let current = running.borrow_and_update().clone();
            let places: Vec<_> = current
                .iter()
                .filter(|&place| all || !previous.contains(place))
                .cloned()
                .collect();
            previous = current;
            if !places.is_empty() {
                expire_running(&deps, &places).await;
            }
        }
    });
    Some(DistributionExpiry {
        _task: AbortOnDropHandle::new(task),
        hourly,
    })
}

async fn expire_running(deps: &DiagnosticExpiryDeps, places: &[WslPlace]) {
    let Some(cutoff) = cutoff(&deps.configuration) else {
        return;
    };
    let homes = match read_account_homes(&deps.reads).await {
        Ok(homes) => homes,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the distribution account homes could not be read for diagnostic expiry"
            );
            Vec::new()
        }
    };
    for place in places {
        let mut accounts = Vec::new();
        for home in &homes {
            if home.has_removal_begun || !home.distribution_homes.contains(place) {
                continue;
            }
            if let (Some(provider), Some(account)) = (
                ProviderId::new(home.provider.clone()),
                ProviderAccountId::new(home.account_id.clone()),
            ) {
                accounts.push((provider, account));
            } else {
                tracing::warn!(
                    "the stored provider or account id for diagnostic expiry is invalid"
                );
            }
        }
        let request = ExpireDiagnostics { cutoff, accounts };
        if let Err(error) = wsl::request_if_running::<()>(&deps.spawner, place, &request).await {
            tracing::warn!(
                distribution = place.distro.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "the distribution's diagnostics could not be expired"
            );
        }
    }
}

impl ExpireDiagnostics {
    /// Runs the same metered expiry as the native daemon. Fails if the pass cannot run.
    pub(crate) async fn serve(self, spawner: &Spawner) -> io::Result<()> {
        let data = wsl::guest_folders(spawner)?.data.clone();
        let mut expire = metered_job(
            DIAGNOSTIC_EXPIRY_BUDGET,
            Box::new(move |_stop| {
                let data = data.clone();
                let request = self.clone();
                async move {
                    let count = run_blocking(move || request.expire(&data)).await?;
                    Ok(Some(count.workload()))
                }
                .boxed()
            }),
        );
        expire(CancellationToken::new())
            .await
            .map_err(io::Error::other)
    }

    fn expire(self, data: &Path) -> ExpiryCount {
        let mut count = ExpiryCount::default();
        for (provider, account) in self.accounts {
            let Some(descriptor) = descriptor_of(provider.as_str()) else {
                continue;
            };
            let home = home_path(data, &account);
            if is_account_home(data, &home) {
                expire_home(descriptor, data, &home, self.cutoff, &mut count);
            }
        }
        for descriptor in PROVIDERS {
            if let Some(folder) = descriptor.switching_home_folder {
                expire_home(
                    descriptor,
                    data,
                    &data.join(folder),
                    self.cutoff,
                    &mut count,
                );
            }
        }
        count
    }
}

fn expire_home(
    provider: &ProviderDescriptor,
    data: &Path,
    home: &Path,
    cutoff: SystemTime,
    count: &mut ExpiryCount,
) {
    match plain_folder(data, home) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the distribution's provider home could not be read"
            );
            return;
        }
    }
    for folder in account_home_diagnostic_folders(provider, home) {
        match plain_folder(home, &folder) {
            Ok(true) => expire_folder(&folder, cutoff, count, |_| false),
            Ok(false) => {}
            Err(error) => tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a provider diagnostic folder could not be read"
            ),
        }
    }
    if let Some(expire) = provider.guest_log_expiry {
        match expire(home, cutoff) {
            Ok(rows) => count.rows_deleted += rows,
            Err(error) => tracing::warn!(
                error = &*error as &(dyn std::error::Error + 'static),
                "a provider's local diagnostics could not be expired"
            ),
        }
    }
}

// A link on the way to a diagnostic folder must never lead expiry into another folder.
fn plain_folder(root: &Path, path: &Path) -> io::Result<bool> {
    for part in path.ancestors().take_while(|part| *part != root) {
        if !std::fs::symlink_metadata(part)
            .none_if_missing()?
            .is_some_and(|entry| entry.is_dir())
        {
            return Ok(false);
        }
    }
    Ok(true)
}
