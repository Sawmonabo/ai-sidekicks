//! A file's facts on macOS and Linux, from one `stat` that follows a link or one `fstat` of an open
//! file, and when an entry last changed by any write.

use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::file_facts::FileFacts;
use crate::posix::entry_identity::identity_of;

// The bits of `st_mode` that are a file's permissions, its type left out.
const PERMISSION_BITS: u32 = 0o7777;

impl crate::HeldFolder {
    /// Capture the ownership and mode a replacement can safely retain. Extended
    /// grants and default ACLs cannot be represented by mode alone. Fail on read errors.
    pub fn replacement_access(
        &self,
        file: &File,
    ) -> io::Result<Option<impl serde::Serialize + Eq>> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || !self.has_no_default_acl()? || !Self::has_no_file_acl(file)? {
            return Ok(None);
        }
        Ok(Some((
            metadata.uid(),
            metadata.gid(),
            file_mode_from_metadata(&metadata),
        )))
    }

    /// Compare actual ownership and mode after chmod and refuse extended or inherited
    /// access lists on either file. Fail on metadata or ACL read errors.
    pub(crate) fn matches_replacement_access(
        &self,
        original: &File,
        replacement: &File,
    ) -> io::Result<bool> {
        let Some(before) = self.replacement_access(original)? else {
            return Ok(false);
        };
        Ok(self.replacement_access(replacement)? == Some(before))
    }
}

/// The disk blocks allocated to a regular file, in bytes. Fails with the system's read error.
pub fn allocated_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::symlink_metadata(path)?.blocks().saturating_mul(512))
}

/// The facts of the file at `path`, from one `stat` that follows a link: its device and inode, its
/// size, its link count, and its modification and change times. Opens nothing, so no lock the
/// process holds on the file is dropped. Fails with the stat's error, `NotFound` when nothing is
/// there.
pub fn file_facts(path: &Path) -> io::Result<FileFacts> {
    Ok(facts_of(&fs::metadata(path)?))
}

/// The facts of the open file `file`, from one `fstat` of its descriptor, never its path, so they
/// are the very file's the descriptor holds even once another file takes its name. Fails with the
/// stat's error.
pub fn file_facts_of(file: &File) -> io::Result<FileFacts> {
    Ok(facts_of(&file.metadata()?))
}

/// The permission bits of the open file `file`, `st_mode`'s low twelve (the set-id and sticky bits
/// with the owner's, group's and others' read, write and run), from one `fstat` of its descriptor.
/// Fails with the stat's error.
pub fn file_mode_of(file: &File) -> io::Result<u32> {
    Ok(file_mode_from_metadata(&file.metadata()?))
}

/// The permission bits recorded in a file listing, including special bits.
pub fn file_mode_from_metadata(metadata: &Metadata) -> u32 {
    metadata.mode() & PERMISSION_BITS
}

// The facts one stat read: `st_dev` and `st_ino`, `st_size`, `st_nlink`, `st_mtime` and `st_ctime`.
fn facts_of(metadata: &Metadata) -> FileFacts {
    FileFacts {
        identity: identity_of(metadata),
        size: metadata.size(),
        link_count: metadata.nlink(),
        modified: nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
        changed: nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
    }
}

/// When the entry `metadata` was read from last changed: the newer of its modified time and its
/// status-change time (`st_ctime`), which every write, rename and time change sets to now and no
/// process can set, so an entry whose modified time was kept or set back still reads as changed.
/// Fails with the error reading the modified time gives.
pub fn entry_changed_at(metadata: &Metadata) -> io::Result<SystemTime> {
    let modified = metadata.modified()?;
    let status_changed = system_time(metadata.ctime(), metadata.ctime_nsec());
    Ok(modified.max(status_changed))
}

// A stat time's seconds and nanoseconds as a system time, before the Unix epoch included.
pub(super) fn system_time(seconds: i64, nanoseconds: i64) -> SystemTime {
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let fraction = Duration::from_nanos(nanoseconds.unsigned_abs());
    if seconds >= 0 {
        UNIX_EPOCH + whole + fraction
    } else {
        UNIX_EPOCH - whole + fraction
    }
}

// A stat time's seconds and nanoseconds as nanoseconds since the Unix epoch.
pub(super) fn nanoseconds(seconds: i64, nanoseconds: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanoseconds)
}
