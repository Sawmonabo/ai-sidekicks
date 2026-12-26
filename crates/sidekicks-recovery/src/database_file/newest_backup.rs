//! The newest backup's database copy, where the person keeps backups. Each backup is a folder of
//! the backup folder holding its manifest and its database copy side by side; the newest is the one
//! whose manifest was taken last. A folder whose manifest does not read is no backup.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use sidekicks_contracts::daemon::backup::{
    BACKUP_DATABASE_FILE_NAME, BackupManifest, BackupManifestError, read_backup_manifest,
};
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::sibling_path;
use tracing::warn;

use super::{ROLLBACK_JOURNAL_SUFFIX, WRITE_AHEAD_LOG_SUFFIX};

/// Backups are newest by the actual instant in the manifest. A tied instant
/// has one deterministic order across repair, listings and retention.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackupOrder {
    /// The manifest's instant with all precision the clock supports.
    pub taken_at: Timestamp,
    /// The tie breaker for copies from the same instant.
    pub id: String,
}

impl BackupOrder {
    /// Returns no order for an instant outside the supported range.
    pub fn of(manifest: &BackupManifest) -> Option<Self> {
        Some(Self {
            taken_at: manifest.taken_at.timestamp()?,
            id: manifest.backup_id.as_str().to_owned(),
        })
    }
}

/// A published copy stands alone. A journal could hold missing pages. Returns
/// false for an absent copy, a link, a non-file or a nonempty journal. Fails
/// with the original file system error when the names cannot be checked.
pub fn standalone_database(backup: &Path) -> io::Result<bool> {
    if !fs::symlink_metadata(backup)
        .none_if_missing()?
        .is_some_and(|m| m.is_file())
    {
        return Ok(false);
    }
    for suffix in [WRITE_AHEAD_LOG_SUFFIX, ROLLBACK_JOURNAL_SUFFIX] {
        if fs::symlink_metadata(sibling_path(backup, suffix))
            .none_if_missing()?
            .is_some_and(|metadata| !metadata.is_file() || metadata.len() != 0)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The newest backup's database copy in `backup_folder`, `None` when the folder holds none. A
/// backup whose manifest is missing is passed over, and one whose manifest or time does not read,
/// or that holds no database copy, is passed over and named in the service log; any other
/// file-system failure fails the call. Reads on the calling thread.
pub(crate) fn find_newest_backup_database(backup_folder: &Path) -> io::Result<Option<PathBuf>> {
    let Some(entries) = fs::read_dir(backup_folder).none_if_missing()? else {
        return Ok(None);
    };
    let mut newest: Option<(BackupOrder, PathBuf)> = None;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let backup_path = entry.path();
        let Some(order) = read_order(&backup_path)? else {
            continue;
        };
        if newest
            .as_ref()
            .is_some_and(|(newest_order, _)| &order <= newest_order)
        {
            continue;
        }
        let database_path = backup_path.join(BACKUP_DATABASE_FILE_NAME);
        if !standalone_database(&database_path)? {
            warn!(
                backup = %backup_path.display(),
                "the backup holds no standalone database copy and is passed over"
            );
            continue;
        }
        newest = Some((order, database_path));
    }
    Ok(newest.map(|(_, database_path)| database_path))
}

// Omit unreadable dates from the candidates for repair.
fn read_order(backup_path: &Path) -> io::Result<Option<BackupOrder>> {
    let manifest = match read_backup_manifest(backup_path, manifest_reader(None)) {
        Ok(manifest) => manifest,
        Err(BackupManifestError::Read(failure)) => return Err(failure),
        Err(
            error @ (BackupManifestError::InvalidFile(_)
            | BackupManifestError::Parse(_)
            | BackupManifestError::Check(_)),
        ) => {
            warn!(
                backup = %backup_path.display(),
                error = &error as &(dyn Error + 'static),
                "the backup's manifest does not read and the backup is passed over"
            );
            return Ok(None);
        }
    };
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let order = BackupOrder::of(&manifest);
    if order.is_none() {
        warn!(
            backup = %backup_path.display(),
            taken_at = manifest.taken_at.as_str(),
            "the backup's manifest names a time that does not read and the backup is passed over"
        );
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;

    use super::find_newest_backup_database;

    // Writes a backup folder named `name`, with `manifest` as its manifest's bytes when given and a
    // database copy when `has_database`.
    fn write_backup(backup_folder: &Path, name: &str, manifest: Option<&[u8]>, has_database: bool) {
        let backup_path = backup_folder.join(name);
        fs::create_dir(&backup_path).expect("the backup's folder is made");
        if let Some(manifest) = manifest {
            fs::write(backup_path.join("manifest.json"), manifest)
                .expect("the manifest is written");
        }
        if has_database {
            fs::write(backup_path.join("daemon.db"), b"SQLite").expect("the copy is written");
        }
    }

    fn manifest(taken_at: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "backupId": "backup",
            "takenAt": taken_at,
            "appVersion": "0.1.0",
            "serviceVersion": "0.1.0",
            "totalBytes": 6,
            "computerName": "Studio",
        }))
        .expect("a JSON value writes")
    }

    #[test]
    fn finds_the_greatest_taken_at_among_the_backups_that_read() {
        let backup_folder = tempfile::tempdir().expect("a scratch folder is made");
        let backups = backup_folder.path();
        write_backup(
            backups,
            "older",
            Some(&manifest("2026-10-01T08:00:00.000Z")),
            true,
        );
        // Newer than every backup that reads, but each is passed over.
        write_backup(
            backups,
            "no-copy",
            Some(&manifest("2026-10-12T08:00:00.000Z")),
            false,
        );
        write_backup(backups, "not-json", Some(b"{"), true);
        write_backup(
            backups,
            "not-a-manifest",
            Some(br#"{"takenAt":"2026-10-12T08:00:00Z"}"#),
            true,
        );
        write_backup(
            backups,
            "bad-time",
            Some(&manifest("2026-02-30T08:00:00.000Z")),
            true,
        );
        write_backup(backups, "no-manifest", None, true);
        fs::write(backups.join("notes.txt"), b"not a backup").expect("the file is written");
        // Two backups taken at the same time: the first one read wins.
        write_backup(
            backups,
            "tie-one",
            Some(&manifest("2026-10-10T08:00:00.000Z")),
            true,
        );
        write_backup(
            backups,
            "tie-two",
            Some(&manifest("2026-10-10T08:00:00+00:00")),
            true,
        );
        let first_tie = fs::read_dir(backups)
            .expect("the backup folder lists")
            .map(|entry| entry.expect("an entry lists").file_name())
            .find(|name| name == "tie-one" || name == "tie-two")
            .expect("both ties are listed");

        assert_eq!(
            find_newest_backup_database(backups).expect("the backup folder reads"),
            Some(backups.join(first_tie).join("daemon.db"))
        );
        assert_eq!(
            find_newest_backup_database(&backups.join("missing"))
                .expect("a missing backup folder reads as none"),
            None
        );
    }
}
