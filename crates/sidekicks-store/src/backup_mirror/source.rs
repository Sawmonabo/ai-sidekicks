//! A conversation or clone root and its owner, selected when the mirror is listed.
//! The owner must survive every copy and prune. A missing conversation root
//! under that owner is different from losing the owner itself.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_platforms::{
    DirectoryIdentity, FileFacts, HeldFolder, RegularFileOpen, VolumeId, check_mount_path,
    check_no_nested_mounts, create_missing_private_folders, create_new_file,
    create_new_private_folder, entry_identity, file_facts, file_facts_of, file_mode_of,
    flush_folder, is_regular_write_stage, open_regular_file, real_path, remove_tree,
    rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::random_hex::random_hex;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::{
    LevelStop, Leveling, MIRROR_OWNER, MirrorCopySource, MirrorError, MirrorReport,
    UnwrittenGitFolders, copy_file, in_progress_path, is_in_progress_name, is_unchanged_copy,
    level_with_git_folders,
};
use crate::data_folder::check_clone_volume;

mod clones;

// Inside the mirror's reserved interrupted-copy namespace.
const SWAP: &str = "swap-";
const PREVIOUS: &str = "previous";
const NEXT: &str = "next";

#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
    Mirror(&'a Path, &'a dyn Fn() -> io::Result<()>),
    Restore(&'a Path),
}

/// The original mirror selected before reading the previous root listing.
pub struct MirrorFolder {
    path: PathBuf,
    held: HeldFolder,
}

impl MirrorFolder {
    /// The location selected by the backup generation.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fail if the mirror was removed, redirected or replaced during the run.
    pub fn verify(&self) -> io::Result<()> {
        self.held.require_named_entry(&self.path)
    }
}

/// Claims an empty mirror or checks an existing one before any writes. Refuses a linked folder,
/// a mount, or a nonempty folder without the writer's marker.
pub fn prepare_mirror_folder(folder: &Path) -> io::Result<MirrorFolder> {
    create_missing_private_folders(folder)?;
    let held = HeldFolder::open_stored(folder, folder)?;
    let owner = folder.join(MIRROR_OWNER);
    let is_empty = fs::read_dir(folder)?.next().transpose()?.is_none();
    if !is_empty
        && !fs::symlink_metadata(&owner)
            .none_if_missing()?
            .is_some_and(|entry| entry.is_file() && entry.len() == 0)
    {
        return Err(io::Error::other(
            "the folder holds files outside the backup mirror",
        ));
    }
    check_no_nested_mounts(&real_path(folder)?)?;
    held.require_named_entry(folder)?;
    if is_empty {
        fs::File::create_new(owner)?.sync_all()?;
        flush_folder(folder)?;
    }
    held.require_named_entry(folder)?;
    Ok(MirrorFolder {
        path: folder.to_owned(),
        held,
    })
}

/// Only the current run holds this selection. The backup's own list cannot
/// supply a directory identity or authorize reading any other source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirrorDirectory {
    parents: Vec<(PathBuf, DirectoryIdentity)>,
    path: PathBuf,
    original: Option<DirectoryIdentity>,
    contents: Contents,
    registration: Option<Box<Registration>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Registration {
    names: Arc<BTreeSet<UuidTextForm>>,
    fallback: Option<(PathBuf, PathBuf)>,
    restored: OnceLock<Option<MirrorDirectory>>,
}

