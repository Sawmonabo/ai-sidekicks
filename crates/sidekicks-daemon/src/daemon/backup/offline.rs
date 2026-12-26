//! Reads backup manifests without opening the store. A window chooses a manifest by id, never by
//! a path it could construct, and the restore checks the id again after taking its lock.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rusqlite::{Connection, OpenFlags};
use sidekicks_contracts::daemon::backup::{
    BackupId, RESTORE_APPLY, RESTORE_CHECK, RESTORE_RECEIPT, RESTORE_SELECT,
};
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_recovery::database_file::restore::source::{
    BackupChoice, RestoreSource, original_home,
};
use sidekicks_recovery::database_file::restore::{
    RestoreAction, run_database_restore, verify_restore_database,
};
use sidekicks_std::error_description::describe_error;
use url::Url;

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

/// Select and check without touching the live store. Only an explicit apply can replace it.
/// A receipt lookup settles a previous attempt without applying the backup again.
pub(crate) fn restore_from_folder(
    arguments: &[OsString],
    isolated_home: Option<&Path>,
) -> ExitCode {
    let invalid = || {
        write_mode_outcome::<()>(
            "restore",
            &DaemonModeOutcome::failed("Choose a backup to restore.".to_owned()),
        )
    };
    let Some((mode, rest)) = arguments.split_first() else {
        return invalid();
    };
    if mode == RESTORE_SELECT || mode == RESTORE_CHECK {
        if (mode == RESTORE_SELECT && rest.len() != 1) || (mode == RESTORE_CHECK && rest.len() != 3)
        {
            return invalid();
        }
        let Some(choice) = choice(rest) else {
            return invalid();
        };
        let outcome = match choice.select() {
            Err(error) => DaemonModeOutcome::refused(
                RefusalCode::DaemonBackupNotFound,
                describe_error(&error),
                BTreeMap::new(),
            ),
            Ok(source) => {
                if mode == RESTORE_CHECK
                    && let Err(error) = preflight(&source)
                {
                    return write_mode_outcome::<()>(
                        "restore",
                        &not_started("The backup could not be verified", &error),
                    );
                }
                DaemonModeOutcome::Result(source.entry())
            }
        };
        return write_mode_outcome("restore", &outcome);
    }
    let Some((request, rest)) = rest.split_first() else {
        return invalid();
    };
    let Some(request_id) = request
        .to_str()
        .and_then(|id| ClientUuid::new(id.to_owned()).ok())
    else {
        return invalid();
    };
    let action = if mode == RESTORE_RECEIPT && rest.is_empty() {
        RestoreAction::Receipt
    } else if mode == RESTORE_APPLY
        && let Some(choice) = choice(rest)
    {
        RestoreAction::Apply(choice)
    } else {
        return invalid();
    };
    run_data_folder_mode("restore", isolated_home, |folders| async move {
        run_database_restore(
            &folders.home_folder,
            action,
            &schema_parts().into_schema(),
            isolated_home.is_some(),
            distribution::Restore::default(),
            request_id,
        )
        .await
    })
}

fn choice(arguments: &[OsString]) -> Option<BackupChoice> {
    match arguments {
        [path] => Some(BackupChoice::Folder {
            path: path.into(),
            expected: None,
        }),
        [path, source] => Some(BackupChoice::Folder {
            path: path.into(),
            expected: Some(Sha256Hex::new(source.to_str()?.to_owned())?),
        }),
        [parent, id, source] => Some(BackupChoice::Listed {
            parent: parent.into(),
            id: BackupId::new(id.to_str()?.to_owned()).ok()?,
            expected: Sha256Hex::new(source.to_str()?.to_owned())?,
            resolve: resolve_backup,
        }),
        _ => None,
    }
}

fn resolve_backup(folder: &Path, id: &BackupId) -> io::Result<PathBuf> {
    let mut matching = read_backups(folder, None)?
        .into_iter()
        .filter(|(_, manifest)| &manifest.backup_id == id);
    match (matching.next(), matching.next()) {
        (Some((path, _)), None) => Ok(path),
        (None, _) => Err(io::Error::other("That backup is no longer in the folder.")),
        (Some(_), Some(_)) => Err(io::Error::other(
            "More than one backup in that folder has the same id.",
        )),
    }
}

// The archive is standalone. An immutable read never creates a journal on the backup drive.
fn preflight(source: &RestoreSource) -> io::Result<()> {
    original_home(source.folder())?;
    let mut uri =
        Url::from_file_path(source.database()).map_err(|()| io::ErrorKind::InvalidInput)?;
    uri.set_query(Some("immutable=1"));
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let reader = Connection::open_with_flags(uri.as_str(), flags).map_err(io::Error::other)?;
    reader
        .execute_batch("PRAGMA trusted_schema = OFF; PRAGMA cell_size_check = ON;")
        .map_err(io::Error::other)?;
    verify_restore_database(&reader).map_err(io::Error::other)?;
    reader
        .close()
        .map_err(|(_, error)| io::Error::other(error))?;
    source.verify()
}
