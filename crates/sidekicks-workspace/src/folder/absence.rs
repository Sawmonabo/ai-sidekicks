//! Whether a folder is known gone: read within the file-system read ceiling, so a folder on a hung
//! network share, or one whose read is refused, is never taken as gone and its failure reaches the
//! caller.

use std::io;
use std::path::Path;

use sidekicks_std::file::bounded_read::read_within_ceiling;

/// Whether nothing stands at `folder`: `true` for no entry, `false` for an entry of any kind. Fails
/// with the read's own failure, a refused read or the read ceiling's `TimedOut`.
pub(crate) async fn is_folder_gone(folder: &Path) -> io::Result<bool> {
    match read_within_ceiling(folder, |folder| std::fs::symlink_metadata(folder).map(drop)).await {
        Ok(()) => Ok(false),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(failure) => Err(failure),
    }
}
