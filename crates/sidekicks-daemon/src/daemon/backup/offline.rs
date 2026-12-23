//! Reads backup manifests without opening the store. A window chooses a manifest by id, never by
//! a path it could construct, and the restore checks the id again after taking its lock.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sidekicks_contracts::daemon::backup::{
    BackupId, DaemonBackupRestoredPayload, OfflineBackupListing,
};
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_recovery::database_file::restore::run_database_restore;

use super::distribution;
use super::methods::list_backups;
use super::run::{backup_folder, read_backups};
use crate::daemon::machine_settings::file::{MachineSettingsFile, machine_settings_file_path};
use crate::daemon::schema::schema_parts;
use crate::data_acts::mode_outcome::{not_started, run_data_folder_mode, write_mode_outcome};

/// Lists the backups in a chosen folder or the configured one. Reports a failed read on stdout.
pub(crate) fn run_backup_listing(folder: Option<&Path>, isolated_home: Option<&Path>) -> ExitCode {
    run_data_folder_mode("backup list", isolated_home, |folders| async move {
        let folder = if let Some(folder) = folder {
            folder.to_path_buf()
        } else {
            let settings =
                MachineSettingsFile::new(machine_settings_file_path(&folders.home_folder));
            match backup_folder(&settings, &folders.home_folder).await {
                Ok(folder) => folder,
                Err(error) => return not_started("The backup folder could not be read", &error),
            }
        };
        let path = match FilesystemPath::new(folder.to_string_lossy().into_owned()) {
            Ok(path) => path,
            Err(error) => return not_started("The backup folder could not be named", &error),
        };
        match tokio::task::spawn_blocking(move || list_backups(&folder)).await {
            Ok(Ok(backups)) => DaemonModeOutcome::Result(OfflineBackupListing {
                folder: path,
                backups,
            }),
            Ok(Err(error)) => not_started("The backups could not be listed", &error),
            Err(error) => not_started("The backup listing stopped", &error),
        }
    })
}

/// Restores a folder the command line named or the backup with the selected id. Refuses a
/// selection that disappeared or became ambiguous between confirmation and the restore.
pub(crate) fn restore_from_folder(
    arguments: &[OsString],
    isolated_home: Option<&Path>,
) -> ExitCode {
    let (path, expected_id) = match arguments {
        [parent, id] => match resolve_backup(Path::new(parent), id) {
            Ok((path, id)) => (path.into_os_string(), Some(id)),
            Err(error) => return write_mode_outcome("restore", &error),
        },
        [path] => (path.clone(), None),
        _ => {
            return write_mode_outcome::<()>(
                "restore",
                &DaemonModeOutcome::failed("Choose a backup to restore.".to_owned()),
            );
        }
    };
    run_database_restore(
        &[path],
        &schema_parts().into_schema(),
        isolated_home,
        distribution::Restore::default(),
        expected_id.as_ref(),
    )
}

fn resolve_backup(
    folder: &Path,
    id: &OsStr,
) -> Result<(PathBuf, BackupId), DaemonModeOutcome<DaemonBackupRestoredPayload>> {
    let entries = read_backups(folder)
        .map_err(|error| not_started("The backups could not be read", &error))?;
    let mut matching = entries
        .into_iter()
        .filter(|(_, manifest)| Some(manifest.backup_id.as_str()) == id.to_str());
    match (matching.next(), matching.next()) {
        (Some((path, manifest)), None) => Ok((path, manifest.backup_id)),
        (None, _) => Err(DaemonModeOutcome::refused(
            RefusalCode::DaemonBackupNotFound,
            "That backup is no longer in the folder.".to_owned(),
            BTreeMap::new(),
        )),
        (Some(_), Some(_)) => Err(DaemonModeOutcome::failed(
            "More than one backup in that folder has the same id.".to_owned(),
        )),
    }
}
