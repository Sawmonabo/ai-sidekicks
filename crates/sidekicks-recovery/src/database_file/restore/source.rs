//! A listed backup names one generation and the shared mirror on the same drive.
//! Pin that selection through the last copy, even when a sync client reuses a name.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::daemon::backup::{
    BACKUP_DATABASE_FILE_NAME, BACKUP_HOME_FILE_NAME, BACKUP_MANIFEST_FILE_NAME, BackupId,
    BackupListEntry, BackupManifest, read_backup_manifest,
};
use sidekicks_contracts::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::{DirectoryIdentity, FileFacts, HeldFolder, PathRules, file_facts_of};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::{MIRROR_FOLDER_NAME, MIRROR_ROOTS_FILE_NAME};

use crate::database_file::newest_backup::standalone_database;

/// A backup run writes under this lock. Imported copies can lack it.
pub const BACKUP_LOCK_FILE_NAME: &str = "backup.lock";
/// The distribution archive lives beside the native mirror.
pub const DISTRIBUTION_FOLDER: &str = "distributions";
/// The distribution mirror's SQLite file.
pub const DISTRIBUTION_DATABASE: &str = "mirror.db";

/// The CLI names one generation. A window can only resolve a listed id in its chosen folder.
pub enum BackupChoice {
    /// A CLI path, confirmed interactively or explicitly with --yes.
    Folder {
        /// The generation's directory.
        path: PathBuf,
        /// The selection shown at the prompt, absent with --yes.
        expected: Option<Sha256Hex>,
    },
    /// A selection from one listing. The daemon repeats the bounded lookup under the lock.
    Listed {
        /// The folder used for the listing.
        parent: PathBuf,
        /// The selected backup.
        id: BackupId,
        /// The selection shown at confirmation.
        expected: Sha256Hex,
        /// Resolve only an unambiguous id.
        resolve: fn(&Path, &BackupId) -> io::Result<PathBuf>,
    },
}

/// The original named entries and the shared read lock on the mirror during restore.
pub struct RestoreSource {
    pub(super) folder: PathBuf,
    pub(super) manifest: BackupManifest,
    source: Sha256Hex,
    lock: Option<File>,
}

