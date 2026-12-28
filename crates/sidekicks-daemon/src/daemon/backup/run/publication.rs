//! Keep the destination locked through the last disk operation, even if the
//! requesting task stops. Only a verified publication can retire earlier copies.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::daemon::backup::{
    BACKUP_DATABASE_FILE_NAME, BACKUP_HOME_FILE_NAME, BACKUP_MANIFEST_FILE_NAME,
    BACKUP_MANIFEST_MAX_BYTES, BackupManifest, read_backup_manifest,
};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, LeftoverSweep, RegularFileOpen,
    check_no_nested_mounts, create_file_atomically, create_missing_private_folders,
    create_new_file, create_new_private_folder, entry_identity, file_facts_of, flush_folder,
    open_regular_file, real_path, remove_regular_file, remove_tree, rename_without_replacing,
};
use sidekicks_recovery::database_file::newest_backup::{BackupOrder, standalone_database};
use sidekicks_recovery::database_file::{
    ROLLBACK_JOURNAL_SUFFIX, SHARED_MEMORY_SUFFIX, WRITE_AHEAD_LOG_SUFFIX,
};
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::transfer::{BackupHold, BackupOwners};
use sidekicks_store::database::sibling_path;

use super::{
    BACKUP_FILE_MODE, BACKUP_LOCK_FILE_NAME, BackupDeps, BackupRunError, BackupScan, at,
    visit_backups,
};
use crate::daemon::backup::generations::{BackupGeneration, backups_to_prune};

// An empty file made before the copy, so even a crash leaves evidence for the next cleanup.
const BACKUP_OWNER: &str = ".sidekicks-backup";
const STAGED_MANIFEST: &str = "manifest.pending";

/// One locked destination. Each worker that can change it retains a share.
pub(super) struct Destination {
    folder: PathBuf,
    lock: File,
    identity: DirectoryIdentity,
}

/// The generation that this backup owns while its files and the mirror are written.
pub(in crate::daemon::backup) struct WritingBackup {
    destination: Arc<Destination>,
    /// The generation's own folder.
    pub(in crate::daemon::backup) folder: PathBuf,
    held: HeldFolder,
    database: EntryIdentity,
    marker: FileFacts,
}

/// The database checked before mirroring and the home path written beside it.
pub(in crate::daemon::backup) struct CheckedCopy {
    /// The active generation, including its lock.
    pub(in crate::daemon::backup) active: Arc<WritingBackup>,
    owners: BackupOwners,
    files: CopyFiles,
}

#[derive(Clone, Copy)]
struct CopyFiles {
    database: FileFacts,
    home: FileFacts,
}

/// Between runs, remember the actual destination, generation and all three
/// files. Keeping a handle open between runs can delay deletion on Windows.
pub(super) struct Publication {
    destination: DirectoryIdentity,
    /// The path used to select the protected generation in a retention pass.
    pub(super) folder: PathBuf,
    generation: DirectoryIdentity,
    marker: FileFacts,
    manifest: FileFacts,
    files: CopyFiles,
}

// A sync program may replace or complete a generation during the scan.
#[derive(PartialEq, Eq)]
struct Candidate {
    generation: DirectoryIdentity,
    files: BTreeMap<OsString, FileFacts>,
}

impl Destination {
    /// Takes the configured folder's lock. Fails if the location is not
    /// safe for backups or another writer already holds it.
    pub(super) fn open(
        data: &Path,
        folder: PathBuf,
        is_default: bool,
    ) -> Result<Arc<Self>, BackupRunError> {
        let lock = take_folder_lock(data, &folder, is_default)?;
        let identity = real_path(&folder)
            .and_then(|path| DirectoryIdentity::read(&path))
            .map_err(at(&folder))?;
        let destination = Arc::new(Self {
            folder,
            lock,
            identity,
        });
        destination.verify().map_err(at(&destination.folder))?;
        Ok(destination)
    }

    fn verify(&self) -> io::Result<()> {
        let lock = file_facts_of(&self.lock)?;
        if lock.link_count != 1
            || self.identity != DirectoryIdentity::read(&real_path(&self.folder)?)?
            || entry_identity(&self.folder.join(BACKUP_LOCK_FILE_NAME))?.identity != lock.identity
        {
            return Err(io::Error::other("the backup destination changed"));
        }
        Ok(())
    }

