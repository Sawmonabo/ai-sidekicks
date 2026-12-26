//! Publishes a complete file by hard link or, on volumes without hard links, by exclusive rename.
//! Both operations refuse an occupied name in the same step that gives the file its final name.

use std::fs;
use std::io;
use std::path::Path;

use crate::cleanup_failures::CleanupFailures;
use crate::file::removal_after_failure::remove_file_after_failure;
use crate::missing_entry::MissingEntry;

// What a publish's failure names as its operation.
const PUBLISHING: &str = "publishing the file";

/// Whether publication claimed the target name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The file now has the target's name.
    Published,
    /// An existing directory entry kept the name. It may be a link, directory or special file.
    TargetExists,
}

/// Verifies the named entry itself is a regular file. Returns `NotFound` for an absent entry,
/// `InvalidData` for a link or other non-file, or the system error if inspection fails.
pub async fn require_published_file(path: &Path) -> io::Result<()> {
    if !tokio::fs::symlink_metadata(path).await?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the published name is occupied by something other than a regular file",
        ));
    }
    Ok(())
}

/// Gives a temporary file in the same directory the name `target_path` if that name is free.
/// Any entry there counts as [`PublishOutcome::TargetExists`]. Call [`require_published_file`]
/// before using the winner as a file. Fails with `Unsupported` if the volume offers no exclusive
/// publication. Reports cleanup failures even if publication succeeded.
pub async fn publish_without_replacing(
    temporary_path: &Path,
    target_path: &Path,
) -> Result<PublishOutcome, CleanupFailures<io::Error>> {
    let (temporary, target) = (temporary_path.to_path_buf(), target_path.to_path_buf());
    tokio::task::spawn_blocking(move || blocking_publish_without_replacing(&temporary, &target))
        .await
        .map_err(|failure| {
            CleanupFailures::new(io::Error::other(failure), Vec::new(), PUBLISHING)
        })?
}

/// [`publish_without_replacing`] on the calling thread, for code already off the async workers.
fn blocking_publish_without_replacing(
    temporary_path: &Path,
    target_path: &Path,
) -> Result<PublishOutcome, CleanupFailures<io::Error>> {
    let publication = match fs::hard_link(temporary_path, target_path) {
        Ok(()) => {
            remove_temporary(temporary_path)?;
            return Ok(PublishOutcome::Published);
        }
        Err(link_failure) if sidekicks_platforms::is_hard_link_unsupported(&link_failure) => {
            rename_into_free_name(temporary_path, target_path)
        }
        Err(link_failure) => Err(link_failure),
    };
    match publication {
        Ok(()) => Ok(PublishOutcome::Published),
        Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {
            remove_temporary(temporary_path)?;
            Ok(PublishOutcome::TargetExists)
        }
        Err(failure) => Err(remove_file_after_failure(
            failure,
            temporary_path,
            PUBLISHING,
        )),
    }
}

// Recognize an occupied name, including a dangling link, even on volumes that refuse both
// operations. Only the exclusive rename can claim a name observed free.
fn rename_into_free_name(temporary_path: &Path, target_path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(target_path)
        .none_if_missing()?
        .is_some()
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    match sidekicks_platforms::rename_without_replacing(temporary_path, target_path) {
        Err(error)
            if error.kind() != io::ErrorKind::Unsupported
                && sidekicks_platforms::is_exclusive_file_rename_unsupported(&error) =>
        {
            Err(io::Error::new(io::ErrorKind::Unsupported, error))
        }
        result => result,
    }
}

fn remove_temporary(temporary_path: &Path) -> Result<(), CleanupFailures<io::Error>> {
    fs::remove_file(temporary_path)
        .map_err(|removal_failure| CleanupFailures::new(removal_failure, Vec::new(), PUBLISHING))
}
