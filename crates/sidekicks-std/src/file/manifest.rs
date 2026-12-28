//! A one-file reader for a manifest, optionally charged to a directory scan.

use std::fs;
use std::io;
use std::path::Path;

use super::bounded_read::FileSnapshot;
use crate::missing_entry::MissingEntry as _;

/// Open a regular file without following a link or blocking on a pipe. A file too large
/// for its format fails individually. A valid-sized file beyond the shared byte budget
/// stops the scan before allocation. Even a manifest that fails to parse costs its bytes.
pub fn manifest_reader(
    remaining: Option<&mut usize>,
) -> impl FnOnce(&Path, usize) -> io::Result<Option<Vec<u8>>> {
    move |path, limit| {
        // Opening a directory as a file can fail with access denied before its type is known.
        // Reject known non-files early. The snapshot still checks the entry it actually opens.
        let Some(entry) = fs::symlink_metadata(path).none_if_missing()? else {
            return Ok(None);
        };
        if !entry.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let file = FileSnapshot::read(path, limit, |facts| {
            if let Some(remaining) = remaining
                && let Ok(size) = usize::try_from(facts.size)
                && size <= limit
            {
                *remaining = remaining
                    .checked_sub(size)
                    .ok_or_else(|| io::Error::other("the combined manifests are too large"))?;
            }
            Ok(())
        })
        .none_if_missing()?;
        Ok(file.map(|file| file.bytes))
    }
}