impl Registration {
    // Bind the restored branch once, on the first missing name. A complete
    // mounted source has no dependency on the state of the restored branch.
    fn restored(&self) -> io::Result<Option<&MirrorDirectory>> {
        let Some((data, path)) = &self.fallback else {
            return Ok(None);
        };
        if let Some(selected) = self.restored.get() {
            return Ok(selected.as_ref());
        }
        let selected = MirrorDirectory::restored_clones(data, path)?;
        Ok(self.restored.get_or_init(|| selected).as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Contents {
    Conversations,
    Clones,
    Volume(VolumeId),
}

impl MirrorDirectory {
    /// Bind every parent under the service data folder. A missing parent
    /// means the account itself is unavailable and its last copy must stay.
    pub fn select(data: &Path, path: &Path) -> io::Result<Option<Self>> {
        Self::bind(data, path, None, Contents::Conversations)
    }

    /// Bind a flat clone store opened through its service or archive storage.
    pub fn clones(data: &Path, path: &Path, held: &HeldFolder) -> io::Result<Self> {
        Self::bind(data, path, Some(held), Contents::Clones)?.ok_or_else(changed)
    }

    /// Select the restored copies beneath service storage. Only an absent
    /// branch is optional. Reject unreadable folders and changed ancestors.
    pub fn restored_clones(data: &Path, path: &Path) -> io::Result<Option<Self>> {
        HeldFolder::open_stored(data, path)
            .none_if_missing()?
            .map(|held| Self::clones(data, path, &held))
            .transpose()
    }

    /// Bind the registered disk and its placement checks through the last file.
    pub fn volume_clones(path: &Path, volume: &VolumeId, held: &HeldFolder) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        Self::bind(parent, path, Some(held), Contents::Volume(volume.clone()))?.ok_or_else(changed)
    }

    fn bind(
        data: &Path,
        path: &Path,
        held: Option<&HeldFolder>,
        contents: Contents,
    ) -> io::Result<Option<Self>> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let relative = parent.strip_prefix(data).map_err(io::Error::other)?;
        if !path
            .strip_prefix(data)
            .map_err(io::Error::other)?
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut folder = data.to_owned();
        let mut parents = vec![(folder.clone(), identify(&folder)?)];
        for part in relative {
            folder.push(part);
            let Some(entry) = identify(&folder).none_if_missing()? else {
                return Ok(None);
            };
            parents.push((folder.clone(), entry));
        }
        let selected = Self {
            parents,
            path: path.to_owned(),
            original: identify(path).none_if_missing()?,
            contents,
            registration: None,
        };
        if let Some(held) = held {
            held.require_identity(path, selected.original.ok_or_else(changed)?)?;
        }
        selected.check_mounts()?;
        Ok(Some(selected))
    }

    /// An account's original configuration must be among the selected parents.
    pub fn require_owner(&self, home: &Path, original: DirectoryIdentity) -> io::Result<()> {
        if self
            .parents
            .iter()
            .any(|(path, identity)| path == home && *identity == original)
        {
            return Ok(());
        }
        Err(changed())
    }

    /// The source used for this selection.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Clone stores contain only direct files, never subtrees or repositories.
    pub fn is_clone_folder(&self) -> bool {
        !matches!(self.contents, Contents::Conversations)
    }

    /// Limit a clone backup to the copied database's names, with a restored
    /// source for missing entries when the original disk is still present.
    #[must_use]
    pub fn registered_clones(
        mut self,
        names: Arc<BTreeSet<UuidTextForm>>,
        fallback: Option<(&Path, &Path)>,
    ) -> Self {
        self.registration = Some(Box::new(Registration {
            names,
            fallback: fallback.map(|(data, path)| (data.to_owned(), path.to_owned())),
            restored: OnceLock::new(),
        }));
        self
    }

    /// Use the registration's names for external backups. Local store and
    /// archive walks list through the selected directory instead.
    pub fn clone_names(
        &self,
    ) -> io::Result<Box<dyn Iterator<Item = io::Result<OsString>> + Send + '_>> {
        self.check()?;
        if let Some(registration) = &self.registration {
            return Ok(Box::new(
                registration
                    .names
                    .iter()
                    .map(|name| Ok(OsString::from(name.text().as_str()))),
            ));
        }
        Ok(Box::new(self.hold_clones()?.entry_names()?.filter(
            |entry| !entry.as_ref().is_ok_and(|name| reserved_clone_name(name)),
        )))
    }

    /// The selected root and every parent must still have the original names.
    pub fn check(&self) -> io::Result<()> {
        for (path, original) in &self.parents {
            if identify(path)? != *original {
                return Err(changed());
            }
        }
        if identify(&self.path).none_if_missing()? != self.original {
            return Err(changed());
        }
        Ok(())
    }

    /// Refuse a mount redirecting a selected folder or any of its files.
    pub fn check_mounts(&self) -> io::Result<()> {
        self.check()?;
        if let Some(registration) = &self.registration
            && let Some(Some(restored)) = registration.restored.get()
        {
            restored.check_mounts()?;
        }
        self.check_parent(&self.path)?;
        if self.original.is_some() {
            check_no_nested_mounts(&real_path(&self.path)?)?;
        }
        Ok(())
    }

    fn storage(&self) -> &Path {
        &self
            .parents
            .first()
            .expect("a selection includes its root")
            .0
    }

