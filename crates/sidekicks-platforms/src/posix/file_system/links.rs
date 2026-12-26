//! Keep link reads and publication relative to the selected directories.
//! Assign times inside the private stage, before exposing the new name.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use nix::fcntl::{OFlag, readlinkat};
use nix::sys::stat::{UtimensatFlags, utimensat};
use nix::sys::time::TimeSpec;
use nix::unistd::{UnlinkatFlags, symlinkat};

use super::{StagingFolder, rename_exclusive, require_entry, unlink_entry};
use crate::regular_write::staging_name;
use crate::{AtomicWriteError, IdentifiedEntry, open_file_identity};

/// Stage the selected source's own target and publish without replacement.
/// Keep the link handle for the final check at the caller's destination.
pub(crate) fn copy(
    (from, source): (&File, &Path),
    (to, destination): (&File, &Path),
    entry: &IdentifiedEntry,
    preserve_times: bool,
    ready: impl FnOnce() -> io::Result<()>,
) -> io::Result<File> {
    let original = open_link(from, source)?;
    if open_file_identity(&original)? != entry.identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let target = read_target(&original, from, source)?;

    // Setup has no timestamps to install. Publish directly through the
    // selected parent without creating an unclaimed intermediate entry.
    if !preserve_times {
        ready()?;
        symlinkat(Path::new(&target), to, destination)?;
        let link = open_link(to, destination)?;
        if read_target(&link, to, destination)? != target {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return Ok(link);
    }
    let stage = StagingFolder::create(to, staging_name()?)?;
    let name = Path::new("link");
    symlinkat(Path::new(&target), &stage.folder, name)?;
    let link = open_link(&stage.folder, name)?;
    if read_target(&link, &stage.folder, name)? != target {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let publish = || {
        verify(&stage.folder, name, &link)?;
        let times = &entry.metadata;
        utimensat(
            &stage.folder,
            name,
            &TimeSpec::new(times.atime(), times.atime_nsec()),
            &TimeSpec::new(times.mtime(), times.mtime_nsec()),
            UtimensatFlags::NoFollowSymlink,
        )?;
        ready()?;
        require_entry(from, source, &original)?;
        verify(&stage.folder, name, &link)?;
        rename_exclusive(stage.folder.as_raw_fd(), name, to.as_raw_fd(), destination)
    };
    if let Err(failure) = publish() {
        if let Err(cleanup) = unlink_entry(&stage.folder, name, &link, UnlinkatFlags::NoRemoveDir) {
            return Err(io::Error::other(AtomicWriteError {
                failure,
                removal_failure: Some(cleanup),
            }));
        }
        return Err(failure);
    }
    require_entry(to, destination, &link)?;
    Ok(link)
}

fn read_target(link: &File, parent: &File, name: &Path) -> io::Result<OsString> {
    #[cfg(target_os = "linux")]
    let target = readlinkat(link, Path::new(""))?;
    #[cfg(target_os = "macos")]
    let target = readlinkat(parent, name)?;
    require_entry(parent, name, link)?;
    Ok(target)
}

fn verify(stage: &File, name: &Path, link: &File) -> io::Result<()> {
    super::verify_private_parent(stage)?;
    if link.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    require_entry(stage, name, link)
}

fn open_link(parent: &File, name: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let file = File::from(super::open_through_no_link(
        parent,
        name,
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        super::MountPolicy::StayOnMount,
    )?);
    #[cfg(target_os = "macos")]
    let file = File::from(nix::fcntl::openat(
        parent,
        name,
        OFlag::from_bits_retain(libc::O_SYMLINK) | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    )?);
    if !file.metadata()?.is_symlink() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}
