//! Whether a folder is known gone: read within the file-system read ceiling, so a folder on a hung
//! network share, or one whose read is refused, is never taken as gone and its failure reaches the
//! caller.

use std::io;
use std::path::Path;

use crate::git::process::GitRunner;
use sidekicks_contracts::place::Place;

/// Whether nothing stands at `folder`: `true` for no entry, `false` for an entry of any kind. Fails
/// with the read's own failure, a refused read or the read ceiling's `TimedOut`.
pub(crate) async fn is_folder_gone(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<bool> {
    Ok(crate::wsl::entry_kind(git, place, folder).await?.is_none())
}
