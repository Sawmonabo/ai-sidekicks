//! A process keeps its launch's personal folder through redials. Privacy switches are
//! command-line arguments, so changing the folder requires a new account process.

use std::path::{Path, PathBuf};

use sidekicks_std::mutex_lock::lock;

use super::CodexService;
use super::runner::RunnerInput;
use super::transition::event::SupervisorEvent;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::registry::personal_folder::check_personal_folder;
use crate::session::errors::CodexError;

impl CodexService {
    // A terminal on an earlier folder can still have clients while it retires.
    // It must never inherit settings from the next terminal.
    fn selected_personal_home(&self) -> PathBuf {
        match self.kind() {
            CodexServiceKind::Terminal | CodexServiceKind::Joined => self.home.codex_home.clone(),
            CodexServiceKind::Account | CodexServiceKind::Transient => {
                self.dependencies.personal_home.current()
            }
        }
    }

    /// Pin the source of a personal read before sharing it. Even an empty stand-in
    /// belongs to the login that selected it. Startup checks the pinned path.
    pub(in crate::service) fn bind_personal_read(&self, source: &Path) {
        *lock(&self.launch_personal_home) = Some(source.to_owned());
    }

    /// Select once under the start lock, before reading a record or composing switches.
    pub(super) async fn select_personal_home(&self) -> Result<(), CodexError> {
        let folder = if self.kind() == CodexServiceKind::Transient
            && self.home.kind == CodexHomeKind::PersonalFolder
        {
            self.check_personal_home()?;
            self.launch_personal_home()
        } else {
            self.selected_personal_home()
        };
        if self.dependencies.guest.is_none() {
            check_personal_folder(&self.dependencies.data_folder, &folder)
                .await
                .map_err(|error| CodexError::Transport {
                    detail: "Couldn't check the personal Codex folder".to_owned(),
                    cause: Some(Box::new(error)),
                })?;
        }
        *lock(&self.launch_personal_home) = Some(folder);
        self.check_personal_home()
    }

    /// Host path for the launch, or the current selection before the first start.
    pub(in crate::service) fn launch_personal_home(&self) -> PathBuf {
        let launch = lock(&self.launch_personal_home).clone();
        launch.unwrap_or_else(|| self.selected_personal_home())
    }

    /// A replacement may have waited through another login refresh before promotion.
    pub(crate) fn personal_home_changed(&self) -> bool {
        let selected = self.selected_personal_home();
        lock(&self.launch_personal_home)
            .as_ref()
            .is_some_and(|folder| folder.as_os_str() != selected.as_os_str())
    }

    /// Refuse new work on the previous launch. A later acquisition retries a failed move.
    pub(crate) fn check_personal_home(&self) -> Result<(), CodexError> {
        self.check_selected_home()
            .inspect_err(|_| self.request_home_change(false))
    }

    /// Preflight must not initiate a move on the person's behalf.
    pub(in crate::service) fn check_selected_home(&self) -> Result<(), CodexError> {
        if !self.personal_home_changed() {
            return Ok(());
        }
        Err(CodexError::Transport {
            detail: "Personal Codex folder changed".to_owned(),
            cause: None,
        })
    }

    /// Retry only for this launch. A driver without session recovery requests a drain.
    pub(crate) fn request_home_change(&self, drain: bool) {
        if self.kind() == CodexServiceKind::Account
            && let Some(launch) = self.current_launch()
        {
            self.send_input(
                RunnerInput::event(SupervisorEvent::PersonalHomeChanged { drain })
                    .for_launch(launch),
            );
        }
    }
}