    /// Start a private generation under the held destination.
    pub(super) fn begin(self: Arc<Self>, id: &str) -> io::Result<(Arc<WritingBackup>, Arc<File>)> {
        self.verify()?;
        let folder = self.folder.join(id);
        let held = create_backup_folder(&folder)?;
        let marker = published_file(&folder, BACKUP_OWNER)?;
        held.require_named_entry(&folder)?;
        let path = folder.join(staging_name());
        let file = create_new_file(&path, BACKUP_FILE_MODE)?;
        let database = file_facts_of(&file)?.identity;
        let active = WritingBackup {
            destination: self,
            folder,
            held,
            database,
            marker,
        };
        active.verify()?;
        Ok((Arc::new(active), Arc::new(file)))
    }
}

impl WritingBackup {
    /// The shared destination for this generation's mirror.
    pub(in crate::daemon::backup) fn destination(&self) -> &Path {
        &self.destination.folder
    }

    /// Check the generation before each change to it.
    pub(super) fn verify(&self) -> io::Result<()> {
        self.destination.verify()?;
        self.held.require_named_entry(&self.folder)?;
        if self.marker != published_file(&self.folder, BACKUP_OWNER)? {
            return Err(io::Error::other("the backup owner changed"));
        }
        Ok(())
    }

    /// Confirm the original generation and refuse any SQLite companion
    /// beside the empty target before the writer opens the file.
    pub(super) fn verify_stage(&self) -> io::Result<()> {
        self.verify()?;
        let staged = self.staged_path();
        for suffix in [
            WRITE_AHEAD_LOG_SUFFIX,
            ROLLBACK_JOURNAL_SUFFIX,
            SHARED_MEMORY_SUFFIX,
        ] {
            if fs::symlink_metadata(sibling_path(&staged, suffix))
                .none_if_missing()?
                .is_some()
            {
                return Err(io::Error::other(
                    "the empty copy acquired a SQLite companion",
                ));
            }
        }
        Ok(())
    }

    /// The exclusively reserved SQLite destination.
    pub(super) fn staged_path(&self) -> PathBuf {
        self.folder.join(staging_name())
    }

    /// Clear only the unfinished generation from this attempt.
    pub(super) fn abandon(self: Arc<Self>) -> io::Result<()> {
        self.verify()?;
        let Some(selected) = Candidate::read(&self.folder, Some(&|| self.verify()))? else {
            return Err(io::Error::other(
                "the unfinished backup has unrelated files",
            ));
        };
        let staged = staging_name();
        if selected
            .files
            .contains_key(OsStr::new(BACKUP_MANIFEST_FILE_NAME))
            || [staged.as_str(), BACKUP_DATABASE_FILE_NAME]
                .into_iter()
                .any(|name| {
                    selected
                        .files
                        .get(OsStr::new(name))
                        .is_some_and(|file| file.identity != self.database)
                })
        {
            return Ok(());
        }
        remove_selected(&self.destination, &self.folder, &selected)
    }
}

impl CheckedCopy {
    /// Record the checked database and write the original home before
    /// handing the copy to mirror readers.
    pub(super) fn finish(
        active: Arc<WritingBackup>,
        database: FileFacts,
        home: &Path,
        owners: BackupOwners,
    ) -> io::Result<Arc<Self>> {
        active.verify()?;
        let bytes = serde_json::to_vec(home).map_err(io::Error::other)?;
        let home = write_record(&active.folder, BACKUP_HOME_FILE_NAME, &bytes)?;
        let copy = Arc::new(Self {
            active,
            owners,
            files: CopyFiles { database, home },
        });
        copy.verify()?;
        Ok(copy)
    }

    /// Keep the checked files unchanged through mirroring and publication.
    pub(in crate::daemon::backup) fn verify(&self) -> io::Result<()> {
        self.active.verify()?;
        self.files.verify(&self.active.folder)
    }

    /// Database byte count at the integrity check.
    pub(super) fn size(&self) -> u64 {
        self.files.database.size
    }

    /// Bind the check to the same copied database before mirroring and at publication.
    pub(super) async fn hold_owners(
        &self,
        deps: &BackupDeps,
    ) -> Result<BackupHold, BackupRunError> {
        deps.move_marker
            .hold_for_backup(&deps.reads, &self.owners)
            .await
            .map_err(BackupRunError::Unusable)
    }

