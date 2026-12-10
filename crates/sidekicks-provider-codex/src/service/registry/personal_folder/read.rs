//! Codex's config read and the machine probe on the person's own Codex folder. Each runs on the
//! daemon's service there where one fits; otherwise on a transient service on the folder, never
//! the folder's service, which stops once the read settles: config reads share the one running
//! there while any of them holds it, as reads on an account's home do. A transient service unloads
//! a conversation as its connection drops, so a probe that follows a config read runs on the
//! service the read started. The probe never runs on a joined service, whose unload delay the
//! daemon does not set, so its throwaway conversation would outlive it. A stored turn is read only
//! where the folder's own service failed a wait's reads or answers nothing, so always on a
//! transient service. Where the person has no Codex folder, a config read or a probe runs on an
//! empty folder of the daemon's own made for it and removed after, so the read makes no folder of
//! theirs while Codex's system and managed layers still apply.

use std::future::Future;
use std::sync::Arc;

use sidekicks_std::missing_entry::MissingEntry as _;

use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::transient::TRANSIENT_HOLDS;
use crate::service::registry::{CodexServiceRegistry, is_terminal_reach_home};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// The folder under the daemon's data folder a read runs in while the person has no Codex folder.
const CODEX_ABSENT_FOLDER_READ_FOLDER: &str = "codex-personal-read";

/// What a read on the person's own Codex folder is, which decides the service it runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersonalFolderRead {
    /// Codex's config read, which starts no conversation, so any service on the folder serves it.
    Config,
    /// Codex's config write, served as a read is, which lands in the person's own folder even
    /// where it is absent, Codex then making it.
    Write,
    /// A read that starts a throwaway conversation, the machine probe's or the settings' posture,
    /// which must unload as its connection drops: only the terminal service, or a transient one
    /// that unloads at once.
    Probe,
}

impl CodexServiceRegistry {
    /// Runs `read` on a started service on the person's own Codex folder: for a config read the
    /// daemon's service there, the terminal or a joined one, while it serves, else the transient
    /// service on the folder every config read shares while any holds it; for a probe the
    /// terminal service while it serves, else a transient service of its own, since a joined
    /// service may serve the folder. A transient service is stopped once its last read settled and
    /// it is free. With no folder of the person's, either runs on a transient service on an empty
    /// folder of the daemon's own, removed once that service stopped. Fails as the folder cannot be
    /// looked at, as the transient service's socket cannot be named or its folder made, once the
    /// daemon is shutting down, as the start fails, and as `read` fails.
    pub(crate) async fn read_on_personal_folder<Answer, Reading>(
        &self,
        purpose: PersonalFolderRead,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, CodexError>
    where
        Reading: Future<Output = Result<Answer, CodexError>>,
    {
        let home = self.homes.terminal_reach_home();
        let is_present = tokio::fs::try_exists(&home.codex_home)
            .await
            .map_err(|error| CodexError::Transport {
                detail: "Whether the person's Codex folder exists could not be read.".to_owned(),
                cause: Some(Box::new(error)),
            })?;
        if !is_present && purpose != PersonalFolderRead::Write {
            return self.read_on_absent_folder(read).await;
        }
        if matches!(
            purpose,
            PersonalFolderRead::Config | PersonalFolderRead::Write
        ) {
            return self.read_on_home(home, read).await;
        }
        if let Some(service) = self
            .daemon_terminal_service()
            .filter(|service| service.is_serving())
        {
            service
                .ensure_started(self.dependencies.startup_timeout)
                .await?;
            return read(service).await;
        }
        let hold = TRANSIENT_HOLDS.acquire(home).await;
        self.read_on_transient(hold, read).await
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

    // Runs `read` on a transient service on an empty folder of the daemon's own standing in for
    // the person's absent Codex folder, emptied and made for the read, and removes the folder once
    // that service stopped. Fails as the folder cannot be made or removed, the read's own failure
    // first, and as `read_on_personal_folder`'s transient read fails.
    async fn read_on_absent_folder<Answer, Reading>(
        &self,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, CodexError>
    where
        Reading: Future<Output = Result<Answer, CodexError>>,
    {
        let home = CodexServiceHome {
            codex_home: self
                .dependencies
                .data_folder
                .join(CODEX_ABSENT_FOLDER_READ_FOLDER),
            kind: CodexHomeKind::PersonalFolder,
        };
        let folder_failure = |error: std::io::Error| CodexError::Transport {
            detail: "The empty Codex folder a read runs in could not be made or removed."
                .to_owned(),
            cause: Some(Box::new(error)),
        };
        let hold = TRANSIENT_HOLDS.acquire(home.clone()).await;
        // Emptied first, since a read dropped before its end leaves what its service wrote.
        tokio::fs::remove_dir_all(&home.codex_home)
            .await
            .none_if_missing()
            .map_err(folder_failure)?;
        tokio::fs::create_dir_all(&home.codex_home)
            .await
            .map_err(folder_failure)?;
        let answer = self.read_on_transient(hold, read).await;
        // Held again only once the read's service stopped, so nothing runs in the folder removed.
        let hold = TRANSIENT_HOLDS.acquire(home).await;
        let removed = tokio::fs::remove_dir_all(&hold.key().codex_home)
            .await
            .none_if_missing()
            .map_err(folder_failure);
        let answer = answer?;
        removed?;
        Ok(answer)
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
