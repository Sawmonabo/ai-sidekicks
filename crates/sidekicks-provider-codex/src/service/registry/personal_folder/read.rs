//! Codex's config read and the machine probe on the person's own Codex folder. Each runs on the
//! daemon's service there where one fits; otherwise on a read's transient service on the folder,
//! never the folder's service, which stops once the read settles. A transient service unloads a
//! conversation as its connection drops, so a probe that follows a config read runs on the
//! service the read started. The probe never runs on a joined service, whose unload delay the
//! daemon does not set, so its throwaway conversation would outlive it. A stored turn is read only
//! where the folder's own service failed a wait's reads or answers nothing, so always on a
//! transient service.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::registry::transient::TRANSIENT_HOLDS;
use crate::service::registry::{CodexServiceRegistry, is_terminal_reach_home};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// What a read on the person's own Codex folder is, which decides the service it runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersonalFolderRead {
    /// Codex's config read or write, which starts no conversation, so any service on the folder
    /// serves it.
    Config,
    /// The machine probe, whose throwaway conversation must unload as its connection drops: only
    /// the terminal service, or a transient one that unloads at once.
    Probe,
}

impl CodexServiceRegistry {
    /// Runs `read` on a started service on the person's own Codex folder: for a config read the
    /// daemon's service there, the terminal or a joined one, while it serves; for a probe the
    /// terminal service while it serves; otherwise a read's transient service on the folder,
    /// started once the read holds the folder and stopped once the read settled and the service is
    /// free. Fails as the transient service's socket cannot be named or its folder made, once the
    /// daemon is shutting down, as the start fails, and as `read` fails.
    pub(crate) async fn read_on_personal_folder<Answer, Reading>(
        &self,
        purpose: PersonalFolderRead,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, CodexError>
    where
        Reading: Future<Output = Result<Answer, CodexError>>,
    {
        let folder = self.homes.terminal_reach_home().codex_home;
        if let Some(service) = self.fitting_service(purpose, &folder) {
            service
                .ensure_started(self.dependencies.startup_timeout)
                .await?;
            return read(service).await;
        }
        let hold = TRANSIENT_HOLDS.acquire(folder).await;
        self.read_on_transient(hold, CodexHomeKind::PersonalFolder, read)
            .await
    }

    /// Runs `probe`, the machine probe, on `service`, the one a read on the person's own folder
    /// runs on, where a probe fits it: the terminal service, or a transient one the read started;
    /// otherwise on a service as a [`PersonalFolderRead::Probe`] read takes one. Fails as
    /// [`Self::read_on_personal_folder`] does.
    pub(crate) async fn probe_on_personal_folder<Answer, Probing>(
        &self,
        service: Arc<CodexService>,
        probe: impl FnOnce(Arc<CodexService>) -> Probing,
    ) -> Result<Answer, CodexError>
    where
        Probing: Future<Output = Result<Answer, CodexError>>,
    {
        let is_transient =
            service.kind() == CodexServiceKind::Transient && is_terminal_reach_home(service.home());
        let is_terminal = self
            .daemon_terminal_service()
            .is_some_and(|terminal| Arc::ptr_eq(&terminal, &service));
        if is_transient || is_terminal {
            return probe(service).await;
        }
        self.read_on_personal_folder(PersonalFolderRead::Probe, probe)
            .await
    }

    // The service of the daemon's on `folder` that `purpose` fits and that serves; `None` where
    // the read takes a transient one.
    pub(in crate::service::registry) fn fitting_service(
        &self,
        purpose: PersonalFolderRead,
        folder: &Path,
    ) -> Option<Arc<CodexService>> {
        match purpose {
            PersonalFolderRead::Config => self.service_on(folder),
            PersonalFolderRead::Probe => self.daemon_terminal_service(),
        }
        .filter(|service| service.is_serving())
    }

    // The daemon's own terminal service on the person's own folder, serving or not; `None` where
    // the folder holds no service or a joined one, which terminal reach may still name.
    fn daemon_terminal_service(&self) -> Option<Arc<CodexService>> {
        let home = self.homes.terminal_reach_home();
        self.lock()
            .by_home
            .get(&home.codex_home)
            .filter(|service| service.kind() == CodexServiceKind::Terminal)
            .cloned()
    }
}