    /// Publish the manifest last and verify the complete generation.
    pub(super) fn publish(
        &self,
        manifest: &BackupManifest,
        _hold: BackupHold,
    ) -> io::Result<Arc<Publication>> {
        self.verify()?;
        let folder = &self.active.folder;
        let bytes = serde_json::to_vec(manifest).map_err(io::Error::other)?;
        if bytes.len() > BACKUP_MANIFEST_MAX_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let staged = write_record(folder, STAGED_MANIFEST, &bytes)?;
        self.verify()?;
        if published_file(folder, STAGED_MANIFEST)? != staged {
            return Err(io::Error::other("the staged backup manifest changed"));
        }
        let path = folder.join(BACKUP_MANIFEST_FILE_NAME);
        rename_without_replacing(&folder.join(STAGED_MANIFEST), &path)?;
        let result = self.finish_publication(manifest, staged.identity);
        if let Err(failure) = result {
            // A failed publication cannot be selected for recovery. Do not
            // withdraw a manifest another process has put in its place.
            self.active.verify()?;
            if entry_identity(&path)?.identity == staged.identity {
                remove_regular_file(folder, Path::new(BACKUP_MANIFEST_FILE_NAME))?;
                flush_folder(folder)?;
            }
            return Err(failure);
        }
        result
    }

    fn finish_publication(
        &self,
        manifest: &BackupManifest,
        installed: EntryIdentity,
    ) -> io::Result<Arc<Publication>> {
        let folder = &self.active.folder;
        flush_folder(folder)?;
        flush_folder(self.active.destination())?;
        let published = Publication {
            destination: self.active.destination.identity,
            folder: folder.clone(),
            generation: DirectoryIdentity::read(folder)?,
            marker: self.active.marker,
            manifest: published_file(folder, BACKUP_MANIFEST_FILE_NAME)?,
            files: self.files,
        };
        self.active.verify()?;
        published.verify(&self.active.destination)?;
        if published.manifest.identity != installed
            || read_backup_manifest(folder, manifest_reader(None))
                .map_err(io::Error::other)?
                .as_ref()
                != Some(manifest)
        {
            return Err(io::Error::other("the new backup manifest changed"));
        }
        Ok(Arc::new(published))
    }
}

impl CopyFiles {
    fn verify(&self, folder: &Path) -> io::Result<()> {
        if self.database != published_file(folder, BACKUP_DATABASE_FILE_NAME)?
            || self.home != published_file(folder, BACKUP_HOME_FILE_NAME)?
            || !standalone_database(&folder.join(BACKUP_DATABASE_FILE_NAME))?
        {
            return Err(io::Error::other("the backup files changed"));
        }
        Ok(())
    }
}

impl Publication {
    /// Require the exact destination, marker, manifest and original database.
    pub(super) fn verify(&self, destination: &Destination) -> io::Result<()> {
        destination.verify()?;
        if self.destination != destination.identity
            || self.folder.parent() != Some(&destination.folder)
            || self.generation != DirectoryIdentity::read(&self.folder)?
            || self.marker != published_file(&self.folder, BACKUP_OWNER)?
            || self.manifest != published_file(&self.folder, BACKUP_MANIFEST_FILE_NAME)?
        {
            return Err(io::Error::other("the completed backup changed"));
        }
        self.files.verify(&self.folder)
    }
}

// Only a new, private record with the exact serialized value can authorize
// the generation. Read at most one extra byte in case the name changed.
fn write_record(folder: &Path, name: &str, contents: &[u8]) -> io::Result<FileFacts> {
    create_file_atomically(
        &folder.join(name),
        contents,
        BACKUP_FILE_MODE,
        LeftoverSweep::Unswept,
    )
    .map_err(io::Error::other)?;
    flush_folder(folder)?;
    let RegularFileOpen::Opened(file) = open_regular_file(folder, Path::new(name))? else {
        return Err(io::Error::other("the backup record is missing"));
    };
    let facts = file_facts_of(&file)?;
    let mut stored = Vec::new();
    let size = u64::try_from(contents.len()).expect("a record length fits a u64");
    file.take(size + 1).read_to_end(&mut stored)?;
    if stored != contents || facts != published_file(folder, name)? {
        return Err(io::Error::other("the backup record changed"));
    }
    Ok(facts)
}

