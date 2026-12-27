//! What opening a regular file through no link found: the file open for reading, or what stood at
//! the path instead, and the check that keeps the path under its folder.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

#[cfg(unix)]
use crate::flush_open_file as flush_selected_file;
#[cfg(unix)]
use crate::posix::file_system::{open_held_file, open_selected_child};
#[cfg(unix)]
use crate::posix::private_folder::{
    log_needs_protection, open_log_child, protect_log, verify_private_file, verify_record_access,
};
#[cfg(target_os = "windows")]
use crate::windows::disk::flush_selected_file;
#[cfg(target_os = "windows")]
use crate::windows::file_system::children::{open_held_file, open_log_child};
#[cfg(target_os = "windows")]
use crate::windows::file_system::open_selected_child;
#[cfg(target_os = "windows")]
use crate::windows::folder_security::FolderSecurity;
#[cfg(target_os = "windows")]
use crate::windows::private_folder::verify_record_access;
use crate::{DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder};

/// Access to a single log entry relative to its retained directory.
#[derive(Clone, Copy)]
pub(crate) enum LogAccess {
    /// Create a private file exclusively, open for reading and writing.
    Create,
    /// Read and explicitly truncate an existing file without changing it on open.
    ReadWrite,
    /// Every write goes to the current end, even after a concurrent cut.
    Append,
}

/// How to create a replacement file before making it visible.
#[derive(Clone, Copy, Debug)]
pub enum ReplacementMode {
    /// Restore the recorded permission bits exactly.
    Exact(u32),
    /// Create with these permissions subject to the process umask.
    Create(u32),
    /// As for [`Self::Create`], excluding cleanup of the live stage until
    /// publication or discard in a directory swept for interrupted writes.
    CreateSwept(u32),
}

/// What a no-follow open of a path for reading found.
#[derive(Debug)]
pub enum RegularFileOpen {
    /// A regular file, open for reading.
    Opened(File),
    /// A link, which was not followed.
    Link,
    /// A pipe, a socket, a device or a folder.
    SpecialFile,
    /// Nothing, or a folder on its way that is no folder.
    Gone,
}

/// Whether a filesystem call found no entry at the path because a component was missing
/// or a parent was not a directory. Invalid names and access errors remain distinct.
pub fn is_path_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

impl DirectoryIdentity {
    /// Open a private file in this exact directory and return the facts checked
    /// on the handle. Only an absent child returns `None`. Refuse a changed
    /// directory, a link, a second name or a special file.
    pub fn open_isolated_file(
        &self,
        folder: &Path,
        name: &Path,
    ) -> io::Result<Option<(File, FileFacts)>> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        if self.is_ambiguous() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let opened = open_selected_child(folder, name, |parent| {
            if crate::open_file_identity(parent)? != self.identity || Self::read(folder)? != *self {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        })?;
        let child = regular_file(opened, || io::ErrorKind::InvalidData.into())?;
        isolated_file(child, || io::ErrorKind::InvalidData.into())
    }
}

impl HeldFolder {
    /// Open a log under a directory held by [`Self::open_stored`] without truncating it.
    /// A writer may create a private file or tighten an exposed log through its
    /// selected handle. With creation off, never change permissions. Refuse
    /// links, unsafe access or a changed entry.
    /// Only a missing log with creation off returns `None`.
    pub fn open_log_file(
        &self,
        folder: &Path,
        name: &Path,
        create: bool,
    ) -> io::Result<Option<File>> {
        verify_record_access(&self.folder)?;
        let selected = self.open_isolated_file(folder, name)?;
        let access = match &selected {
            Some((file, _)) => {
                verify_record_access(file)?;
                LogAccess::ReadWrite
            }
            None if create => LogAccess::Create,
            None => return Ok(None),
        };
        let file = open_log_child(&self.folder, name, access)?;
        if let Some((_, facts)) = &selected {
            if crate::open_file_identity(&file)? != facts.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            #[cfg(unix)]
            if create && log_needs_protection(&self.folder, &file)? {
                self.verify_record_target(folder, name, Some(&file))?;
                protect_log(&file)?;
            }
        } else {
            #[cfg(unix)]
            verify_private_file(&file)?;
            #[cfg(target_os = "windows")]
            FolderSecurity::check_private_file(&file)?;
        }
        self.verify_log_file(folder, name, &file)?;
        Ok(Some(file))
    }

    /// Open an independent append-only writer to the same log as `original`.
    /// Fail if the directory or file changed or access is unsafe.
    pub fn open_log_append(&self, folder: &Path, name: &Path, original: &File) -> io::Result<File> {
        self.verify_log_file(folder, name, original)?;
        let writer = open_log_child(&self.folder, name, LogAccess::Append)?;
        if crate::open_file_identity(&writer)? != crate::open_file_identity(original)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.verify_log_file(folder, name, &writer)?;
        Ok(writer)
    }

