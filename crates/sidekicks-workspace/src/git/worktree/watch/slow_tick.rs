//! The slow tick of a working folder too large for the machine's watch limit: what `git status`
//! lists there, with each listed path's length and modified time, since a change to a file already
//! changed leaves the listing as it was.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use ignore::WalkBuilder;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_platforms::is_path_gone;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle};
use tokio::sync::Notify;

use super::WorkingFolderWatcherDeps;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::uncommitted::{IgnoredFiles, read_uncommitted_paths};

/// One listed path and what its entry holds: its length and modified time, `None` for a path
/// status lists that names nothing (a deleted file).
pub(crate) type StatusEntry = (PathBuf, Option<(u64, SystemTime)>);

// The slow tick: the scheduler's job, which only wakes the task, and the last reading compared.
pub(super) struct SlowTick {
    job: Option<ScheduledJobHandle>,
    due: Arc<Notify>,
    pub(super) last_failed: bool,
    // A failed initial read leaves the baseline absent until the first successful tick.
    pub(super) last_digest: Option<Vec<StatusEntry>>,
}

impl Drop for SlowTick {
    fn drop(&mut self) {
        // The last hold can disappear while the watch is still starting.
        if let Some(job) = self.job.take() {
            job.cancel();
        }
    }
}

impl SlowTick {
    pub(super) fn new(
        deps: &WorkingFolderWatcherDeps,
        last_digest: Option<Vec<StatusEntry>>,
    ) -> Self {
        let due = Arc::new(Notify::new());
        let waking = Arc::clone(&due);
        let interval: Duration = deps.slow_tick_interval;
        // The job only wakes the task, so a slow `git status` holds no other job.
        let job = deps.scheduler.schedule_repeating(
            "working folder slow tick",
            JobCondition::Always,
            interval,
            interval,
            move |_stop| {
                waking.notify_one();
                async { Ok(()) }.boxed()
            },
        );
        let job = match job {
            Ok(job) => Some(job),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's slow tick could not be scheduled, so its changes are not \
                     told"
                );
                None
            }
        };
        Self {
            job,
            due,
            last_failed: last_digest.is_none(),
            last_digest,
        }
    }
}

pub(super) async fn tick_due(tick: Option<&SlowTick>) {
    match tick {
        Some(tick) => tick.due.notified().await,
        None => std::future::pending().await,
    }
}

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
                    Err(error) if is_path_gone(&error) => None,
                    Err(error) => return Err(error),
                };
                Ok((path, entry))
            })
            .collect::<io::Result<Vec<_>>>()
    })
    .await?
}