    fn hold_clones(&self) -> io::Result<HeldFolder> {
        if !self.is_clone_folder() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The data root itself may be mounted in a guest.
        let held = HeldFolder::open_stored(self.storage(), &self.path)?;
        held.require_identity(&self.path, self.original.ok_or_else(changed)?)?;
        if let Contents::Volume(volume) = &self.contents {
            check_clone_volume(&self.path, volume, &held)?;
        }
        Ok(held)
    }

    fn check_parent(&self, path: &Path) -> io::Result<()> {
        if self.is_clone_folder() {
            return self.hold_clones().map(drop);
        }
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        check_mount_path(&real_path(self.storage())?, &real_path(parent)?)
    }

    /// Keep the selected directory, file and original facts through the transfer.
    /// Only a registered clone missing from both sources may be absent.
    pub fn open(&self, relative: &Path) -> io::Result<Option<(&Self, File, FileFacts)>> {
        self.check()?;
        let (file, facts) = if self.is_clone_folder() {
            if let Some(opened) = self
                .hold_clones()?
                .open_isolated_file(&self.path, relative)?
            {
                opened
            } else {
                let registration = self.registration.as_ref().ok_or_else(changed)?;
                let Some(restored) = registration.restored()? else {
                    return Ok(None);
                };
                restored.check()?;
                let Some((file, facts)) = restored
                    .hold_clones()?
                    .open_isolated_file(restored.path(), relative)?
                else {
                    return Ok(None);
                };
                restored.check_file(relative, &file, facts)?;
                return Ok(Some((restored, file, facts)));
            }
        } else {
            self.check_parent(&self.path.join(relative))?;
            let RegularFileOpen::Opened(file) = open_regular_file(&self.path, relative)? else {
                return Err(changed());
            };
            let facts = file_facts_of(&file)?;
            (file, facts)
        };
        self.check_file(relative, &file, facts)?;
        Ok(Some((self, file, facts)))
    }

    /// Check the file's name and its single link again before publishing any bytes.
    pub fn check_file(&self, relative: &Path, file: &File, facts: FileFacts) -> io::Result<()> {
        self.check_parent(&self.path.join(relative))?;
        let entry = entry_identity(&self.path.join(relative))?;
        if !entry.metadata.is_file()
            || facts.link_count != 1
            || file_facts_of(file)? != facts
            || entry.identity != facts.identity
        {
            return Err(changed());
        }
        self.check()
    }

    // Use the mirror's own interrupted-copy naming and flush policy. Check
    // the selected source even when the prior copy appears unchanged.
    pub(super) fn copy(
        &self,
        source: &Path,
        copy: &Path,
        previous: Option<&std::fs::Metadata>,
        precision: Duration,
    ) -> io::Result<bool> {
        let relative = source.strip_prefix(&self.path).map_err(io::Error::other)?;
        let (_, file, facts) = self.open(relative)?.ok_or_else(changed)?;
        let metadata = file.metadata()?;
        if previous.is_some_and(|prior| is_unchanged_copy(prior, &metadata, precision)) {
            self.check_file(relative, &file, facts)?;
            return Ok(false);
        }
        let modified = metadata.modified()?;
        copy_file(
            source,
            copy,
            modified,
            |_, stage| {
                let mut staged = create_new_file(stage, file_mode_of(&file)? & 0o777)?;
                let written = io::copy(&mut (&file).take(facts.size), &mut staged)?;
                if written != facts.size {
                    return Err(changed());
                }
                Ok(written)
            },
            || self.check_file(relative, &file, facts),
        )?;
        Ok(true)
    }
}

// A name alone cannot identify a staged entry after an interrupted rename.
enum CopyEntry {
    Directory(HeldFolder),
    File(File, FileFacts),
}

impl CopyEntry {
    fn open(path: &Path) -> io::Result<Self> {
        let entry = entry_identity(path)?;
        let opened = if entry.is_folder {
            Self::Directory(HeldFolder::open(path)?)
        } else {
            let parent = path.parent().ok_or(io::ErrorKind::InvalidData)?;
            let name = path.file_name().ok_or(io::ErrorKind::InvalidData)?;
            let RegularFileOpen::Opened(file) = open_regular_file(parent, Path::new(name))? else {
                return Err(changed());
            };
            let facts = file_facts_of(&file)?;
            Self::File(file, facts)
        };
        opened.require(path)?;
        if entry_identity(path)?.identity != entry.identity {
            return Err(changed());
        }
        Ok(opened)
    }

