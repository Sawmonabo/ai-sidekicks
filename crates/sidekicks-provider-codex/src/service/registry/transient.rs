//! A transient service: one the daemon starts as its own child for the reads and account acts no
//! session names, held by each and stopped by its last holder, on an account's home or the person's
//! own Codex folder, on a socket of its own beside the home's, with the home's own switches and no
//! record, relay or export, never the home's service. It is made while its first holder holds the
//! home and lets the home go only once it has stopped, so at most one transient service runs on a
//! home at a time, and it unloads a conversation as its connection drops. Every holder of the same
//! home kind shares the one made on a home while any of them holds it, on an account's home and,
//! for config reads, on the person's own folder, so a sign-in that holds it for minutes queues no
//! read behind it, and sessions created at once start one process. Nothing restarts it, its retirement
//! runs once, when its last holder lets it go or drops it, and the daemon's stop stops one still
//! running.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::create_private_folder;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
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

/// A transient service with its home's hold, held among the transient services; dropping it
/// retires the service, so a holder that settles and one whose caller dropped it both stop it once.
pub(super) struct HeldTransientService {
    service: Arc<CodexService>,
    // Taken only by the drop, which hands it to the retirement.
    hold: Option<KeyHold<'static, PathBuf>>,
    services: Arc<Mutex<RegisteredServices>>,
    tasks: TaskTracker,
    // Set once the retirement has stopped and forgotten the service; dropped unset by a
    // retirement the daemon's stop ended, which stops the service itself.
    retired: Arc<watch::Sender<bool>>,
}

/// The transient service shared on each account home while any holder holds it, and the wake of
/// every caller waiting for a home's hold once one is made, which may be the one it can share.
#[derive(Default)]
pub(super) struct SharedTransients {
    by_home: HashMap<PathBuf, Weak<HeldTransientService>>,
    made: Arc<Notify>,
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
            detail: "The socket of a Codex transient service could not be named.".to_owned(),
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
            retired: Arc::new(watch::Sender::new(false)),
        })
    }

    // A transient service on the home `hold` holds, of `kind`, made as
    // [`Self::transient_service`] makes one and shared there with every caller of the same kind
    // until its last holder lets it go, each waiting caller woken to look. Fails as that does.
    pub(super) fn share_transient_service(
        &self,
        hold: KeyHold<'static, PathBuf>,
        kind: CodexHomeKind,
    ) -> Result<Arc<HeldTransientService>, CodexError> {
        let shared = Arc::new(self.transient_service(hold, kind)?);
        let mut services = self.lock();
        services.shared_transients.by_home.insert(
            shared.service.home().codex_home.clone(),
            Arc::downgrade(&shared),
        );
        services.shared_transients.made.notify_waiters();
        Ok(shared)
    }

    // The transient service shared on `codex_home`, joined, where one of `kind` is held there.
    pub(super) fn join_shared_transient(
        &self,
        codex_home: &Path,
        kind: &CodexHomeKind,
    ) -> Option<Arc<HeldTransientService>> {
        // Let go of the services' lock first, since a joined one dropped as of another kind may
        // be the last hold, whose drop takes that lock.
        let shared = self
            .lock()
            .shared_transients
            .by_home
            .get(codex_home)
            .and_then(Weak::upgrade);
        shared.filter(|shared| shared.service.home().kind == *kind)
    }

    // What wakes every caller waiting for a home's hold once a transient service is shared on any
    // home.
    pub(super) fn transient_shared(&self) -> Arc<Notify> {
        Arc::clone(&self.lock().shared_transients.made)
    }

    // Starts `service`, a transient one held by a read or an account act, its socket's folder made
    // first. Fails as the folder cannot be made and as the start fails.
    pub(super) async fn start_transient(&self, service: &CodexService) -> Result<(), CodexError> {
        make_socket_folder(service)?;
        service
            .ensure_started(self.dependencies.startup_timeout)
            .await
    }

    // Whether a transient service is on `codex_home`.
    pub(super) fn has_transient_on(&self, codex_home: &Path) -> bool {
        self.lock()
            .transient
            .iter()
            .any(|transient| transient.home().codex_home == codex_home)
    }

    // Every transient service on `provider_account_id`'s home, which stays held until its last
    // holder's retirement forgets it, each no longer shared, so a later caller on that home waits
    // for the home's hold instead of starting it again.
    pub(super) fn withdraw_account_transients(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> Vec<Arc<CodexService>> {
        let mut services = self.lock();
        let transients: Vec<Arc<CodexService>> = services
            .transient
            .iter()
            .filter(|transient| transient.home().provider_account_id() == Some(provider_account_id))
            .cloned()
            .collect();
        for transient in &transients {
            services
                .shared_transients
                .by_home
                .remove(&transient.home().codex_home);
        }
        transients
    }
}

impl HeldTransientService {
    /// The transient service itself.
    pub(super) fn service(&self) -> &Arc<CodexService> {
        &self.service
    }

    // Lets `shared` go and answers once the service is retired: at once where this was its last
    // holder, else once every other holder let it go too, or once the daemon's stop, which stops
    // it, ended the retirement.
    pub(super) async fn release(shared: Arc<Self>) {
        let mut retired = shared.retired.subscribe();
        drop(shared);
        if retired.wait_for(|is_retired| *is_retired).await.is_err() {
            tracing::debug!("a codex transient service's retirement was left to the daemon's stop");
        }
    }
}

impl Drop for HeldTransientService {
    // Stops the service on the driver's tracked tasks once it is free to stop, a start still under
    // way waited out first, forgets it and tells its events it is retired, then lets the hold go,
    // so no caller on its home starts another while it stops; a shutdown meanwhile ends the wait
    // once it has stopped the service, and a caller that takes the home after it starts none. A
    // shared one is no longer offered from this point on, its last holder gone.
    fn drop(&mut self) {
        let service = Arc::clone(&self.service);
        let hold = self.hold.take().expect("the hold is taken only here");
        let services = Arc::clone(&self.services);
        let retired = Arc::clone(&self.retired);
        {
            let mut registered = lock(&services);
            let shared = &mut registered.shared_transients.by_home;
            if shared
                .get(&service.home().codex_home)
                .is_some_and(|held| held.strong_count() == 0)
            {
                shared.remove(&service.home().codex_home);
            }
        }
        self.tasks.spawn(async move {
            let freed = tokio::select! {
                freed = service.when_free_to_stop() => freed,
                () = service.when_shut_down() => return,
            };
            // No session runs on it, so a failed wait stops it all the same.
            if let Err(error) = freed {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether a codex transient service is free could not be read; it is stopped"
                );
            }
            service.stop().await;
            lock(&services)
                .transient
                .retain(|transient| !Arc::ptr_eq(transient, &service));
            service.dependencies().events.retired(&service);
            retired.send_replace(true);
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
        detail: "The folder of a Codex transient service's socket could not be made.".to_owned(),
        cause: Some(Box::new(error)),
    })
}
