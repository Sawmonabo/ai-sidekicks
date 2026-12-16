//! What a service's launch carries and leaves behind: its `-c` switches, the native command it
//! runs and the log its lasting process writes.

use std::path::{Path, PathBuf};

use sidekicks_std::mutex_lock::lock;

use crate::native_program::CodexNativeCommand;
use crate::service::command_line::CodexHookCommands;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;

impl CodexService {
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

    /// The `-c` switches a launch of the service carries past the ones every service shares: the
    /// driver's, then the service's own, so its own win where both set a key.
    pub(crate) fn launch_config_overrides(&self) -> Vec<String> {
        self.dependencies
            .additional_config_overrides
            .iter()
            .chain(&self.config_overrides)
            .cloned()
            .chain(
                self.uses_skill_packs()
                    .then(|| "features.plugins=true".to_owned()),
            )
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

    /// The daemon's command hooks the last start ran the service with; `None` before any start
    /// and where it runs none.
    pub(crate) fn hook_commands(&self) -> Option<CodexHookCommands> {
        lock(&self.hook_commands).clone()
    }

    /// Records `hook_commands` as the daemon's command hooks the service runs with.
    pub(crate) fn set_hook_commands(&self, hook_commands: Option<CodexHookCommands>) {
        *lock(&self.hook_commands) = hook_commands;
    }

    /// The log of the lasting process a start named; `None` before any such start.
    pub(crate) fn lasting_log_file(&self) -> Option<PathBuf> {
        self.lock_lasting_log_file().clone()
    }

    /// Records `log_file` as the log the lasting process a start launches writes.
    pub(crate) fn set_lasting_log_file(&self, log_file: PathBuf) {
        *self.lock_lasting_log_file() = Some(log_file);
    }
}