    fn require(&self, path: &Path) -> io::Result<()> {
        match self {
            Self::Directory(held) => held.require_named_entry(path),
            Self::File(file, original) => {
                let entry = entry_identity(path)?;
                let current = file_facts_of(file)?;
                if !entry.metadata.is_file()
                    || entry.identity != original.identity
                    || current.identity != original.identity
                    || current.link_count != 1
                    || current.size != original.size
                    || current.modified != original.modified
                {
                    return Err(changed());
                }
                Ok(())
            }
        }
    }
}

struct SwapFolders {
    parent: HeldFolder,
    stage: HeldFolder,
    holding: HeldFolder,
}

/// An ancestor of the clone store cannot turn into a Git repository and
/// bypass selection of its children.
#[derive(PartialEq, Eq)]
pub(super) enum CloneBranch {
    Parent,
    Folder,
    Other,
}

impl SwapFolders {
    fn open(stage: &Path, parent: HeldFolder) -> io::Result<Self> {
        let stage_folder = HeldFolder::open(stage)?;
        stage_folder.require_named_entry(stage)?;
        let held = Self {
            parent,
            stage: stage_folder,
            holding: HeldFolder::open(&stage.join(PREVIOUS))?,
        };
        held.require(stage)?;
        Ok(held)
    }

    fn require(&self, stage: &Path) -> io::Result<()> {
        let parent = stage.parent().ok_or(io::ErrorKind::InvalidData)?;
        self.parent.require_named_entry(parent)?;
        self.stage.require_named_entry(stage)?;
        self.holding.require_named_entry(&stage.join(PREVIOUS))
    }
}

impl Leveling<'_> {
    pub(super) fn check_source(&self) -> Result<(), LevelStop> {
        self.check_away()?;
        if let Some(directory) = self.selection {
            directory
                .check_mounts()
                .map_err(|error| self.failed(directory.path(), error))?;
        }
        Ok(())
    }

    // Fails with `Away` when the folder the copy is taken from, other than the root's place, is
    // gone or its stat fails, as a drive pulled mid-read answers before its mount goes.
    pub(super) fn check_away(&self) -> Result<(), LevelStop> {
        if self
            .away_folder
            .is_some_and(|folder| fs::symlink_metadata(folder).is_err())
        {
            return Err(LevelStop::Away);
        }
        if let Some(directory) = self.selection {
            directory.check().map_err(|source| MirrorError::Io {
                path: directory.path().to_owned(),
                source,
            })?;
        }
        Ok(())
    }

    pub(super) fn allows_git(&self) -> bool {
        self.selection.is_none()
            || self.away_folder.is_some()
                && !self.selection.is_some_and(MirrorDirectory::is_clone_folder)
    }

    // Match the reserved ASCII names on case-insensitive volumes too.
    pub(super) fn clone_branch(&self, relative: &Path) -> CloneBranch {
        let Some(clones) = self.session_clones else {
            return CloneBranch::Other;
        };
        let mut parts = relative.iter();
        let Some(session) = parts.next() else {
            return CloneBranch::Parent;
        };
        if session
            .to_str()
            .is_none_or(|name| SessionId::new(name).is_err())
        {
            return CloneBranch::Other;
        }
        for name in clones {
            let Some(part) = parts.next() else {
                return CloneBranch::Parent;
            };
            if !name.eq_ignore_ascii_case(part) {
                return CloneBranch::Other;
            }
        }
        if parts.next().is_none() {
            CloneBranch::Folder
        } else {
            CloneBranch::Other
        }
    }

    /// Build the replacement before moving the old copy aside. A failed
    /// publication puts the original back, preserving it across interruption.
    pub(super) fn replace_kind(&mut self, source: &Path, copy: &Path) -> Result<(), LevelStop> {
        let name = random_hex(16).map_err(|error| self.failed(copy, io::Error::other(error)))?;
        let stage = in_progress_path(&copy.with_file_name(format!("{SWAP}{name}")));
        let next = stage.join(NEXT);
        let holding = stage.join(PREVIOUS);
        let previous = holding.join(copy.file_name().expect("a nested copy is named"));
        let parent = copy.parent().expect("a nested copy has a parent");
        let held = HeldFolder::open(parent).map_err(|error| self.failed(parent, error))?;
        let selected = entry_identity(source).map_err(|error| self.failed(source, error))?;
        let original = CopyEntry::open(copy).map_err(|error| self.failed(copy, error))?;
        create_new_private_folder(&stage).map_err(|error| self.failed(&stage, error))?;
        create_new_private_folder(&holding).map_err(|error| self.failed(&holding, error))?;
        let folders =
            SwapFolders::open(&stage, held).map_err(|error| self.failed(&stage, error))?;
        self.copy_changed(source, &next)?;
        let staged = CopyEntry::open(&next).map_err(|error| self.failed(&next, error))?;
        self.check_stop()?;
        self.check_away()?;
        let selected_owner = self
            .selection
            .expect("only selected directories change kind");
        let publish = || {
            flush_folder(&stage)?;
            flush_folder(parent)?;
            selected_owner.check_mounts()?;
            folders.require(&stage)?;
            original.require(copy)?;
            staged.require(&next)?;
            if entry_identity(source)?.identity != selected.identity
                || matches!(staged, CopyEntry::Directory(_)) != selected.is_folder
            {
                return Err(changed());
            }
            rename_without_replacing(copy, &previous)?;
            let publish = || {
                flush_folder(&holding)?;
                flush_folder(parent)?;
                selected_owner.check_mounts()?;
                folders.require(&stage)?;
                original.require(&previous)?;
                if entry_identity(source)?.identity != selected.identity {
                    return Err(changed());
                }
                staged.require(&next)?;
                rename_without_replacing(&next, copy)
            };
            if let Err(error) = publish() {
                let undo = folders.require(&stage).and_then(|()| {
                    original.require(&previous)?;
                    rename_without_replacing(&previous, copy)
                });
                let failures = undo.err().into_iter().collect();
                return Err(
                    CleanupFailures::new(error, failures, "a mirror replacement").into_io_error(),
                );
            }
            staged.require(copy)?;
            flush_folder(parent)?;
            folders.require(&stage)?;
            staged.require(copy)?;
            original.require(&previous)?;
            // Windows completes removal of these nested names after the last handle closes.
            drop((original, folders));
            remove_tree(&stage)
        };
        publish().map_err(|error| self.failed(copy, error))?;
        self.report.removed_entries += 1;
        Ok(())
    }
}

