//! What opening a regular file through no link found: the file open for reading, or what stood at
//! the path instead, and the check that keeps the path under its folder.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

#[cfg(unix)]
use crate::posix::file_system::open_selected_child;
#[cfg(target_os = "windows")]
use crate::windows::file_system::open_selected_child;
use crate::{DirectoryIdentity, FileFacts, HeldFolder};

/// How to set permissions on a replacement file before making it visible.
#[derive(Clone, Copy, Debug)]
pub enum ReplacementMode {
    /// Restore the recorded permission bits exactly.
    Exact(u32),
    /// Create with these permissions subject to the process umask.
    Create(u32),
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
        isolated_file(opened, || io::ErrorKind::InvalidData.into())
    }
}

impl HeldFolder {
    /// Open one regular file through this selected parent. Only an absent child returns
    /// `None`. A displaced parent, link, shared file or special entry fails the read.
    pub fn open_isolated_file(
        &self,
        folder: &Path,
        name: &Path,
    ) -> io::Result<Option<(File, FileFacts)>> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        let opened = open_selected_child(folder, name, |parent| {
            crate::regular_write::verify_parent(Some(self), folder, parent)
        })?;
        let child = isolated_file(opened, || io::ErrorKind::InvalidData.into())?;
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
    isolated_file(crate::open_regular_file(folder, relative)?, || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the isolated service entry {} is not a private regular file",
                folder.join(relative).display()
            ),
        )
    })
    .map(drop)
}

fn isolated_file(
    opened: RegularFileOpen,
    invalid: impl FnOnce() -> io::Error,
) -> io::Result<Option<(File, FileFacts)>> {
    match opened {
        RegularFileOpen::Gone => Ok(None),
        RegularFileOpen::Opened(file) => {
            let facts = crate::file_facts_of(&file)?;
            if facts.link_count != 1 {
                return Err(invalid());
            }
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
