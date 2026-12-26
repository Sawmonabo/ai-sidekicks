//! Validate the local socket paths and prepare this process's folders before opening the store.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{
    DaemonRunFolder, check_socket_path, check_unix_domain_socket_path, read_command_argument_limit,
};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_store::data_folder::{data_folder, tools_folder};

use super::error::DaemonStartError;
use crate::daemon::backup::run::{backup_folder, default_backup_folder};
use crate::daemon::bun::BunInstall;
use crate::daemon::crash::monitor::{crash_monitor_socket_path, remove_dead_monitor_sockets};
use crate::daemon::machine_settings::file::{MachineSettingsFile, machine_settings_file_path};
use crate::daemon::process::DaemonProcess;
use crate::daemon::process::crash_monitor::CrashMonitor;
use crate::daemon::run_folder::{mint_session_token, prepare_run_folder};
use crate::data_acts::export::{CutShortExport, set_aside_cut_short_export};
use crate::data_acts::isolation::check_isolated_process_state;

/// The folders, session credential and process settings this start will use.
pub(super) struct PreparedEnvironment {
    pub(super) data_folder: PathBuf,
    pub(super) bun: Arc<BunInstall>,
    pub(super) cut_short_export: Option<CutShortExport>,
    pub(super) session_token: String,
    pub(super) shell_lines: Arc<ShellLineReadingBound>,
}

impl DaemonProcess {
    /// Holds the crash monitor from here through shutdown.
    pub(super) async fn prepare_environment(
        &mut self,
        home_folder: &Path,
        run_folder: &DaemonRunFolder,
        daemon_program: &Path,
        is_isolated: bool,
    ) -> Result<PreparedEnvironment, DaemonStartError> {
        let monitor_socket_path =
            crash_monitor_socket_path(&run_folder.folder_path, std::process::id());
        check_socket_path(&run_folder.socket_path).map_err(|source| {
            DaemonStartError::SocketPathRefused {
                path: run_folder.socket_path.clone(),
                source,
            }
        })?;
        let askpass_socket_path = run_folder.askpass_socket_path();
        for path in std::iter::once(&monitor_socket_path).chain(askpass_socket_path.as_ref()) {
            check_unix_domain_socket_path(path).map_err(|source| {
                DaemonStartError::SocketPathRefused {
                    path: path.clone(),
                    source,
                }
            })?;
        }
        let data_folder = data_folder(home_folder);
        if is_isolated {
            check_isolated_process_state(&data_folder)
                .await
                .map_err(DaemonStartError::IsolatedData)?;
        }
        let bun = Arc::new(
            BunInstall::for_release(&tools_folder(&data_folder))
                .map_err(DaemonStartError::BunClient)?,
        );
        if is_isolated {
            bun.skip_download()
                .await
                .map_err(DaemonStartError::BunProgram)?;
        }
        prepare_run_folder(run_folder).await?;
        remove_dead_monitor_sockets(&run_folder.folder_path).await;
        // Under the data folder's lock and before the socket binds, so no export runs meanwhile;
        // the folder is renamed aside here and removed once the socket serves.
        let cut_short_export = set_aside_cut_short_export(&data_folder).await;
        let session_token = mint_session_token().map_err(DaemonStartError::SessionToken)?;
        self.crash_monitor = Some(CrashMonitor::start(
            &self.spawner,
            daemon_program,
            monitor_socket_path,
            home_folder,
            self.data_folder_lock
                .as_ref()
                .expect("the data folder is locked before preparing the environment")
                .root(),
        ));
        let shell_lines = Arc::new(ShellLineReadingBound::new(
            read_command_argument_limit().map_err(DaemonStartError::CommandArgumentLimit)?,
        ));
        Ok(PreparedEnvironment {
            data_folder,
            bun,
            cut_short_export,
            session_token,
            shell_lines,
        })
    }
}

/// Finds the latest backup for a repair, including when the settings file is unreadable.
pub(super) async fn read_backup_settings(
    home_folder: &Path,
) -> (Arc<MachineSettingsFile>, PathBuf) {
    let settings = Arc::new(MachineSettingsFile::new(machine_settings_file_path(
        home_folder,
    )));
    // The repair reads the newest backup, which a failed settings read still finds in the
    // default folder.
    let backup_folder = match backup_folder(&settings, home_folder).await {
        Ok(folder) => folder,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the backup settings could not be read, so the repair reads the default \
                     backups folder"
            );
            default_backup_folder(home_folder)
        }
    };
    (settings, backup_folder)
}
