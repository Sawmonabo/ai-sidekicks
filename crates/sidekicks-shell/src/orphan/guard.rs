//! What the daemon reports each of its own children's life to, so that none outlives the daemon
//! unreaped: a terminal's shell, a Claude Code process and the Codex service of a capability read,
//! each recorded as its intent before the start and its process after it, and retired once its
//! reap sees it end. The guard opens by sweeping what a previous run left, so the registry holds
//! only this run's children.

use std::error::Error;
use std::io;
use std::path::Path;

use futures::future::BoxFuture;
use sidekicks_platforms::{pin_child_process, process_identity};
use sidekicks_provider::driver::child_records::DaemonChildRecords;
use sidekicks_std::random_hex::random_hex;

use crate::orphan::registry::{OrphanRegistry, OrphanRegistryError};
use crate::orphan::sweep::{OrphanSweepInterrupted, OrphanSweepResult, sweep_orphans};

/// Why the guard could not open or record a child.
#[derive(Debug, thiserror::Error)]
pub enum OrphanGuardError {
    /// The registry could not be read or written.
    #[error(transparent)]
    Registry(#[from] OrphanRegistryError),
    /// The sweep of a previous run's children ended before it finished.
    #[error(transparent)]
    Sweep(#[from] OrphanSweepInterrupted),
    /// The boot or a started child could not be read.
    #[error("the daemon's boot or a started child of the daemon could not be read")]
    Process(#[source] io::Error),
    /// A nonce could not be drawn.
    #[error("a child's nonce could not be drawn")]
    Nonce(#[source] getrandom::Error),
}

/// Records each of the daemon's own children in the orphan registry across its life; whoever
/// reaps a child retires it when the reap sees it end.
pub struct OrphanGuard {
    registry: OrphanRegistry,
    boot_id: String,
}

/// Sweeps what a previous run left in `data_folder`'s registry, empties it, logs what the sweep
/// did and answers a guard over it. Fails as [`sweep_left_orphans`] does.
pub async fn open_orphan_guard(data_folder: &Path) -> Result<OrphanGuard, OrphanGuardError> {
    let (registry, boot_id, sweep) = sweep_registry(data_folder).await?;
    sweep.log();
    Ok(OrphanGuard { registry, boot_id })
}

/// Sweeps what a previous run left in `data_folder`'s registry and empties it, with no guard kept,
/// for a run that starts no children; answers what the sweep did and could not do. Fails when this
/// boot cannot be read, the sweep's task ends early or the registry cannot be read or written.
pub async fn sweep_left_orphans(data_folder: &Path) -> Result<OrphanSweepResult, OrphanGuardError> {
    let (_, _, sweep) = sweep_registry(data_folder).await?;
    Ok(sweep)
}

/// Whether the folder has children left to settle or a record that could not be understood.
/// Fails when the record cannot be read.
pub async fn has_orphan_records(data_folder: &Path) -> Result<bool, OrphanGuardError> {
    let leftover = OrphanRegistry::new(data_folder).read_leftover().await?;
    Ok(!leftover.entries.is_empty() || leftover.unreadable_cause.is_some())
}

impl DaemonChildRecords for OrphanGuard {
    fn prepare_spawn(&self) -> BoxFuture<'_, Result<String, Box<dyn Error + Send + Sync>>> {
        // The random bytes in a nonce, so no other process carries it by chance.
        const NONCE_RANDOM_BYTES: usize = 16;

        Box::pin(async move {
            let nonce = random_hex(NONCE_RANDOM_BYTES).map_err(OrphanGuardError::Nonce)?;
            self.registry
                .record_intent(&nonce, &self.boot_id)
                .await
                .map_err(OrphanGuardError::Registry)?;
            Ok(nonce)
        })
    }

    fn complete_spawn<'call>(
        &'call self,
        nonce: &'call str,
        process_id: u32,
    ) -> BoxFuture<'call, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            let record = pin_child_process(process_id)
                .and_then(|child| child.record())
                .map_err(OrphanGuardError::Process)?;
            let written = match record {
                Some(record) => self.registry.record_child(nonce, record).await,
                // The child has already ended, so there is nothing to record.
                None => self.registry.retire(nonce).await,
            };
            Ok(written.map_err(OrphanGuardError::Registry)?)
        })
    }

    fn retire<'call>(&'call self, nonce: &'call str) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            if let Err(error) = self.registry.retire(nonce).await {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "The orphan registry could not forget an ended child of the daemon."
                );
            }
        })
    }
}

