//! What a service's launch carries and leaves behind: its `-c` switches, the native command it
//! runs and the log its lasting process writes.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::LaunchPolicy;
use sidekicks_provider::service_log::RunningServiceLog;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::native_program::CodexNativeCommand;
use crate::service::command_line::CodexHookCommands;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::LaunchFolders;
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::supervisor::transition::state::SupervisorState;
use crate::service::supervisor::{CodexService, LiveService};
use crate::service::trust::{TerminalVerification, inherited_commands, verify_retained_terminal};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// Only a service waiting for retirement can be reclaimed on its current connection.
pub(super) enum TerminalAccess {
    /// A send held for reconnect still belongs to this period of terminal reach.
    Enabled(TerminalMessages),
    /// Turning reach back on can cancel the retirement worker.
    Retiring(CancellationToken),
    /// Another service owns this home.
    Replaced,
}

impl Default for TerminalAccess {
    fn default() -> Self {
        Self::Enabled(TerminalMessages(CancellationToken::new()))
    }
}

/// A pending message loses permission when its reach or specific dial ends.
pub(super) struct TerminalMessages(CancellationToken);

impl Drop for TerminalMessages {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The retiring connection and the result of its own hook check.
pub(in crate::service) struct TerminalReclaim {
    connection: Arc<CodexAppServerConnection>,
    verification: TerminalVerification,
}

impl LiveService {
    fn open_connection(&self) -> Result<&Arc<CodexAppServerConnection>, CodexError> {
        self.connection
            .as_ref()
            .filter(|connection| !connection.is_closed())
            .ok_or_else(|| CodexError::Transport {
                detail: "The Codex service connection is closed.".to_owned(),
                cause: None,
            })
    }
}

impl CodexService {
    /// The selected conversation home as spelled on the service's own filesystem. A guest
    /// launch must still identify the same directory as the service's host-side key.
    pub(crate) async fn conversation_home_path(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Result<(PathRules, String, LaunchFolders, CancellationToken), CodexError> {
        let folders = self
            .verify_launch_folders(LaunchPolicy::RunningOnly)
            .await?;
        let unavailable = || CodexError::Transport {
            detail: "The selected Codex folder is no longer available.".to_owned(),
            cause: None,
        };
        let payment = self
            .current_payment(account, connection)
            .ok_or_else(unavailable)?;
        let (rules, path) = self.selected_home_path(&folders).ok_or_else(unavailable)?;
        Ok((rules, path, folders, payment))
    }

    /// Return the selected service home in the provider's path syntax if it still matches.
    pub(crate) fn selected_home_path(
        &self,
        folders: &LaunchFolders,
    ) -> Option<(PathRules, String)> {
        let home = &self.home.codex_home;
        let guest = self.dependencies.guest.as_ref();
        let selected = match (guest, folders) {
            (Some(_), LaunchFolders::Switching(target)) => target.path(),
            (None, LaunchFolders::Switching(target)) => target.host_path(),
            (Some(guest), LaunchFolders::Account(_, None)) => {
                guest.account.as_ref()?.local.as_path()
            }
            (None, LaunchFolders::Account(account, None)) => account.configuration_folder.as_path(),
            (
                _,
                LaunchFolders::Account(_, Some(_))
                | LaunchFolders::Read(_)
                | LaunchFolders::MountedSignIn(..)
                | LaunchFolders::Removed(_),
            ) => return None,
        };
        if let Some(guest) = guest {
            selected.to_str()?;
            let path = PathRules::NATIVE.posix_form(selected);
            return (PathRules::Posix.is_absolute(&path)
                && guest.host_path(Path::new(&path)) == *home)
                .then_some((PathRules::Posix, path));
        }
        if selected != home || !home.is_absolute() {
            return None;
        }
        Some((PathRules::NATIVE, home.to_str()?.to_owned()))
    }

    /// Only a transient credential operation uses a Windows home from a distribution. Every
    /// other guest service has a home on the distribution's disk.
    pub(crate) fn uses_mounted_home(&self) -> bool {
        self.dependencies.guest.is_some()
            && self
                .home
                .codex_home
                .starts_with(&self.dependencies.data_folder)
            && self.kind() == CodexServiceKind::Transient
    }

    /// The address plain terminal clients use, in the system that runs this service.
    pub(crate) fn home_socket_path(&self) -> &Path {
        &self.socket.home_socket
    }

    /// The `--listen` address a launch on `socket` starts with: a bare `unix://` on the home's own
    /// control socket, the path otherwise.
    pub(crate) fn listen_address(&self, socket: &Path) -> String {
        if socket == self.socket.home_socket && self.dependencies.guest.is_none() {
            "unix://".to_owned()
        } else {
            format!("unix://{}", socket.display())
        }
    }

    /// The `-c` switches a launch of the service carries past the ones every service shares: the
    /// driver's, then the service's own, so its own win where both set a key.
    pub(crate) fn launch_config_overrides(&self) -> Vec<String> {
        self.dependencies
            .additional_config_overrides
            .iter()
            .chain(&self.config_overrides)
            .cloned()
            .collect()
    }

    /// Codex's native command the service runs; `None` before any start and where it was not
    /// found.
    pub(crate) fn native_command(&self) -> Option<CodexNativeCommand> {
        lock(&self.native_command).clone()
    }

    /// Records `command` as the native command the service runs, `None` where none is known.
    pub(crate) fn set_native_command(&self, command: Option<CodexNativeCommand>) {
        *lock(&self.native_command) = command;
    }

    /// A recovery callback still belongs to its original primary after the socket closes,
    /// until the supervisor removes or replaces it.
    pub(crate) fn has_primary(&self, connection: &CodexAppServerConnection) -> bool {
        self.lock_live()
            .connection
            .as_deref()
            .is_some_and(|current| std::ptr::eq(current, connection))
    }

    /// New work requires that exact primary to still be open. Check closure without
    /// holding the supervisor lock. Charged operations must also verify their payer.
    pub(crate) fn is_current_connection(&self, connection: &CodexAppServerConnection) -> bool {
        self.has_primary(connection) && !connection.is_closed()
    }

    /// Commands verified on the current connection, unavailable as soon as it closes.
    pub(crate) fn hook_commands(&self) -> Option<CodexHookCommands> {
        let live = self.lock_live();
        let commands = live.hook_commands.as_ref()?;
        live.open_connection().ok()?;
        Some(commands.clone())
    }

    /// Pair a hook listing with its own commands. Fails when the connection has closed.
    pub(crate) fn connection_with_hooks(
        &self,
    ) -> Result<(Arc<CodexAppServerConnection>, Option<CodexHookCommands>), CodexError> {
        let live = self.lock_live();
        Ok((
            Arc::clone(live.open_connection()?),
            live.hook_commands.clone(),
        ))
    }

    /// A message waiting for the next dial may survive a reconnect, but not a
    /// retirement followed by a reclaim of the same service.
    pub(crate) fn terminal_reach(&self) -> Option<CancellationToken> {
        match &*lock(&self.terminal_access) {
            TerminalAccess::Enabled(reach) => Some(reach.0.child_token()),
            TerminalAccess::Retiring(_) | TerminalAccess::Replaced => None,
        }
    }

    /// Capture before opening a seat. A reclaim of the very same connection
    /// authorizes fresh work only, never a send waiting under its previous check.
    pub(crate) fn terminal_dispatch(
        &self,
    ) -> Result<(Arc<CodexAppServerConnection>, CancellationToken), CodexError> {
        let withdrawn = || CodexError::Transport {
            detail: "This terminal session no longer accepts messages.".to_owned(),
            cause: None,
        };
        let mut live = self.lock_live();
        if !matches!(*lock(&self.terminal_access), TerminalAccess::Enabled(_)) {
            return Err(withdrawn());
        }
        let primary = Arc::clone(live.open_connection()?);
        let messages = live
            .terminal_messages
            .get_or_insert_with(|| TerminalMessages(primary.disconnected()));
        let admission = messages.0.child_token();
        drop(live);
        // A locked-down copy disables its own hooks. Require the primary's verified
        // commands and reject any change while reading them under the live lock.
        drop(inherited_commands(self)?);
        if admission.is_cancelled() {
            return Err(withdrawn());
        }
        Ok((primary, admission))
    }

    /// Stop admitting new writes while existing terminal work drains.
    pub(crate) fn retire_terminal(&self) -> CancellationToken {
        let mut live = self.lock_live();
        let mut access = lock(&self.terminal_access);
        live.terminal_messages = None;
        match &*access {
            TerminalAccess::Retiring(retiring) => retiring.clone(),
            TerminalAccess::Enabled(_) => {
                let retiring = CancellationToken::new();
                *access = TerminalAccess::Retiring(retiring.clone());
                retiring
            }
            TerminalAccess::Replaced => {
                let retired = CancellationToken::new();
                retired.cancel();
                retired
            }
        }
    }

    /// Whether the registry can reclaim this service from its retirement worker.
    pub(crate) fn is_retiring_terminal(&self) -> bool {
        matches!(*lock(&self.terminal_access), TerminalAccess::Retiring(_))
    }

    /// A side-by-side replacement cannot be reclaimed. Keep an existing retirement
    /// armed until a fixed-socket stop succeeds or the registry reclaims it.
    pub(crate) fn mark_replaced(&self) {
        if self.home.kind == CodexHomeKind::PersonalFolder {
            let mut live = self.lock_live();
            let mut access = lock(&self.terminal_access);
            live.terminal_messages = None;
            if matches!(*access, TerminalAccess::Enabled(_)) {
                *access = TerminalAccess::Replaced;
            }
        }
        self.send(SupervisorEvent::Replaced);
    }

    /// Recheck before restoring terminal access. A passive guest selection cannot
    /// launch hook discovery, so it may only reuse an already verified connection.
    pub(in crate::service) async fn prepare_terminal_reclaim(
        &self,
        may_start: bool,
    ) -> Result<TerminalReclaim, CodexError> {
        let connection = {
            let mut live = self.lock_live();
            if may_start {
                // A failed or canceled check must leave the old commands unavailable.
                live.hook_commands = None;
            }
            Arc::clone(live.open_connection()?)
        };
        let verification = if may_start && self.kind() == CodexServiceKind::Terminal {
            verify_retained_terminal(self, &connection).await?
        } else {
            TerminalVerification {
                commands: inherited_commands(self)?,
                restart: false,
            }
        };
        Ok(TerminalReclaim {
            connection,
            verification,
        })
    }

    /// Cancel retirement only for the connection just checked. A redial must
    /// verify itself before the registry can resume this terminal.
    pub(in crate::service) fn resume_terminal(
        &self,
        reclaim: TerminalReclaim,
    ) -> Result<(), CodexError> {
        let mut live = self.lock_live();
        if !Arc::ptr_eq(live.open_connection()?, &reclaim.connection) {
            return Err(CodexError::Transport {
                detail: "The Codex terminal reconnected during its hook check.".to_owned(),
                cause: None,
            });
        }
        let mut access = lock(&self.terminal_access);
        let TerminalAccess::Retiring(retiring) = &*access else {
            return Err(CodexError::Transport {
                detail: "The Codex terminal changed during its hook check.".to_owned(),
                cause: None,
            });
        };
        live.hook_commands = reclaim.verification.commands;
        retiring.cancel();
        *access = TerminalAccess::default();
        drop(access);
        if reclaim.verification.restart {
            self.request_planned_restart();
        }
        Ok(())
    }

    /// Keep the log while a start or stop can still have an unrecorded process.
    pub(crate) fn active_log_file(&self) -> Option<RunningServiceLog> {
        // A launch precedes its availability notice. A failed launch can
        // still own a child after leaving Starting, even without a record.
        let supervision = self.lock_supervision();
        if matches!(
            supervision.state(),
            SupervisorState::Stopped | SupervisorState::CrashLoop | SupervisorState::ShutDown
        ) && self
            .starting
            .try_lock()
            .is_ok_and(|pending| pending.is_none())
        {
            return None;
        }
        drop(supervision);
        self.lock_lasting_log_file().clone()
    }

    /// Records `log_file` as the log the lasting process a start launches writes.
    pub(crate) fn set_lasting_log_file(&self, log_file: RunningServiceLog) {
        *self.lock_lasting_log_file() = Some(log_file);
    }
}
