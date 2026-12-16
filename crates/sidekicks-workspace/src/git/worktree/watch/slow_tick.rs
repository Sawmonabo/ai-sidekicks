//! The slow tick of a working folder too large for the machine's watch limit: what `git status`
//! lists there, with each listed path's length and modified time, since a change to a file already
//! changed leaves the listing as it was.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::WalkBuilder;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_std::missing_entry::is_gone;

use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::uncommitted::{IgnoredFiles, read_uncommitted_paths};

/// One listed path and what its entry holds: its length and modified time, `None` for a path
/// status lists that names nothing (a deleted file).
pub(crate) type StatusEntry = (PathBuf, Option<(u64, SystemTime)>);

/// Why a tick's reading could not be taken.
#[derive(Debug, thiserror::Error)]
pub(super) enum StatusDigestError {
    /// `git status` failed.
    #[error("the working folder's status could not be read")]
    Status(#[source] GitError),
    /// A listed path's entry could not be read for another reason than naming nothing.
    #[error("a changed file in the working folder could not be read")]
    Entry(#[source] io::Error),
}

/// What a tick compares: every path `git status` lists in `folder` at `place` with its entry, in
/// path order. Fails with [`StatusDigestError`].
pub(super) async fn read_status_digest(
    vcs_type: VcsType,
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<Vec<StatusEntry>, StatusDigestError> {
    let paths = if vcs_type == VcsType::None {
        None
    } else {
        let mut paths = read_uncommitted_paths(git, place, folder, IgnoredFiles::LeftOut)
            .await
            .map_err(StatusDigestError::Status)?;
        paths.sort();
        Some(paths)
    };
    let result = if let Some(Place::Wsl(place)) = place {
        crate::file_watch::wsl::digest(git.spawner(), place, folder.to_owned(), paths).await
    } else {
        read_entries(folder.to_owned(), paths).await
    };
    result.map_err(StatusDigestError::Entry)
}

/// Read native file facts for a Git status or the whole plain tree.
pub(crate) async fn read_entries(
    folder: PathBuf,
    paths: Option<Vec<PathBuf>>,
) -> io::Result<Vec<StatusEntry>> {
    tokio::task::spawn_blocking(move || {
        let Some(paths) = paths else {
            let mut digest = Vec::new();
            let coverage = super::ignored_paths::TreeCoverage::plain();
            let root = folder.clone();
            let walk = WalkBuilder::new(&folder)
                .standard_filters(false)
                .follow_links(false)
                .filter_entry(move |entry| {
                    entry
                        .path()
                        .strip_prefix(&root)
                        .is_ok_and(|path| coverage.keeps(path))
                })
                .build();
            for entry in walk {
                let entry = entry.map_err(io::Error::other)?;
                let facts = entry.metadata().map_err(io::Error::other)?;
                digest.push((entry.into_path(), Some((facts.len(), facts.modified()?))));
            }
            digest.sort_unstable();
            return Ok(digest);
        };
        paths
            .into_iter()
            .map(|path| {
                let entry = match std::fs::symlink_metadata(folder.join(&path)) {
                    Ok(metadata) => Some((metadata.len(), metadata.modified()?)),
                    Err(error) if is_gone(&error) => None,
                    Err(error) => return Err(error),
                };
                Ok((path, entry))
            })
            .collect::<io::Result<Vec<_>>>()
    })
    .await?
}