// Sweeps and empties `data_folder`'s registry, answering it with this boot's id and the sweep's
// result.
async fn sweep_registry(
    data_folder: &Path,
) -> Result<(OrphanRegistry, String, OrphanSweepResult), OrphanGuardError> {
    let boot_id = process_identity(std::process::id())
        .map_err(OrphanGuardError::Process)?
        .ok_or_else(|| {
            OrphanGuardError::Process(io::Error::new(
                io::ErrorKind::NotFound,
                "the daemon's own process reads as ended",
            ))
        })?
        .boot_id
        .as_str()
        .to_owned();
    let registry = OrphanRegistry::new(data_folder);
    let sweep = sweep_orphans(registry.read_leftover().await?, boot_id.clone()).await?;
    registry.forget().await?;
    Ok((registry, boot_id, sweep))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures::future::join_all;
    use sidekicks_platforms::{
        CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, pin_running_process, short_socket_folder,
    };
    use sidekicks_provider::driver::child_records::DaemonChildRecords;
    use sidekicks_provider::driver::test_registry::{
        CodexServicesBeside, serve_as_codex_service_stand_in, write_codex_service_script,
    };

    use super::open_orphan_guard;

    /// The stand-in Codex service: this test program, run by the script the services start.
    const CODEX_SERVICE_STAND_IN: &str = "orphan::guard::tests::a_codex_service_stand_in";

    /// How long a kept service must outlast the sweep.
    const KEPT_WAIT: Duration = Duration::from_secs(2);

    #[tokio::test]
    #[ignore = "run only as the sweep test's Codex service"]
    async fn a_codex_service_stand_in() {
        serve_as_codex_service_stand_in().await;
    }

    // Fails when the service on an account home is recorded as the daemon's own child, or the
    // lasting terminal service is: the sweep then kills a service whose turns a restart keeps.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_start_leaves_every_kept_codex_service_running() {
        if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
            return;
        }
        let folder = short_socket_folder().expect("a scratch folder is made");
        let data_folder = folder.path().join("daemon");
        std::fs::create_dir_all(&data_folder).expect("the data folder is made");
        let guard: Arc<dyn DaemonChildRecords> = Arc::new(
            open_orphan_guard(&data_folder)
                .await
                .expect("the guard opens"),
        );
        let script = write_codex_service_script(folder.path(), CODEX_SERVICE_STAND_IN, None);
        let services = CodexServicesBeside::start(folder.path(), script.path(), &guard).await;

        // The next start's guard sweeps while every service of this one still runs, as after the
        // daemon restarted or died.
        open_orphan_guard(&data_folder)
            .await
            .expect("the next start's guard opens");
        let running = join_all(
            [services.account_process_id, services.lasting_process_id].map(
                |process_id| async move {
                    let Some(process) =
                        pin_running_process(process_id).expect("the process table reads")
                    else {
                        return false;
                    };
                    // A kill the sweep sent lands within the wait; a kept service outlasts it.
                    tokio::time::timeout(KEPT_WAIT, process.wait_for_end())
                        .await
                        .is_err()
                },
            ),
        )
        .await;
        services.stop().await;

        assert_eq!(
            running,
            [true, true],
            "the account home's service, then the terminal service, runs past the sweep"
        );
    }
}
