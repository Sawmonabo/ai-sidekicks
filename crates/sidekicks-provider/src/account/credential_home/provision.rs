//! Publish the configuration and the separate credential directory only after
//! each identity is durable. An interrupted store repair keeps its configuration.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, check_mount_path, create_new_private_folder, flush_folder,
    real_path, rename_without_replacing,
};

use super::has_folder;

/// An empty directory made exclusively for this setup. Derive its temporary
/// name from a number so a stored mark can never supply path components.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedFolder {
    pub(super) parent: DirectoryIdentity,
    pub(super) entry: DirectoryIdentity,
    suffix: u64,
}

impl StagedFolder {
    /// The directory itself, unchanged when it acquires its final name.
    pub fn identity(self) -> DirectoryIdentity {
        self.entry
    }

    /// Both names require enough information to distinguish a replacement.
    pub(crate) fn is_ambiguous(self) -> bool {
        self.parent.is_ambiguous() || self.entry.is_ambiguous()
    }

    /// Create an empty private sibling and pin its entry through the move.
    pub(super) fn create(target: &Path) -> io::Result<(Self, HeldFolder)> {
        let parent = parent_of(target)?;
        if has_folder(target)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let owner = DirectoryIdentity::read(parent)?;
        if owner.is_ambiguous() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let suffix = getrandom::u64().map_err(io::Error::other)?;
        let stage = stage_path(parent, suffix);
        create_new_private_folder(&stage)?;
        let held = HeldFolder::open(&stage)?;
        let entry = DirectoryIdentity::read(&stage)?;
        held.require_named_entry(&stage)?;
        if entry.is_ambiguous() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let staged = Self {
            parent: owner,
            entry,
            suffix,
        };
        flush_folder(parent)?;
        staged.require(&stage, &held)?;
        Ok((staged, held))
    }

    /// Bind an empty profile made in the restore journal to its destination parent.
    /// The journal retains the private name and owns its move and rollback.
    pub fn for_restore(target: &Path, stage: &Path) -> io::Result<Self> {
        let parent = parent_of(target)?;
        let held = HeldFolder::open(stage)?;
        let folder = Self {
            parent: DirectoryIdentity::read(parent)?,
            entry: DirectoryIdentity::read(stage)?,
            suffix: getrandom::u64().map_err(io::Error::other)?,
        };
        folder.check_restore(target, stage)?;
        held.require_named_entry(stage)?;
        Ok(folder)
    }

    /// Require the exact original parent and empty staged entry before publication
    /// or disposal. A competing creator at the final name is never adopted.
    pub fn check_restore(self, target: &Path, stage: &Path) -> io::Result<()> {
        if self.is_ambiguous()
            || DirectoryIdentity::read(parent_of(target)?)? != self.parent
            || DirectoryIdentity::read(stage)? != self.entry
            || fs::read_dir(stage)?.next().transpose()?.is_some()
            || self.locate(target)?.is_some()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Both names being occupied is a conflict. Both missing means an interrupted
    /// preparation left no directory to adopt or remove.
    pub(super) fn locate(&self, target: &Path) -> io::Result<Option<PathBuf>> {
        let parent = parent_of(target)?;
        if !has_folder(parent)? {
            return Ok(None);
        }
        if DirectoryIdentity::read(parent)? != self.parent || self.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stage = stage_path(parent, self.suffix);
        let selected = match (has_folder(&stage)?, has_folder(target)?) {
            (true, false) => stage,
            (false, true) => target.to_owned(),
            (false, false) => return Ok(None),
            (true, true) => return Err(io::ErrorKind::AlreadyExists.into()),
        };
        self.check(&selected)?;
        Ok(Some(selected))
    }

    /// A concurrent creator wins the name. Its directory is never adopted.
    pub(super) fn publish(&self, target: &Path, held: &HeldFolder) -> io::Result<()> {
        let parent = parent_of(target)?;
        let stage = stage_path(parent, self.suffix);
        self.require(&stage, held)?;
        rename_without_replacing(&stage, target)?;
        self.require(target, held)?;
        flush_folder(parent)
    }

    /// Retire only the empty directory made by this interrupted preparation.
    pub(super) fn retire(&self, target: &Path) -> io::Result<()> {
        if let Some(path) = self.locate(target)? {
            let held = HeldFolder::open(&path)?;
            self.require(&path, &held)?;
            fs::remove_dir(&path)?;
            flush_folder(parent_of(target)?)?;
        }
        Ok(())
    }

    fn check(&self, path: &Path) -> io::Result<()> {
        let parent = parent_of(path)?;
        if self.is_ambiguous()
            || DirectoryIdentity::read(path)? != self.entry
            || DirectoryIdentity::read(parent)? != self.parent
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        check_mount_path(&real_path(parent)?, &real_path(path)?)
    }

    fn require(&self, path: &Path, held: &HeldFolder) -> io::Result<()> {
        self.check(path)?;
        held.require_named_entry(path)
    }
}

fn parent_of(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

fn stage_path(parent: &Path, suffix: u64) -> PathBuf {
    parent.join(format!(".account-{suffix:016x}.tmp"))
}
