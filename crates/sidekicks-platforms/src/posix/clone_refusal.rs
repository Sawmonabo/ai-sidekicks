//! A refused clone's error read on macOS and Linux, from its system code alone: both answer a clone
//! across volumes with `EXDEV`, Linux cloning only within one file system and macOS refusing a
//! clone across mounts, so neither end needs reading.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::clone_refusal::CloneRefusal;

/// What `error`, from cloning `source` into a new file at `destination`, tells: `EXDEV` a copy on
/// another volume, `ENOTSUP` or `EOPNOTSUPP` a volume that makes no clones; the code alone tells,
/// so neither end is read. Fails with `error` itself, unchanged, for any other code or an error
/// with none, so the caller keeps its cause.
pub fn read_clone_refusal(
    _source: &File,
    _destination: &Path,
    error: io::Error,
) -> Result<CloneRefusal, io::Error> {
    match error.raw_os_error() {
        Some(code) if code == libc::EXDEV => Ok(CloneRefusal::AcrossVolumes),
        // Linux gives both names one value; each is compared, never matched, so neither goes
        // unread.
        Some(code) if code == libc::ENOTSUP || code == libc::EOPNOTSUPP => {
            Ok(CloneRefusal::Unsupported)
        }
        Some(_) | None => Err(error),
    }
}
