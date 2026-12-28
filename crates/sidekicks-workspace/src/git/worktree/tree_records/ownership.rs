//! Git reuses the name of a pruned record. The service records the checkout, the
//! repository and that particular record together. Moving a tree rewrites its .git
//! and gitdir links, but leaves the record's commondir file in place. Git writes a
//! new one for each add. A saved tree never supplies this file on put-back.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolderPlace, RegularFileOpen, file_facts_of,
    open_regular_file,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::stored_column::StoredJsonFault;

use crate::file_watch::wsl::HeldDirectory;
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GitRunner;
use crate::git::worktree::copies::{self, Task};
use crate::git::worktree::reads::{
    LINKED_RECORDS_FOLDER_NAME, LinkedTreeRecordError, RECORD_COMMONDIR_FILE_NAME,
    RECORD_GITDIR_FILE_NAME, common_folder_of_record, own_worktree_record, read_linked_tree_record,
};
use crate::trust_envelope::components_equal;
use crate::wsl::distribution_place;

/// An observed mismatch rather than a failed read.
#[derive(Debug, thiserror::Error)]
#[error("the linked worktree no longer matches its registration")]
pub(crate) struct RegistrationChanged;

/// An expected registration or link changed before the operation completed.
pub(super) fn changed() -> io::Error {
    io::Error::other(RegistrationChanged)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct Record {
    repository: DirectoryIdentity,
    folder: DirectoryIdentity,
    commondir: FileFacts,
}

/// Opens a linking file with no other name. Fails on a link or read error.
/// A hard link would evade the exclusions when saving the Git record.
pub(super) fn open_link(record: &Path, name: &str) -> io::Result<Option<(File, FileFacts)>> {
    match open_regular_file(record, Path::new(name))? {
        RegularFileOpen::Gone => Ok(None),
        RegularFileOpen::Opened(file) => {
            let facts = file_facts_of(&file)?;
            if facts.link_count != 1 {
                return Err(io::Error::other("a Git linking file has another hard link"));
            }
            Ok(Some((file, facts)))
        }
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(changed()),
    }
}

/// Reads a single-link regular Git pointer without following links. Blocks and fails
/// on a replaced or unreadable file. A missing pointer returns none.
pub(crate) fn link_facts(record: &Path, name: &str) -> io::Result<Option<FileFacts>> {
    Ok(open_link(record, name)?.map(|(_, facts)| facts))
}

impl Record {
    fn read(path: &Path) -> io::Result<(Self, File)> {
        let common = common_folder_of_record(path).ok_or_else(changed)?;
        let repository = DirectoryIdentity::read(common)?;
        let folder = DirectoryIdentity::read(path)?;
        link_facts(path, RECORD_GITDIR_FILE_NAME)?.ok_or_else(changed)?;
        let (handle, commondir) =
            open_link(path, RECORD_COMMONDIR_FILE_NAME)?.ok_or_else(changed)?;
        Ok((
            Self {
                repository,
                folder,
                commondir,
            },
            handle,
        ))
    }
}

/// One indivisible worktree registration, stored only after a verified creation.
#[derive(Serialize, Deserialize, Clone, Debug, Eq)]
pub(crate) struct TreeRegistration {
    /// The record name under the repository's worktrees directory.
    pub(crate) git_id: String,
    checkout: DirectoryIdentity,
    // A second identity where the filesystem cannot distinguish reused directory ids.
    pointer: Option<Box<FileFacts>>,
    record: Box<Record>,
    // On a disk without directory generations, a pruned record needs
    // independent evidence before another operation can modify the repository.
    repository_config: Option<Box<FileFacts>>,
}

impl PartialEq for TreeRegistration {
    fn eq(&self, other: &Self) -> bool {
        // A normal config edit does not invalidate an intact registration.
        self.same_moved_tree(other) && self.pointer == other.pointer
    }
}

/// The independent repository anchor on disks with ambiguous directory numbers.
pub(crate) const REPOSITORY_CONFIG: &str = "config";

impl TreeRegistration {
    /// The canonical text used for both the row and conditional writes.
    pub(crate) fn text(&self) -> String {
        serde_json::to_string(self).expect("the registration contains only text and file facts")
    }

    /// Parses one stored registration. Fails without exposing the raw row.
    pub(crate) fn parse(text: impl AsRef<str>) -> Result<Self, StoredJsonFault> {
        serde_json::from_str(text.as_ref()).map_err(StoredJsonFault::from)
    }

    /// Whether the disk needs a live directory handle for a lost pointer.
    pub(crate) fn needs_handle(&self) -> bool {
        self.checkout.is_ambiguous()
    }

    /// Whether this known checkout can be identified without its missing pointer.
    /// Blocks and fails on a replaced folder or ambiguous directory identity.
    pub(crate) fn require_missing_pointer(
        &self,
        tree: &Path,
        held: Option<&sidekicks_platforms::HeldFolder>,
    ) -> io::Result<()> {
        if self.needs_handle() {
            match held.ok_or_else(changed)?.read_place() {
                HeldFolderPlace::Standing(path)
                    if path == sidekicks_platforms::real_path(tree)? => {}
                HeldFolderPlace::Unreadable(error) => return Err(error),
                HeldFolderPlace::Standing(_) | HeldFolderPlace::Removed => return Err(changed()),
            }
        }
        if self.checkout != DirectoryIdentity::read(tree)?
            || link_facts(tree, GIT_ENTRY_NAME)?.is_some()
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Checks the checkout itself. Blocks and fails on a missing, linked or replaced folder.
    pub(crate) fn require_checkout(&self, tree: &Path) -> io::Result<()> {
        if self.checkout != DirectoryIdentity::read(tree)? {
            return Err(changed());
        }
        let file = link_facts(tree, GIT_ENTRY_NAME)?.ok_or_else(changed)?;
        if self
            .pointer
            .as_deref()
            .is_some_and(|expected| *expected != file)
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Hold the record by identity across repository renames. A canceled
    /// transfer may still have a blocking writer on the owning filesystem.
    pub(super) async fn hold_link_write(&self) -> KeyHold<'static, EntryIdentity> {
        static WRITES: LazyLock<KeyedLock<EntryIdentity>> = LazyLock::new(KeyedLock::new);
        WRITES.acquire(self.record.folder.identity).await
    }

    /// Updates the pointer only for a file that this row authorized on disk.
    pub(super) fn issued(&self, facts: FileFacts) -> Self {
        Self {
            pointer: self.needs_handle().then(|| Box::new(facts)),
            ..self.clone()
        }
    }

    /// The registered record at a resolved mount. Fails when the basename is not one
    /// component on the owning machine.
    pub(crate) fn record_path(&self, common: &Path) -> io::Result<PathBuf> {
        let record = common.join(LINKED_RECORDS_FOLDER_NAME).join(&self.git_id);
        if !common.is_absolute() || record.file_name() != Some(OsStr::new(&self.git_id)) {
            return Err(changed());
        }
        Ok(record)
    }

    /// Recheck the published pointer even when a durable directory identity
    /// suffices for later registration reads. Fail on either changed endpoint.
    pub(crate) async fn require_placed(
        &self,
        tree: &Path,
        checkout: DirectoryIdentity,
        record: DirectoryIdentity,
        pointer: FileFacts,
    ) -> io::Result<()> {
        let selected = self.checkout;
        if selected != checkout || self.record.folder != record {
            return Err(changed());
        }
        read_within_ceiling(tree, move |tree| {
            if link_facts(tree, GIT_ENTRY_NAME)? != Some(pointer)
                || DirectoryIdentity::read(tree)? != selected
            {
                return Err(changed());
            }
            Ok(())
        })
        .await
    }

    /// Whether a checkout was returned to the same registered Git record.
    pub(crate) fn same_record(&self, other: &Self) -> bool {
        self.git_id == other.git_id && self.record == other.record
    }

    /// Reads the new checkout proof before an exclusive return to its old name.
    /// The caller verifies the contents and both Git links at their original
    /// coordinates. Fails on a replaced directory, record or pointer.
    pub(crate) async fn returned(
        &self,
        folder: &Path,
        record: &Path,
        expected: EntryIdentity,
    ) -> io::Result<Self> {
        self.require_record(record).await?;
        let mut next = self.clone();
        let (directory, (file, facts)) = read_within_ceiling(folder, |path| {
            Ok((
                DirectoryIdentity::read(path)?,
                open_link(path, GIT_ENTRY_NAME)?.ok_or_else(changed)?,
            ))
        })
        .await?;
        if directory.identity != expected {
            return Err(changed());
        }
        next.checkout = directory;
        next.pointer = directory.is_ambiguous().then(|| Box::new(facts));
        if next != *self {
            wait_for_distinct_time(&next).await?;
        }
        let proof = next.clone();
        read_within_ceiling(folder, move |path| proof.require_checkout(path)).await?;
        self.require_record(record).await?;
        drop(file);
        Ok(next)
    }

    /// A Git move can rewrite both links. Only a verified move may refresh the
    /// checkout pointer while the checkout and record themselves stay the same.
    pub(crate) fn same_moved_tree(&self, other: &Self) -> bool {
        self.same_record(other) && self.checkout == other.checkout
    }

    /// The facts that must survive a move. A service-owned worktree may
    /// renew its pointer under a verified move, a personal checkout may not.
    pub(crate) fn snapshot_identity(&self, managed: bool) -> impl Serialize {
        let pointer = if managed {
            None
        } else {
            self.pointer.as_deref()
        };
        (&self.git_id, &self.record, self.checkout, pointer)
    }

    /// External movement cannot renew a missing birth date by directory
    /// identity alone. Only a pointer just written by this repair may differ.
    pub(crate) fn matches_after_repair(
        &self,
        current: &Self,
        rewritten: Option<&FileFacts>,
    ) -> bool {
        self == current
            || (self.same_moved_tree(current)
                && rewritten.is_some()
                && current.pointer.as_deref() == rewritten)
    }

    /// Requires the same repository even when the original record was pruned.
    /// While the record is intact, renew the independent fallback so that a
    /// routine configuration edit cannot strand a later interrupted rebuild.
    /// Fails on a replaced repository or missing proof.
    pub(crate) async fn checked_repository(mut self, common: &Path) -> io::Result<Self> {
        let old = self.clone();
        let anchor = read_within_ceiling(common, move |common| {
            let repository = DirectoryIdentity::read(common)?;
            if repository != old.record.repository {
                return Err(changed());
            }
            if !repository.is_ambiguous() {
                return Ok(None);
            }
            let config = open_link(common, REPOSITORY_CONFIG)?.ok_or_else(changed)?;
            if old.repository_config.as_deref() == Some(&config.1) {
                return Ok(None);
            }
            // Only the same commondir can authorize new fallback evidence.
            if !old.owns_record(&old.record_path(common)?)? {
                return Err(changed());
            }
            Ok(Some(config))
        })
        .await?;
        if let Some((_handle, facts)) = anchor {
            self.repository_config = Some(Box::new(facts));
            wait_for_distinct_time(&self).await?;
            self.require_record(&self.record_path(common)?).await?;
            let checked =
                read_within_ceiling(common, |root| link_facts(root, REPOSITORY_CONFIG)).await?;
            if checked != Some(facts) {
                return Err(changed());
            }
        }
        Ok(self)
    }

    /// Checks the stable record and its repository before a link write.
    /// Blocks and fails if the directory or commondir entry was replaced.
    pub(super) fn owns_record(&self, path: &Path) -> io::Result<bool> {
        Ok(path.file_name() == Some(OsStr::new(&self.git_id))
            && Record::read(path)?.0 == *self.record)
    }

    /// Require the original repository and record after removal reached
    /// its links. An ambiguous directory still needs the original commondir.
    /// Blocks and fails when either directory or its surviving proof changed.
    pub(in crate::git::worktree) fn require_record_remnant(
        &self,
        path: &Path,
        held: &sidekicks_platforms::HeldFolder,
    ) -> io::Result<()> {
        let common = common_folder_of_record(path).ok_or_else(changed)?;
        if self.record_path(common)? != path
            || DirectoryIdentity::read(common)? != self.record.repository
            || DirectoryIdentity::read(path)? != self.record.folder
        {
            return Err(changed());
        }
        let link = held.retiring_file_name(
            path,
            Path::new(RECORD_COMMONDIR_FILE_NAME),
            self.record.commondir,
        )?;
        if link.is_none()
            && (self.record.folder.is_ambiguous() || self.record.repository.is_ambiguous())
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Checks the stable record independently of its checkout, including when the
    /// checkout is gone. Fails on a different repository, record or linking file.
    pub(crate) async fn require_record(&self, record: &Path) -> io::Result<()> {
        let expected = self.clone();
        read_within_ceiling(record, move |path| {
            if !expected.owns_record(path)? {
                return Err(changed());
            }
            Ok(())
        })
        .await
    }
}

/// One registration and its current mount. Only a verified repository move may
/// change the path without changing the registered repository.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegisteredWorktree {
    /// The mount's resolved common folder.
    pub(crate) common: PathBuf,
    /// The linked checkout recorded by the service.
    pub(crate) registration: TreeRegistration,
}

impl RegisteredWorktree {
    /// Repairs only the identified checkout. A move in the file manager leaves
    /// Git's backlink at the old location. A Git move already rewrote both links.
    /// Fails if the old path is in use or the new checkout cannot be verified.
    pub(crate) async fn follow(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        old: &Path,
        new: &Path,
        held: Option<&HeldDirectory>,
        publication: Option<super::publication::Publication<'_>>,
    ) -> io::Result<TreeRegistration> {
        let repaired = super::links::Transfer {
            old: old.into(),
            tree: new.into(),
            common: self.common.clone(),
            owner: self.clone(),
            lock: None,
        }
        .relink(git, place, publication)
        .await?;
        let current = read_registration(git, place, new, RegistrationRead::Register)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(changed)?;
        if crate::wsl::entry_kind(git, place, old).await?.is_some() {
            return Err(changed());
        }
        if !self
            .registration
            .matches_after_repair(&current, repaired.as_ref())
        {
            // Git itself can rewrite both links. The original directory must
            // still be held at the new location after both were checked.
            if !self.registration.same_moved_tree(&current) {
                return Err(changed());
            }
            match held.ok_or_else(changed)?.location().await {
                HeldFolderPlace::Standing(path)
                    if crate::trust_envelope::same_location(place, &path, new) => {}
                HeldFolderPlace::Unreadable(error) => return Err(error),
                HeldFolderPlace::Standing(_) | HeldFolderPlace::Removed => return Err(changed()),
            }
        }
        Ok(current)
    }

    /// Checks the record against the stored mount, without resolving a new link at the
    /// mount's old name. Fails when the current name or its file facts differ.
    pub(crate) async fn require_record(&self, record: &Path) -> io::Result<()> {
        let expected = self.registration.record_path(&self.common)?;
        if !record.is_absolute() || !components_equal(&resolve_real_path(record).await?, &expected)
        {
            return Err(changed());
        }
        self.registration.require_record(record).await
    }
}

/// Reads used for comparison never grant a new registration.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistrationRead {
    /// Compare with the stored value.
    Check,
    /// Hold the new record through any ambiguous time interval before storing its value.
    Register,
}

/// Reads a linked checkout's registration on its own machine. Returns none when Git
/// finds no linked checkout. Fails on a changed or unreadable link or a Git failure.
pub(crate) async fn read_registration(
    git: &GitRunner,
    place: Option<&Place>,
    tree: &Path,
    purpose: RegistrationRead,
) -> Result<Option<TreeRegistration>, LinkedTreeRecordError> {
    if let Some(distribution) = distribution_place(place) {
        return copies::request(git, distribution, Task::Registration(tree.into(), purpose))
            .await
            .map_err(LinkedTreeRecordError::Resolve);
    }
    let Some(record) = read_linked_tree_record(git, place, tree).await? else {
        return Ok(None);
    };
    let registration = read_linked_registration(tree, &record, purpose)
        .await
        .map_err(LinkedTreeRecordError::Resolve)?;
    if purpose == RegistrationRead::Register {
        // Git verifies the commondir target. Bracket that read with the file facts
        // that will be stored so a relink during the first read cannot become ours.
        if read_linked_tree_record(git, place, tree).await? != Some(record.clone()) {
            return Err(LinkedTreeRecordError::Resolve(changed()));
        }
        registration
            .require_record(&record)
            .await
            .map_err(LinkedTreeRecordError::Resolve)?;
    }
    Ok(Some(registration))
}

async fn read_linked_registration(
    tree: &Path,
    record: &Path,
    purpose: RegistrationRead,
) -> io::Result<TreeRegistration> {
    let common = common_folder_of_record(record).ok_or_else(changed)?;
    let (registration, handles) = sample_pair(tree, record, purpose).await?;
    if own_worktree_record(&tree.join(GIT_ENTRY_NAME), common).await?
        != Some(resolve_real_path(record).await?)
    {
        return Err(changed());
    }
    registration.require_record(record).await?;
    let checked = registration.clone();
    read_within_ceiling(tree, move |path| checked.require_checkout(path)).await?;
    drop(handles);
    Ok(registration)
}

/// Samples two files without treating a pointer's target as authority. The
/// caller verifies the links against their original or current coordinates.
pub(super) async fn sample_pair(
    tree: &Path,
    record: &Path,
    purpose: RegistrationRead,
) -> io::Result<(TreeRegistration, impl Send)> {
    let git_id = record
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(changed)?
        .to_owned();
    let path = record.to_path_buf();
    let (registration, handle) = read_within_ceiling(tree, move |tree| {
        let checkout = DirectoryIdentity::read(tree)?;
        let (pointer, file) = open_link(tree, GIT_ENTRY_NAME)?.ok_or_else(changed)?;
        let (record, handle) = Record::read(&path)?;
        let anchor = if record.repository.is_ambiguous() {
            open_link(
                common_folder_of_record(&path).ok_or_else(changed)?,
                REPOSITORY_CONFIG,
            )?
        } else {
            None
        };
        Ok((
            TreeRegistration {
                git_id,
                checkout,
                pointer: checkout.is_ambiguous().then(|| Box::new(file)),
                record: Box::new(record),
                repository_config: anchor.as_ref().map(|(_, facts)| Box::new(*facts)),
            },
            (handle, pointer, anchor),
        ))
    })
    .await?;
    if purpose == RegistrationRead::Register {
        wait_for_distinct_time(&registration).await?;
    }
    Ok((registration, handle))
}

// A filesystem without birth times can immediately reuse an inode. Keep the
// commondir handle open until its status time cannot be reused on a fresh add.
// Do this only for a new registration, never for status or a cleanup pass.
async fn wait_for_distinct_time(registration: &TreeRegistration) -> io::Result<()> {
    let record = &registration.record;
    if !registration.checkout.is_ambiguous()
        && !record.folder.is_ambiguous()
        && !record.repository.is_ambiguous()
    {
        return Ok(());
    }
    let latest = registration
        .pointer
        .iter()
        .chain(registration.repository_config.iter())
        .fold(record.commondir.changed, |latest, file| {
            latest.max(file.changed)
        });
    wait_for_file_time(latest).await
}

/// On a disk without directory generations, an ordinary Git checkout can use
/// its config file as secondary evidence for a read. Keep the handle through
/// the timestamp interval when first recording it. A missing anchor gives no
/// proof for a capture. A later config edit invalidates the observation.
pub(crate) async fn observe_config(
    common: &Path,
    purpose: RegistrationRead,
) -> io::Result<Option<FileFacts>> {
    let Some((handle, facts)) =
        read_within_ceiling(common, |folder| open_link(folder, REPOSITORY_CONFIG)).await?
    else {
        return Ok(None);
    };
    if purpose == RegistrationRead::Register {
        wait_for_file_time(facts.changed).await?;
    }
    drop(handle);
    Ok(Some(facts))
}

async fn wait_for_file_time(latest: i128) -> io::Result<()> {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let now = i128::try_from(since_epoch.as_nanos()).map_err(io::Error::other)?;
    let elapsed = now.checked_sub(latest).ok_or_else(changed)?;
    let elapsed = u64::try_from(elapsed).map_err(io::Error::other)?;
    if let Some(wait) = COARSEST_TIME_PRECISION.checked_sub(Duration::from_nanos(elapsed)) {
        tokio::time::sleep(wait).await;
    }
    Ok(())
}