/// Verify every archive entry before interpreting any interrupted replacement.
/// A restore flushes copied directories from their leaves upward.
pub(super) fn check_mirror_tree(
    root: &Path,
    flush: bool,
    stop: &CancellationToken,
) -> Result<Vec<Interrupted>, MirrorError> {
    let mut stages = Vec::new();
    let failed = |source| MirrorError::Io {
        path: root.to_owned(),
        source,
    };
    if fs::symlink_metadata(root)
        .none_if_missing()
        .map_err(failed)?
        .is_none()
    {
        return Ok(Vec::new());
    }
    for item in WalkDir::new(root)
        .follow_root_links(false)
        .contents_first(flush)
    {
        if stop.is_cancelled() {
            return Err(MirrorError::Stopped);
        }
        let item = item.map_err(|error| failed(error.into()))?;
        let path = item.path();
        if item.file_type().is_dir() {
            if flush {
                flush_folder(path).map_err(failed)?;
            } else if !entry_identity(path).map_err(failed)?.is_folder {
                return Err(failed(io::Error::other("a mirror directory is a link")));
            } else if Interrupted::is_stage(path) {
                stages.push(path.to_owned());
            }
        } else if !item.file_type().is_file() || file_facts(path).map_err(failed)?.link_count != 1 {
            return Err(failed(io::Error::other(
                "a mirror entry is linked or is a special file",
            )));
        }
    }
    Interrupted::read(stages, stop)
}

/// An interrupted replacement in a checked mirror. The name is the old entry's
/// own single component, so even a moved backup cannot name an outside path.
pub(super) struct Interrupted {
    target: PathBuf,
    previous: PathBuf,
    entry: CopyEntry,
    folders: SwapFolders,
}

