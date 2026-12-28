//! Identify both the selected entry and the bytes being moved or discarded.
//! A name alone proves neither after an interruption.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, file_facts_of, flush_folder,
    rename_without_replacing,
};

use super::ensure_contained;

/// Keep an open handle while checking either side of an exclusive directory rename.
pub(super) fn move_folder(from: &Path, to: &Path, identity: DirectoryIdentity) -> io::Result<()> {
    ensure_contained(to)?;
    let held = select(from, identity)?;
    rename_without_replacing(from, to)?;
    held.require_identity(to, identity)?;
    flush_folder(from.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    flush_folder(to.parent().ok_or(io::ErrorKind::InvalidInput)?)
}

/// Refuse a reused name or a directory whose generation cannot be verified.
pub(super) fn select(path: &Path, identity: DirectoryIdentity) -> io::Result<HeldFolder> {
    ensure_contained(path)?;
    if identity.is_ambiguous() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let held = HeldFolder::open(path)?;
    held.require_identity(path, identity)?;
    Ok(held)
}

/// A rename keeps the entry identity but changes its metadata. Check the full
/// content even if size and modification time stayed the same.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Version {
    identity: EntryIdentity,
    digest: [u8; 32],
}

impl Version {
    /// Pair the planned bytes with the selected, still private staging file.
    pub(super) fn planned(path: &Path, digest: [u8; 32]) -> io::Result<Self> {
        let version = Self::at(path)?;
        if version.digest != digest {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(version)
    }

    fn read(file: &File) -> io::Result<Self> {
        let before = file_facts_of(file)?;
        let mut hash = blake3::Hasher::new();
        if io::copy(&mut file.take(before.size), &mut hash)? != before.size
            || file_facts_of(file)? != before
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            identity: before.identity,
            digest: *hash.finalize().as_bytes(),
        })
    }

    /// Record the bytes of this single-link regular file on its owning disk.
    pub(super) fn at(path: &Path) -> io::Result<Self> {
        Self::read(&Selected::open(path)?.file)
    }

    fn require(&self, file: &File) -> io::Result<()> {
        if &Self::read(file)? != self {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Move this version only, without replacing a concurrent creation.
    pub(super) fn move_to(&self, from: &Path, to: &Path) -> io::Result<()> {
        let source = Selected::open(from)?;
        ensure_contained(to)?;
        let parent = to.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let target = HeldFolder::open(parent)?;
        source.folder.move_regular_file_while(
            source.parent,
            source.name,
            &source.file,
            &target,
            to,
            || self.require(&source.file),
        )?;
        flush_folder(source.parent)?;
        flush_folder(parent)
    }

    /// Discard only an unchanged staging file. A previous cleanup may already
    /// have removed it before the journal was forgotten.
    pub(super) fn discard(&self, path: &Path) -> io::Result<()> {
        if !path.try_exists()? {
            return Ok(());
        }
        let source = Selected::open(path)?;
        source.folder.remove_regular_file_while(
            source.parent,
            source.name,
            &source.file,
            || {
                self.require(&source.file)?;
                Ok(true)
            },
        )?;
        Ok(())
    }
}

struct Selected<'a> {
    parent: &'a Path,
    name: &'a Path,
    folder: HeldFolder,
    file: File,
}

impl<'a> Selected<'a> {
    fn open(path: &'a Path) -> io::Result<Self> {
        ensure_contained(path)?;
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let folder = HeldFolder::open(parent)?;
        let (file, _) = folder
            .open_isolated_file(parent, name)?
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(Self {
            parent,
            name,
            folder,
            file,
        })
    }
}