    /// Recheck a held log before writing or rolling back. Refuse a displaced
    /// directory, another link, an unsafe owner or grant, or a changed file.
    pub fn verify_log_file(&self, folder: &Path, name: &Path, file: &File) -> io::Result<()> {
        self.verify_record_target(folder, name, Some(file))?;
        #[cfg(unix)]
        if log_needs_protection(&self.folder, file)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Confirm ownership of the destination folder and any selected record.
    /// Refuse changes of identity, extra links or another account's write access.
    pub fn verify_record_target(
        &self,
        folder: &Path,
        name: &Path,
        file: Option<&File>,
    ) -> io::Result<()> {
        if let Some(file) = file {
            let (current, facts) = self
                .open_isolated_file(folder, name)?
                .ok_or(io::ErrorKind::NotFound)?;
            if crate::open_file_identity(file)? != facts.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            verify_record_access(&current)?;
        }
        verify_record_access(&self.folder)?;
        self.require_named_entry(folder)
    }

    /// Open one regular file through this selected parent. Only an absent child returns
    /// `None`. A displaced parent, link, shared file or special entry fails the read.
    pub fn open_isolated_file(
        &self,
        folder: &Path,
        name: &Path,
    ) -> io::Result<Option<(File, FileFacts)>> {
        isolated_file(self.open_regular_file(folder, name)?, || {
            io::ErrorKind::InvalidData.into()
        })
    }

    /// Flush one listed regular file by handle. Refuse a second name, a
    /// replacement or a displaced directory and propagate any flush error.
    pub fn flush_regular_file(
        &self,
        folder: &Path,
        name: &Path,
        expected: EntryIdentity,
    ) -> io::Result<()> {
        let (file, facts) = self
            .open_isolated_file(folder, name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.identity != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        flush_selected_file(&file)?;
        if crate::file_facts_of(&file)?.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.require_named_entry(folder)?;
        crate::entry_identity::require_named_entry(&folder.join(name), &file)
    }

    /// Open a regular file through this retained root, including nested folders.
    /// Refuse links, special files, missing entries and paths outside the root.
    pub fn open_regular_beneath(&self, relative: &Path) -> io::Result<(File, FileFacts)> {
        check_stays_beneath(relative)?;
        let opened = open_held_file(&self.folder, relative)?;
        regular_file(opened, || io::ErrorKind::InvalidData.into())?
            .ok_or(io::ErrorKind::NotFound.into())
    }

    /// Open a regular child on this folder's mount without following links.
    /// Allow several names for files in a user tree. A missing child returns
    /// none. A displaced parent, link or special entry fails the read.
    pub fn open_regular_file(
        &self,
        folder: &Path,
        name: &Path,
    ) -> io::Result<Option<(File, FileFacts)>> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        let opened = open_selected_child(folder, name, |parent| {
            crate::regular_write::verify_parent(Some(self), folder, parent)
        })?;
        let child = regular_file(opened, || io::ErrorKind::InvalidData.into())?;
        self.require_named_entry(folder)?;
        if let Some((file, _)) = &child {
            crate::entry_identity::require_named_entry(&folder.join(name), file)?;
        }
        Ok(child)
    }
}

/// Requires an isolated service file to be absent or a regular file with no other names.
/// Fails if a link, shared file, special entry or unreadable file occupies the path.
pub fn check_isolated_file(folder: &Path, relative: &Path) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the isolated service entry {} is not a private regular file",
                folder.join(relative).display()
            ),
        )
    };
    let child = regular_file(crate::open_regular_file(folder, relative)?, invalid)?;
    isolated_file(child, invalid).map(drop)
}

fn isolated_file(
    child: Option<(File, FileFacts)>,
    invalid: impl FnOnce() -> io::Error,
) -> io::Result<Option<(File, FileFacts)>> {
    if child
        .as_ref()
        .is_some_and(|(_, facts)| facts.link_count != 1)
    {
        return Err(invalid());
    }
    Ok(child)
}

fn regular_file(
    opened: RegularFileOpen,
    invalid: impl FnOnce() -> io::Error,
) -> io::Result<Option<(File, FileFacts)>> {
    match opened {
        RegularFileOpen::Gone => Ok(None),
        RegularFileOpen::Opened(file) => {
            let facts = crate::file_facts_of(&file)?;
            Ok(Some((file, facts)))
        }
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(invalid()),
    }
}

/// Refuses with `InvalidInput` a `relative` that could leave the folder it is opened under: an
/// absolute one, one naming a drive, or one holding a `..`.
pub(crate) fn check_stays_beneath(relative: &Path) -> io::Result<()> {
    let leaves = relative.components().any(|component| {
        matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    });
    if leaves {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} leaves the folder it is opened under",
                relative.display()
            ),
        ));
    }
    Ok(())
}