impl Interrupted {
    fn is_stage(path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            is_in_progress_name(name)
                && name.to_str().is_some_and(|text| {
                    text.strip_prefix(super::COPY_IN_PROGRESS_PREFIX)
                        .and_then(|text| text.strip_prefix(SWAP))
                        .and_then(|text| text.strip_suffix(super::COPY_IN_PROGRESS_SUFFIX))
                        .is_some_and(|id| {
                            id.len() == 32
                                && id
                                    .bytes()
                                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                        })
                })
        })
    }

    fn read(stages: Vec<PathBuf>, stop: &CancellationToken) -> Result<Vec<Self>, MirrorError> {
        let mut targets = HashSet::new();
        let mut pending = Vec::new();
        for stage in stages {
            if stop.is_cancelled() {
                return Err(MirrorError::Stopped);
            }
            let failed = |source| MirrorError::Io {
                path: stage.clone(),
                source,
            };
            if let Some(parked) = Self::parked(&stage).map_err(failed)? {
                if !targets.insert(parked.target.clone()) {
                    return Err(failed(changed()));
                }
                pending.push(parked);
            }
        }
        Ok(pending)
    }

    fn parked(stage: &Path) -> io::Result<Option<Self>> {
        let parent = stage.parent().ok_or(io::ErrorKind::InvalidData)?;
        if entry_identity(&stage.join(PREVIOUS))
            .none_if_missing()?
            .is_none()
        {
            return Ok(None);
        }
        let folders = SwapFolders::open(stage, HeldFolder::open(parent)?)?;
        let mut entries = fs::read_dir(stage.join(PREVIOUS))?;
        let Some(previous) = entries.next().transpose()? else {
            return Ok(None);
        };
        if entries.next().transpose()?.is_some() || is_in_progress_name(&previous.file_name()) {
            return Err(changed());
        }
        let target = parent.join(previous.file_name());
        if entry_identity(&target).none_if_missing()?.is_some() {
            // If both candidates still exist, a third entry won the name.
            if entry_identity(&stage.join(NEXT))
                .none_if_missing()?
                .is_some()
            {
                return Err(changed());
            }
            return Ok(None);
        }
        let previous = previous.path();
        Ok(Some(Self {
            target,
            entry: CopyEntry::open(&previous)?,
            previous,
            folders,
        }))
    }

    fn check(&self) -> io::Result<&Path> {
        let parent = self.target.parent().ok_or(io::ErrorKind::InvalidData)?;
        let stage = self
            .previous
            .parent()
            .and_then(Path::parent)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.folders.require(stage)?;
        self.entry.require(&self.previous)?;
        if entry_identity(&self.target).none_if_missing()?.is_some() {
            return Err(changed());
        }
        Ok(parent)
    }

    fn failed(&self, source: io::Error) -> MirrorError {
        MirrorError::Io {
            path: self.target.clone(),
            source,
        }
    }

    /// Put back the original before a new run decides what to refresh or prune.
    pub(super) fn recover(&self, stop: &CancellationToken) -> Result<(), MirrorError> {
        if stop.is_cancelled() {
            return Err(MirrorError::Stopped);
        }
        let parent = self.check().map_err(|error| self.failed(error))?;
        rename_without_replacing(&self.previous, &self.target)
            .and_then(|()| self.entry.require(&self.target))
            .and_then(|()| flush_folder(parent))
            .map_err(|error| self.failed(error))
    }

    /// A restore reads the old copy in place and never repairs the archive.
    pub(super) fn restore(
        &self,
        source: &Path,
        copy: &Path,
        precision: Duration,
        stop: &CancellationToken,
        report: &mut MirrorReport,
    ) -> Result<(), MirrorError> {
        self.check().map_err(|error| self.failed(error))?;
        let relative = self
            .target
            .strip_prefix(source)
            .map_err(|error| self.failed(io::Error::other(error)))?;
        let destination = copy.join(relative);
        if entry_identity(&destination)
            .none_if_missing()
            .map_err(|error| self.failed(error))?
            .is_some()
        {
            return Err(self.failed(changed()));
        }
        level_with_git_folders(
            &self.previous,
            Destination::Restore(&destination),
            precision,
            &UnwrittenGitFolders,
            &MirrorCopySource::Place,
            stop,
            report,
        )?;
        self.check().map_err(|error| self.failed(error))?;
        Ok(())
    }
}

fn reserved_clone_name(name: &OsStr) -> bool {
    is_in_progress_name(name) || name.to_str().is_some_and(is_regular_write_stage)
}

fn identify(path: &Path) -> io::Result<DirectoryIdentity> {
    let entry = DirectoryIdentity::read(path)?;
    if entry.is_ambiguous() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(entry)
}

fn changed() -> io::Error {
    io::Error::other("the selected folder or one of its files changed during backup")
}
