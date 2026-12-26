//! A process keeps its launch's personal folder through redials. Privacy switches are
//! command-line arguments, so changing the folder requires a new account process.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_std::mutex_lock::lock;

use super::CodexService;
use super::runner::RunnerInput;
use super::transition::event::SupervisorEvent;
use crate::privacy::{LaunchRestrictions, LaunchSettings};
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::registry::personal_folder::check_personal_folder;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// A redial cannot change the switches used for this process. A later successful
/// login must establish the same denials before allowing work on its new policy.
#[derive(Default)]
pub(super) struct PersonalSettings {
    folder: Option<PathBuf>,
    restrictions: LaunchRestrictions,
    destination: Option<sidekicks_platforms::DirectoryIdentity>,
    launch: Option<u64>,
    login: LoginPrivacy,
}

#[derive(Default, PartialEq)]
enum LoginPrivacy {
    #[default]
    Ready,
    Checking,
    Refused,
}

/// Keeps new work off this launch until a login is definitively refused
/// or the authorization now in force satisfies the required settings.
pub(crate) struct LoginCheck {
    service: Arc<CodexService>,
    launch: u64,
    confirmed: bool,
}

impl Drop for LoginCheck {
    fn drop(&mut self) {
        if !self.confirmed {
            self.service.refuse_settings(self.launch);
        }
    }
}

fn unconfirmed() -> CodexError {
    CodexError::Transport {
        detail: "Codex could not confirm this account’s privacy settings.".to_owned(),
        cause: None,
    }
}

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
        lock(&self.launch_personal_home).folder = Some(source.to_owned());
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
        *lock(&self.launch_personal_home) = PersonalSettings {
            folder: Some(folder),
            ..PersonalSettings::default()
        };
        self.check_personal_home()
    }

    /// Retain only the restrictions and the selected guest entry through redials.
    pub(super) fn remember_settings(&self, ticket: u64, settings: &LaunchSettings) {
        let mut launch = lock(&self.launch_personal_home);
        launch.launch = Some(ticket);
        launch.restrictions = settings.restrictions;
        launch.destination = settings.destination;
    }

    /// Reject a later read from another guest directory. A service whose plugins
    /// were disabled cannot install a pack even if its input has since recovered.
    pub(crate) fn effective_restrictions(
        &self,
        settings: &LaunchSettings,
    ) -> Result<LaunchRestrictions, CodexError> {
        let launch = lock(&self.launch_personal_home);
        if launch.destination != settings.destination {
            return Err(unconfirmed());
        }
        Ok(launch.restrictions.including(settings.restrictions))
    }

    /// Refuse new requests while the process is enforcing its new login's policy.
    /// Reads, interrupts and settlement of the actual payer remain available.
    pub(crate) fn check_login_settings(&self) -> Result<(), CodexError> {
        if lock(&self.launch_personal_home).login != LoginPrivacy::Ready {
            return Err(unconfirmed());
        }
        Ok(())
    }

    /// Reserve the launch before dispatching an interactive challenge. Its private
    /// socket can disappear even though the service can still complete the login.
    pub(crate) fn begin_login_check(self: &Arc<Self>) -> Result<LoginCheck, CodexError> {
        let launch = self.current_launch().ok_or_else(unconfirmed)?;
        let mut settings = lock(&self.launch_personal_home);
        if settings.launch != Some(launch) || settings.login != LoginPrivacy::Ready {
            return Err(unconfirmed());
        }
        settings.login = LoginPrivacy::Checking;
        Ok(LoginCheck {
            service: Arc::clone(self),
            launch,
            confirmed: false,
        })
    }

    /// The hand has already settled the payer. Do not rewrite that receipt if
    /// the policy check fails or the connection changes.
    pub(crate) async fn confirm_login_settings(
        self: &Arc<Self>,
        connection: &CodexAppServerConnection,
    ) {
        if let Ok(check) = self.begin_login_check() {
            check.confirm(Some(connection)).await;
        } else if let Some(launch) = self.current_launch()
            && self
                .connection()
                .is_ok_and(|live| std::ptr::eq(live.as_ref(), connection))
        {
            // Another callback cannot confirm a different login on this connection.
            self.refuse_settings(launch);
        }
    }

    /// Keep a negative effective reading tied to its own launch. The supervisor
    /// will retry the planned restart if this connection is currently redialing.
    pub(super) fn refuse_settings(&self, launch: u64) {
        let mut settings = lock(&self.launch_personal_home);
        if settings.launch == Some(launch) && settings.login != LoginPrivacy::Refused {
            settings.login = LoginPrivacy::Refused;
            drop(settings);
            self.request_change_on(launch, false);
        }
    }

    /// Host path for the launch, or the current selection before the first start.
    pub(crate) fn launch_personal_home(&self) -> PathBuf {
        let launch = lock(&self.launch_personal_home).folder.clone();
        launch.unwrap_or_else(|| self.selected_personal_home())
    }

    /// A replacement may have waited through another login refresh before promotion.
    pub(crate) fn personal_home_changed(&self) -> bool {
        let selected = self.selected_personal_home();
        let launch = lock(&self.launch_personal_home);
        launch.login == LoginPrivacy::Refused
            || launch
                .folder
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
            self.request_change_on(launch, drain);
        }
    }

    fn request_change_on(&self, launch: u64, drain: bool) {
        self.send_input(
            RunnerInput::event(SupervisorEvent::PersonalHomeChanged { drain }).for_launch(launch),
        );
    }
}

impl LoginCheck {
    /// Confirm a successful login or a callback whose outcome was lost.
    pub(crate) async fn confirm(self, expected: Option<&CodexAppServerConnection>) {
        let service = self.service.as_ref();
        let confirm = async {
            // Interactive sign-in uses a detached socket. The primary is the
            // connection that must satisfy the policy before it accepts work.
            if service.current_launch() != Some(self.launch) {
                return Err(unconfirmed());
            }
            let primary = service.connection()?;
            let connection = expected.unwrap_or(primary.as_ref());
            service.check_personal_connection(connection)?;
            let settings =
                LaunchSettings::for_launch(service, &service.launch_personal_home()).await?;
            service
                .effective_restrictions(&settings)?
                .confirm(connection)
                .await?;
            settings.verify(service).await?;
            service.check_personal_connection(connection)?;
            if service.current_launch() != Some(self.launch)
                || service.plugin_withdrawal().is_cancelled()
            {
                return Err(unconfirmed());
            }
            Ok::<_, CodexError>(())
        };
        let result = tokio::time::timeout(service.dependencies.startup_timeout, confirm)
            .await
            .unwrap_or_else(|_| Err(unconfirmed()));
        if let Err(error) = result {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Codex could not verify privacy after login"
            );
            return;
        }
        self.release();
    }

    /// Release after a verified policy, a refused start or confirmed retirement.
    /// An unresolved callback instead leaves its original launch unavailable.
    pub(crate) fn release(mut self) {
        let mut selected = lock(&self.service.launch_personal_home);
        if selected.launch == Some(self.launch) && selected.login == LoginPrivacy::Checking {
            selected.login = LoginPrivacy::Ready;
        }
        self.confirmed = true;
    }
}
