//! Which file-system entry a path names, read without following a link, or an open file is, and
//! its text form; each platform's module reads the identity from one stat or one handle.

use std::fmt;
use std::fs::File;
use std::io;
use std::num::ParseIntError;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};

use crate::open_file_identity;
#[cfg(unix)]
use crate::posix::entry_identity::named_identity;
#[cfg(target_os = "windows")]
use crate::windows::entry_identity::named_identity;

/// One file-system entry as the system tells entries apart: the device and inode on macOS and
/// Linux, the volume serial and 128-bit file id on Windows. Its text is `<volume>:<file>` in
/// decimal, the form a stored row keeps.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryIdentity {
    /// The device (`st_dev`) or the volume serial number.
    pub(crate) volume: u64,
    /// The inode (`st_ino`) or the file id.
    pub(crate) file: u128,
}

/// An entry's identity with whether it is a folder and its other facts, all from the same read,
/// so none can change between them; a link, a junction among them, is never a folder.
#[derive(Clone, Debug)]
pub struct IdentifiedEntry {
    /// Whether the entry is a folder itself, not a link to one.
    pub is_folder: bool,
    /// Which entry it is.
    pub identity: EntryIdentity,
    /// The entry's own facts, never a link's target's: its kind, length and times.
    pub metadata: std::fs::Metadata,
}

/// A directory's identity and the available evidence that distinguishes a reused
/// entry number. Keep the owning disk's creation time precision through a relay.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryIdentity {
    /// The volume and file number of the directory itself.
    pub identity: EntryIdentity,
    created: Option<CreationTime>,
    handle: Option<[u8; 32]>,
}

// Serialize the magnitude separately so pre-epoch times keep their sign and precision.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
enum CreationTime {
    BeforeEpoch(Duration),
    SinceEpoch(Duration),
}

/// Text that is not an [`EntryIdentity`]'s `<volume>:<file>` form.
#[derive(Debug, thiserror::Error)]
pub enum NotAnEntryIdentity {
    /// The text holds no `:` between the volume and the file.
    #[error("an entry identity is `<volume>:<file>`, and `{0}` holds no `:`")]
    NoSeparator(String),
    /// The volume or the file is not a decimal number in its range.
    #[error("an entry identity's volume or file is not a number in its range")]
    Number(#[source] ParseIntError),
}

impl IdentifiedEntry {
    /// Use this entry's original metadata to identify the directory at `path`.
    /// Returns `NotADirectory` for other entries. On disks with no creation time,
    /// obtaining a persistent handle can block and return a file-system error.
    pub fn directory_identity(&self, path: &Path) -> io::Result<DirectoryIdentity> {
        self.identify_directory(|| {
            #[cfg(target_os = "linux")]
            return crate::linux::directory_handle::directory_handle(path, self.identity);
            #[cfg(not(target_os = "linux"))]
            {
                let _ = path;
                Ok(None)
            }
        })
    }

    fn identify_directory(
        &self,
        persistent_handle: impl FnOnce() -> io::Result<Option<[u8; 32]>>,
    ) -> io::Result<DirectoryIdentity> {
        if !self.is_folder {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let created = match self.metadata.created() {
            Ok(time) => Some(match time.duration_since(UNIX_EPOCH) {
                Ok(duration) => CreationTime::SinceEpoch(duration),
                Err(earlier) => CreationTime::BeforeEpoch(earlier.duration()),
            }),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
            Err(error) => return Err(error),
        };
        let handle = if created.is_none() {
            persistent_handle()?
        } else {
            None
        };
        Ok(DirectoryIdentity {
            identity: self.identity,
            created,
            handle,
        })
    }
}

impl DirectoryIdentity {
    /// Identify a directory without following a link at its name. Blocks on disk.
    /// Returns `NotADirectory` for other entries or the system error on a failed read.
    pub fn read(path: &Path) -> io::Result<Self> {
        crate::entry_identity(path)?.directory_identity(path)
    }

    /// Read the generation without resolving the directory's path again.
    /// Refuse a non-directory and propagate metadata and handle errors.
    #[cfg(unix)]
    pub(crate) fn from_open_directory(folder: &File) -> io::Result<Self> {
        let metadata = folder.metadata()?;
        let entry = IdentifiedEntry {
            is_folder: metadata.is_dir(),
            identity: crate::posix::entry_identity::identity_of(&metadata),
            metadata,
        };
        entry.identify_directory(|| {
            #[cfg(target_os = "linux")]
            return crate::linux::directory_handle::open_directory_handle(folder);
            #[cfg(not(target_os = "linux"))]
            Ok(None)
        })
    }

    /// Whether a bare match might be a reused directory number. In that case
    /// require a continuous hold or an independent record of ownership.
    pub fn is_ambiguous(self) -> bool {
        self.created.is_none() && self.handle.is_none()
    }
}

/// Answers whether `path` names the open `file` itself, failing with `NotFound` when it does not:
/// nothing there, or another entry, as a path read back from a removed file's handle can leave.
/// Fails with the system's error when either identity cannot be read.
pub(crate) fn require_named_entry(path: &Path, file: &File) -> io::Result<()> {
    if named_identity(path)? != open_file_identity(file)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the open entry was removed ({})", path.display()),
        ));
    }
    Ok(())
}

impl fmt::Display for EntryIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.volume, self.file)
    }
}

impl FromStr for EntryIdentity {
    type Err = NotAnEntryIdentity;

    /// Reads an identity back from its `<volume>:<file>` text; refuses text with no `:` and a part
    /// that is not a decimal number in its range.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (volume, file) = text
            .split_once(':')
            .ok_or_else(|| NotAnEntryIdentity::NoSeparator(text.to_owned()))?;
        Ok(Self {
            volume: volume.parse().map_err(NotAnEntryIdentity::Number)?,
            file: file.parse().map_err(NotAnEntryIdentity::Number)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::EntryIdentity;
    use crate::entry_identity;

    // The folder is renamed away, not removed, so its inode stays in use: ext4 hands a freed inode
    // to the next new entry at once, which would make a removed and remade folder match.
    #[test]
    fn an_identity_holds_across_reads_and_a_rename_and_differs_for_a_new_folder_at_the_path() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let folder = scratch.path().join("staged");
        let moved = scratch.path().join("moved");
        fs::create_dir(&folder).expect("the folder is made");

        let first = entry_identity(&folder).expect("the folder's identity reads");
        let again = entry_identity(&folder).expect("the folder's identity reads again");
        fs::rename(&folder, &moved).expect("the folder is renamed away");
        fs::create_dir(&folder).expect("a new folder is made at the path");
        let after_rename = entry_identity(&moved).expect("the moved folder's identity reads");
        let replaced = entry_identity(&folder).expect("the new folder's identity reads");

        assert!(first.is_folder);
        assert_eq!(first.identity, again.identity);
        assert_eq!(first.identity, after_rename.identity);
        assert_ne!(first.identity, replaced.identity);
        assert_eq!(
            first
                .identity
                .to_string()
                .parse::<EntryIdentity>()
                .expect("the text reads back"),
            first.identity
        );
    }
}
