//! A read's transient service: one the daemon starts as its own child for one read no session
//! names, on an account's home or the person's own Codex folder, on a socket of its own beside the
//! home's, with the home's own switches and no record, relay or export, never the home's service.
//! It is made while the read holds the home and lets the home go only once it has stopped, so at
//! most one transient service runs on a home at a time, and it unloads a conversation as its
//! connection drops. Nothing restarts it, its retirement runs once whether its read settles or
//! is dropped, and the daemon's stop stops one still running.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::create_private_folder;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio_util::task::TaskTracker;

use crate::service::command_line::compose_thread_unload_override;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::{
    CodexServiceRegistry, RegisteredServices, home_config_overrides, home_socket_path,
    own_socket_path,
};
use crate::service::supervisor::refusals::shut_down_refusal;
use crate::service::supervisor::{CodexService, CodexServiceSocket};
use crate::session::errors::CodexError;

/// Held per home from a transient service's making until it has stopped.
pub(super) static TRANSIENT_HOLDS: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

/// A read's transient service with its home's hold, held among the transient services; dropping it
/// retires the service, so a read that settles and one whose caller dropped it both stop it once.
pub(super) struct HeldTransientService {
    service: Arc<CodexService>,
    // Taken only by the drop, which hands it to the retirement.
    hold: Option<KeyHold<'static, PathBuf>>,
    services: Arc<Mutex<RegisteredServices>>,
    tasks: TaskTracker,
}

impl CodexServiceRegistry {
    // Runs `read` on a transient service on the home `hold` holds, of `kind`, started for the
    // read and stopped once the read settled or was dropped and the service is free, the hold let
    // go only then. Fails as the service's socket cannot be named or its folder made, once the
    // daemon is shutting down, as the start fails, and as `read` fails.
    pub(super) async fn read_on_transient<Answer, Failure, Reading>(
        &self,
        hold: KeyHold<'static, PathBuf>,
        kind: CodexHomeKind,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, Failure>
    where
        Reading: Future<Output = Result<Answer, Failure>>,
        Failure: From<CodexError>,
    {
        let transient = self.transient_service(hold, kind)?;
        self.start_transient(transient.service()).await?;
        read(Arc::clone(transient.service())).await
    }

    // A transient service on the home `hold` holds, of `kind`, made but not started, held among
    // the transient services until the returned service is dropped. Fails as its socket cannot be
    // named, and once the daemon is shutting down, so a read that takes the home after the
    // shutdown began starts no process; the hold is let go with the failure.
    pub(super) fn transient_service(
        &self,
        hold: KeyHold<'static, PathBuf>,
        kind: CodexHomeKind,
    ) -> Result<HeldTransientService, CodexError> {
        let codex_home = hold.key().clone();
        let mut config_overrides = home_config_overrides(&kind);
        // After the shared delay, so a probe's conversation unloads as its connection drops.
        config_overrides.push(compose_thread_unload_override(Duration::ZERO));
        let path = own_socket_path(&codex_home).map_err(|error| CodexError::Transport {
            detail: "The socket of a Codex read's own service could not be named.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
        let home_socket = home_socket_path(&codex_home);
        let service = CodexService::new(
            CodexServiceHome { codex_home, kind },
            CodexServiceSocket { path, home_socket },
            CodexServiceKind::Transient,
            Arc::clone(&self.dependencies),
            config_overrides,
        );
        let mut services = self.lock();
        if services.is_shutting_down {
            return Err(shut_down_refusal());
        }
        services.transient.push(Arc::clone(&service));
        Ok(HeldTransientService {
            service,
            hold: Some(hold),
            services: Arc::clone(&self.services),
            tasks: self.dependencies.tasks.clone(),
        })
    }

    // Starts `service`, a read's transient one, its socket's folder made first. Fails as the
    // folder cannot be made and as the start fails.
    pub(super) async fn start_transient(&self, service: &CodexService) -> Result<(), CodexError> {
        make_socket_folder(service)?;
        service
            .ensure_started(self.dependencies.startup_timeout)
            .await
    }

    // Whether a read's transient service is on `codex_home`.
    pub(super) fn has_transient_on(&self, codex_home: &Path) -> bool {
        self.lock()
            .transient
            .iter()
            .any(|transient| transient.home().codex_home == codex_home)
    }

    // Every read's transient service on `provider_account_id`'s home, which stays held until its
    // read's retirement forgets it.
    pub(super) fn account_transients(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Vec<Arc<CodexService>> {
        self.lock()
            .transient
            .iter()
            .filter(|transient| transient.home().provider_account_id() == Some(provider_account_id))
            .cloned()
            .collect()
    }
}

impl HeldTransientService {
    /// The transient service itself.
    pub(super) fn service(&self) -> &Arc<CodexService> {
        &self.service
    }
}

impl Drop for HeldTransientService {
    // Stops the service on the driver's tracked tasks once it is free to stop, a start still under
    // way waited out first, and forgets it, then lets the hold go, so no read on its home starts
    // another while it stops; a shutdown meanwhile ends the wait once it has stopped the service,
    // and a read that takes the home after it starts none.
    fn drop(&mut self) {
        let service = Arc::clone(&self.service);
        let hold = self.hold.take().expect("the hold is taken only here");
        let services = Arc::clone(&self.services);
        self.tasks.spawn(async move {
            let freed = tokio::select! {
                freed = service.when_free_to_stop() => freed,
                () = service.when_shut_down() => return,
            };
            // No session runs on it, so a failed wait stops it all the same.
            if let Err(error) = freed {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether a codex read's own service is free could not be read; it is stopped"
                );
            }
            service.stop().await;
            lock(&services)
                .transient
                .retain(|transient| !Arc::ptr_eq(transient, &service));
            drop(hold);
        });
    }
}

// Makes the folder of `service`'s own socket, which Codex listens in.
fn make_socket_folder(service: &CodexService) -> Result<(), CodexError> {
    let folder = service
        .socket_path()
        .parent()
        .expect("a socket of its own sits in the home's control socket folder");
    create_private_folder(folder).map_err(|error| CodexError::Transport {
        detail: "The folder of a Codex read's own service's socket could not be made.".to_owned(),
        cause: Some(Box::new(error)),
    })
}
