//! Reads backup manifests without opening the store. A window chooses a manifest by id, never by
//! a path it could construct, and the restore checks the id again after taking its lock.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sidekicks_contracts::daemon::backup::{BackupId, DaemonBackupRestoredPayload};
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_recovery::database_file::restore::run_database_restore;

use super::distribution;
use super::methods::list_backups;
use super::run::{BackupFolderSelection, configured_folder, read_backups};
use crate::daemon::machine_settings::file::{MachineSettingsFile, machine_settings_file_path};
use crate::daemon::schema::schema_parts;
use crate::data_acts::mode_outcome::{not_started, run_data_folder_mode, write_mode_outcome};

/// Lists the backups in a chosen folder or the configured one. Reports a failed read on stdout.
pub(crate) fn run_backup_listing(folder: Option<&Path>, isolated_home: Option<&Path>) -> ExitCode {
    run_data_folder_mode("backup list", isolated_home, |folders| async move {
        let folder = if let Some(folder) = folder {
            BackupFolderSelection {
                path: folder.to_path_buf(),
                is_default: false,
            }
        } else {
            let settings =
                MachineSettingsFile::new(machine_settings_file_path(&folders.home_folder));
            match configured_folder(&settings, &folders.home_folder).await {
                Ok(folder) => folder,
                Err(error) => return not_started("The backup folder could not be read", &error),
            }
        };
        match list_backups(folder, |listing, _, _| Ok(listing)).await {
            Ok(listing) => DaemonModeOutcome::Result(listing),
            Err(error) => not_started("The backups could not be listed", &error),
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
    let entries = read_backups(folder, None)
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
