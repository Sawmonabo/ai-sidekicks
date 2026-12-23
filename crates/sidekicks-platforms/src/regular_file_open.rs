//! What opening a regular file through no link found: the file open for reading, or what stood at
//! the path instead, and the check that keeps the path under its folder.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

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

/// Requires an isolated service file to be absent or a regular file with no other names.
/// Fails if a link, shared file, special entry or unreadable file occupies the path.
pub fn check_isolated_file(folder: &Path, relative: &Path) -> io::Result<()> {
    match crate::open_regular_file(folder, relative)? {
        RegularFileOpen::Gone => Ok(()),
        RegularFileOpen::Opened(file) if crate::file_facts_of(&file)?.link_count == 1 => Ok(()),
        RegularFileOpen::Opened(_) | RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the isolated service entry {} is not a private regular file",
                    folder.join(relative).display()
                ),
            ))
        }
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