impl BackupChoice {
    /// Bind the choice to its original directory and files. Fail on drift or ambiguity.
    pub fn select(self) -> io::Result<RestoreSource> {
        let (folder, expected) = match self {
            Self::Folder { path, expected } => (path, expected),
            Self::Listed {
                parent,
                id,
                expected,
                resolve,
            } => (resolve(&parent, &id)?, Some(expected)),
        };
        let parent = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let held = HeldFolder::open_stored(parent, parent)?;
        let lock = held
            .open_isolated_file(parent, Path::new(BACKUP_LOCK_FILE_NAME))?
            .map(|(file, _)| file);
        if let Some(file) = &lock {
            match file.try_lock_shared() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::other(
                        "A backup is being written. Wait for it to finish.",
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        let manifest = read_manifest(&folder)?;
        let source = identity(&folder, &manifest)?;
        if expected.is_some_and(|original| original != source) {
            return Err(changed());
        }
        held.require_named_entry(parent)?;
        let selected = RestoreSource {
            folder,
            manifest,
            source,
            lock,
        };
        selected.verify()?;
        Ok(selected)
    }
}

impl RestoreSource {
    /// Details to show for confirmation, retaining the selection for the next process.
    pub fn entry(self) -> BackupListEntry {
        entry(self.manifest, self.source)
    }

    /// The selected generation, used to check its relocation data before stopping.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Path of the original standalone database, before any service stop.
    pub fn database(&self) -> PathBuf {
        self.folder.join(BACKUP_DATABASE_FILE_NAME)
    }

    /// Refuse a changed generation, database, archive, manifest or backup writer lock.
    pub fn verify(&self) -> io::Result<()> {
        let parent = self.folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if self.lock.as_ref().map(file_facts_of).transpose()?
            != file(parent, BACKUP_LOCK_FILE_NAME)?
            || read_manifest(&self.folder)? != self.manifest
            || identity(&self.folder, &self.manifest)? != self.source
            || !standalone_database(&self.database())?
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// Retain the original selection while browsing without opening SQLite or reading file contents.
pub fn list_entry(folder: &Path, manifest: BackupManifest) -> io::Result<BackupListEntry> {
    let source = identity(folder, &manifest)?;
    Ok(entry(manifest, source))
}

fn entry(manifest: BackupManifest, source: Sha256Hex) -> BackupListEntry {
    BackupListEntry {
        source,
        backup_id: manifest.backup_id,
        taken_at: manifest.taken_at,
        total_bytes: manifest.total_bytes,
        app_version: manifest.app_version,
        computer_name: manifest.computer_name,
    }
}

/// Check the source home with the same rules before stopping and when relocating paths.
/// Each character in the stored JSON string can have up to two UTF-16 escape sequences.
pub fn original_home(folder: &Path) -> io::Result<FilesystemPath> {
    let parent = HeldFolder::open_stored(folder, folder)?;
    let record = FileSnapshot::read_isolated(
        &parent,
        &folder.join(BACKUP_HOME_FILE_NAME),
        12 * FILE_PATH_MAX_LEN + 2,
    )?
    .ok_or(io::ErrorKind::NotFound)?;
    let home: FilesystemPath = serde_json::from_slice(&record.bytes)?;
    if !PathRules::Posix.is_absolute(home.as_str())
        && !PathRules::Windows.is_absolute(home.as_str())
    {
        return Err(io::Error::other("The backup has no absolute home folder."));
    }
    Ok(home)
}

fn read_manifest(folder: &Path) -> io::Result<BackupManifest> {
    super::check_restore_path(folder, &folder.join(BACKUP_MANIFEST_FILE_NAME))?;
    read_backup_manifest(folder, manifest_reader(None))
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("the backup manifest is missing"))
}

fn identity(folder: &Path, manifest: &BackupManifest) -> io::Result<Sha256Hex> {
    let parent = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let directory = |path: &Path| {
        let id = DirectoryIdentity::read(path)?;
        if id.is_ambiguous() {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        Ok(id)
    };
    let mirror = |child: &str, name: &str| -> io::Result<_> {
        let path = parent.join(child);
        let Some(id) = directory(&path).none_if_missing()? else {
            return Ok(None);
        };
        Ok(Some((id, file(&path, name)?)))
    };
    // Preserve full-width file ids and timestamps across the JSON number boundary.
    let facts = serde_json::to_string(&(
        folder.as_os_str().as_encoded_bytes(),
        directory(parent)?,
        directory(folder)?,
        manifest,
        file(folder, BACKUP_MANIFEST_FILE_NAME)?,
        file(folder, BACKUP_DATABASE_FILE_NAME)?,
        file(folder, BACKUP_HOME_FILE_NAME)?,
        file(parent, BACKUP_LOCK_FILE_NAME)?,
        mirror(MIRROR_FOLDER_NAME, MIRROR_ROOTS_FILE_NAME)?,
        manifest
            .distribution_parts
            .as_ref()
            .map(|_| mirror(DISTRIBUTION_FOLDER, DISTRIBUTION_DATABASE))
            .transpose()?,
    ))?;
    digest_canonical_json(&serde_json::Value::String(facts)).map_err(io::Error::other)
}

fn file(folder: &Path, name: &str) -> io::Result<Option<FileFacts>> {
    Ok(HeldFolder::open_stored(folder, folder)?
        .open_isolated_file(folder, Path::new(name))?
        .map(|(_, facts)| facts))
}

fn changed() -> io::Error {
    io::Error::other("The selected backup changed or is incomplete. Choose it again.")
}