/// Inspect a generation file without accepting another name for its contents.
pub(super) fn published_file(folder: &Path, name: &str) -> io::Result<FileFacts> {
    let RegularFileOpen::Opened(file) = open_regular_file(folder, Path::new(name))? else {
        return Err(io::Error::other("a backup file is missing or redirected"));
    };
    let facts = file_facts_of(&file)?;
    if facts.link_count != 1 {
        return Err(io::Error::other("a backup file has another name"));
    }
    Ok(facts)
}

impl Candidate {
    // Under the destination lock, recover only interrupted record writes in
    // a marked generation. The final comparison must never clean a new entry.
    fn read(
        folder: &Path,
        admission: Option<&dyn Fn() -> io::Result<()>>,
    ) -> io::Result<Option<Self>> {
        let generation = DirectoryIdentity::read(folder)?;
        let mut files = BTreeMap::new();
        let mut leftovers = Vec::new();
        let staged = staging_name();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                return Ok(None);
            };
            if LeftoverSweep::recognizes(text, is_write_target) {
                if admission.is_none() {
                    return Ok(None);
                }
                leftovers.push((name, entry_identity(&entry.path())?.identity));
                continue;
            }
            if !is_backup_name(text, &staged) || !entry.file_type()?.is_file() {
                return Ok(None);
            }
            let RegularFileOpen::Opened(file) = open_regular_file(folder, Path::new(text))? else {
                return Ok(None);
            };
            let facts = file_facts_of(&file)?;
            if facts.link_count != 1 {
                return Ok(None);
            }
            files.insert(name, facts);
        }
        if let Some(verify) = admission
            && !leftovers.is_empty()
        {
            let Some(marker) = files.get(OsStr::new(BACKUP_OWNER)) else {
                return Ok(None);
            };
            if marker.size != 0 || !is_backup_folder(folder)? {
                return Ok(None);
            }
            check_no_nested_mounts(&real_path(folder)?)?;
            let held = HeldFolder::open_stored(folder, folder)?;
            for (name, original) in leftovers {
                let removed = held.remove_atomic_leftover_while(
                    folder,
                    Path::new(&name),
                    is_write_target,
                    || {
                        verify()?;
                        Ok(generation == DirectoryIdentity::read(folder)?
                            && *marker == published_file(folder, BACKUP_OWNER)?
                            && original == entry_identity(&folder.join(&name))?.identity)
                    },
                );
                match removed {
                    Ok(true) => {}
                    Ok(false) => return Ok(None),
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(Some(Self { generation, files }))
    }
}

fn staging_name() -> String {
    format!("{BACKUP_DATABASE_FILE_NAME}.tmp")
}

// The final manifest arrives by renaming the pending record. Only the
// records passed to write_record can own a temporary or retirement.
fn is_write_target(name: &str) -> bool {
    matches!(name, BACKUP_HOME_FILE_NAME | STAGED_MANIFEST)
}

fn is_backup_name(name: &str, staged: &str) -> bool {
    matches!(name, BACKUP_OWNER | BACKUP_MANIFEST_FILE_NAME)
        || is_write_target(name)
        || [BACKUP_DATABASE_FILE_NAME, staged].iter().any(|base| {
            name.strip_prefix(*base).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "" | WRITE_AHEAD_LOG_SUFFIX | SHARED_MEMORY_SUFFIX | ROLLBACK_JOURNAL_SUFFIX
                )
            })
        })
}

// A partial generation with a marker can be cleaned up after a crash. A
// manifest appearing during the scan disqualifies it from that cleanup.
fn remove_selected(
    destination: &Destination,
    folder: &Path,
    selected: &Candidate,
) -> io::Result<()> {
    check_no_nested_mounts(&real_path(folder)?)?;
    destination.verify()?;
    if !is_backup_folder(folder)? || Candidate::read(folder, None)?.as_ref() != Some(selected) {
        return Err(io::Error::other("the backup changed before cleanup"));
    }
    remove_tree(folder)
}

