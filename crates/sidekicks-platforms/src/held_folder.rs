//! A folder held open while its owner watches it, so the owner can read where the folder went once
//! its path names it no more: standing at another path, removed, or not readable. A delete in the
//! file manager moves the folder into the system's trash, so a folder found there reads as removed,
//! and one whose trash could not be read reads as not readable, never as standing: following it
//! could put its owner in the trash.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use crate::linux::descriptor_path::open_held_folder;
#[cfg(target_os = "linux")]
use crate::linux::trash::is_in_trash;
#[cfg(target_os = "macos")]
use crate::macos::descriptor_path::open_held_folder;
#[cfg(target_os = "macos")]
use crate::macos::trash::is_in_trash;
use crate::read_descriptor_path;
// The entry's own open, shared so the folder can still be renamed and deleted while it is held.
#[cfg(target_os = "windows")]
use crate::windows::entry_identity::open_entry as open_held_folder;
#[cfg(target_os = "windows")]
use crate::windows::recycle_bin::is_in_trash;

/// One folder held open, one handle for as long as the value lives; the folder can still be
/// renamed, moved and deleted meanwhile.
#[derive(Debug)]
pub struct HeldFolder {
    folder: File,
}

/// Where a held folder is now, as [`HeldFolder::read_place`] reads it.
#[derive(Debug)]
pub enum HeldFolderPlace {
    /// The folder stands at this path, each link resolved: its own, or another it was moved to.
    Standing(PathBuf),
    /// The folder was removed, or moved into the system's trash.
    Removed,
    /// Where the folder is could not be read: its handle's path, or whether that path lies in the
    /// system's trash.
    Unreadable(io::Error),
}

/// The read of whether a held folder's path lies in the system's trash failed.
#[derive(Debug, thiserror::Error)]
#[error("whether {} lies in the system's trash could not be read", path.display())]
struct TrashReadError {
    path: PathBuf,
    #[source]
    source: io::Error,
}

impl HeldFolder {
    /// Holds the folder at `path` open. Fails with the system's open error, as for a path that
    /// names no folder.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            folder: open_held_folder(path)?,
        })
    }

    /// Identify the open folder even if its path no longer names it.
    pub(crate) fn identity(&self) -> io::Result<crate::EntryIdentity> {
        crate::open_file_identity(&self.folder)
    }

    /// Require the name to still identify this open folder, without following a final
    /// link. A replacement, even at the same path, returns `NotFound`.
    pub fn require_named_entry(&self, path: &Path) -> io::Result<()> {
        let entry = crate::entry_identity(path)?;
        if !entry.is_folder || entry.identity != self.identity()? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    /// Create a single private child of this folder while it still names
    /// `parent`. Fails if the child already exists, the parent moved or a
    /// system operation failed. No replacement parent receives the child.
    pub fn create_private_child(&self, parent: &Path, name: &std::ffi::OsStr) -> io::Result<()> {
        if Path::new(name).file_name() != Some(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.require_named_entry(parent)?;
        #[cfg(unix)]
        {
            use nix::sys::stat::{Mode, mkdirat};

            mkdirat(&self.folder, name, Mode::S_IRWXU)?;
        }
        #[cfg(target_os = "windows")]
        {
            let guards = crate::windows::file_system::hold_parents(parent, Path::new(name), false)?;
            let opened = guards.last().expect("the parent is held");
            crate::regular_write::verify_parent(Some(self), parent, opened)?;
            crate::create_new_private_folder(&parent.join(name))?;
        }
        self.require_named_entry(parent)
    }

    /// Where the held folder is now: a read of its handle's path and, where it stands, of whether
    /// that path lies in the system's trash. Blocks on the file system, so it runs off the async
    /// workers.
    pub fn read_place(&self) -> HeldFolderPlace {
        let path = match read_descriptor_path(&self.folder) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return HeldFolderPlace::Removed,
            Err(error) => return HeldFolderPlace::Unreadable(error),
        };
        match is_in_trash(&path) {
            Ok(true) => HeldFolderPlace::Removed,
            Ok(false) => HeldFolderPlace::Standing(path),
            Err(source) => HeldFolderPlace::Unreadable(io::Error::new(
                source.kind(),
                TrashReadError { path, source },
            )),
        }
    }
}