/// Prune only after rechecking the publication and each selected older
/// generation. Returns whether anything was removed.
pub(super) async fn prune(
    destination: Arc<Destination>,
    published: Arc<Publication>,
    just_finished: bool,
) -> io::Result<bool> {
    run_blocking(move || {
        published.verify(&destination)?;
        let mut generations = Vec::new();
        let mut candidates = BTreeMap::new();
        let mut pruned = Vec::new();
        visit_backups(
            &destination.folder,
            BackupScan::Retention,
            |folder, manifest| {
                let Some(candidate) =
                    Candidate::read(&folder, Some(&|| published.verify(&destination)))?
                else {
                    return Ok(());
                };
                if manifest
                    != read_backup_manifest(&folder, manifest_reader(None))
                        .map_err(io::Error::other)?
                {
                    return Err(io::Error::other("the backup changed during the scan"));
                }
                if let Some(manifest) = manifest {
                    if folder.file_name().and_then(|name| name.to_str())
                        != Some(manifest.backup_id.as_str())
                        || !candidate
                            .files
                            .contains_key(OsStr::new(BACKUP_HOME_FILE_NAME))
                        || !standalone_database(&folder.join(BACKUP_DATABASE_FILE_NAME))?
                    {
                        return Ok(());
                    }
                    if let Some(order) = BackupOrder::of(&manifest) {
                        generations.push(BackupGeneration {
                            folder: folder.clone(),
                            order,
                        });
                    }
                } else {
                    pruned.push(folder.clone());
                }
                candidates.insert(folder, candidate);
                Ok(())
            },
        )?;
        let latest = generations
            .iter()
            .find(|item| item.folder == published.folder)
            .ok_or_else(|| io::Error::other("the completed backup could not be found"))?;
        if !just_finished && generations.iter().any(|item| item.order > latest.order) {
            // A newer generation arrived since this process made its copy.
            // The earlier generation cannot supersede it on a quiet day.
            return Ok(false);
        }
        pruned.extend(backups_to_prune(
            &generations,
            latest,
            jiff::Timestamp::now(),
            &jiff::tz::TimeZone::system(),
        ));
        for folder in &pruned {
            published.verify(&destination)?;
            remove_selected(&destination, folder, &candidates[folder])?;
        }
        Ok(!pruned.is_empty())
    })
    .await
    .map_err(io::Error::other)?
}

/// Create the private folder and its own marker before starting any copy.
pub(super) fn create_backup_folder(folder: &Path) -> io::Result<HeldFolder> {
    create_new_private_folder(folder)?;
    let held = HeldFolder::open(folder)?;
    File::create_new(folder.join(BACKUP_OWNER))?.sync_all()?;
    flush_folder(folder)?;
    Ok(held)
}

/// Only a marked generation may count toward retention or be cleaned up.
pub(super) fn is_backup_folder(folder: &Path) -> io::Result<bool> {
    Ok(folder
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| uuid::Uuid::try_parse(name).is_ok())
        && entry_identity(folder)?.is_folder
        && fs::symlink_metadata(folder.join(BACKUP_OWNER))
            .none_if_missing()?
            .is_some_and(|marker| marker.is_file() && marker.len() == 0))
}

// Never create a replacement for a selected drive that went away.
fn take_folder_lock(data: &Path, folder: &Path, is_default: bool) -> Result<File, BackupRunError> {
    let check =
        || crate::data_acts::erase::storage::check_backup_folder(data, folder).map_err(at(folder));
    check()?;
    if is_default {
        create_missing_private_folders(folder).map_err(at(folder))?;
        check()?;
    }
    let held = HeldFolder::open(folder).map_err(at(folder))?;
    held.require_named_entry(folder).map_err(at(folder))?;
    let lock_path = folder.join(BACKUP_LOCK_FILE_NAME);
    if fs::symlink_metadata(&lock_path)
        .none_if_missing()
        .map_err(at(&lock_path))?
        .is_some_and(|entry| !entry.is_file())
    {
        return Err(at(&lock_path)(io::Error::other(
            "the backup lock must be a regular file",
        )));
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(at(&lock_path))?;
    held.require_named_entry(folder).map_err(at(folder))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(BackupRunError::FolderHeld {
            folder: folder.to_path_buf(),
        }),
        Err(TryLockError::Error(failure)) => Err(at(&lock_path)(failure)),
    }
}
