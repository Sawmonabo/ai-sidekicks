//! The folder moves a kept copy and its put-back share: one rename on one volume, and across
//! volumes a copy with its progress that takes the real name only once whole, the original removed
//! after it only by a move. A copy in flight sits beside its destination under a leftover's name,
//! `<name>.copying-<32 hex>`, so a crash partway never leaves a partial copy under the real name;
//! the names this daemon is using now are held in one [`PathHolds`], so the leftover sweep never
//! takes a copy in flight for one a crash cut short.

use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_platforms::{
    EntryIdentity, entry_identity, is_held_file_error, rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::tree_copy::{TreeCopyError, TreeCopyFollower, TreeCopyPolicy, copy_tree};
use sidekicks_std::mutex_lock::lock;
use tokio::task::JoinError;

use crate::git::worktree::copy_progress::{WorktreeCopiesUnderWay, WorktreeCopyReport};
use crate::git::worktree::folder_names::read_folder_names;
use crate::git::worktree::leftover_name::{LeftoverKind, is_leftover_name, leftover_name};
use crate::git::worktree::naming::REMOVED_WORKTREES_FOLDER_NAME;
use crate::git::worktree::path_holds::{PathHold, PathHolds};

/// Where a copy across volumes reports, and the names in use it holds while it runs.
#[derive(Clone, Copy)]
pub(crate) struct FolderMoveTools<'a> {
    /// The copies under way, which a copy across volumes joins while it runs.
    pub(crate) copies: &'a WorktreeCopiesUnderWay,
    /// The names in use, which a copy in flight holds.
    pub(crate) names_in_use: &'a Arc<PathHolds>,
}

/// How a folder reached its new place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderPlacement {
    /// One rename on one volume; nothing is left at the old place.
    Renamed,
    /// A copy across volumes; the original is still where it was.
    Copied,
}

/// A copy or original held under a name the sweep recognizes after an interruption.
pub(super) struct HeldLeftover {
    /// The temporary name, beside the final one.
    pub(super) path: PathBuf,
    _hold: PathHold,
}

impl HeldLeftover {
    /// Reserves a new temporary name. Fails when the system gives no random bytes.
    pub(super) fn new(names: &Arc<PathHolds>, folder: &Path) -> Result<Self, getrandom::Error> {
        let path = leftover_name(folder, LeftoverKind::Copying)?;
        let hold = names.hold(&path);
        Ok(Self { path, _hold: hold })
    }

    /// Removes a failed copy, preserving the original error and any cleanup failure.
    pub(super) async fn discard(self, failure: FolderCopyError) -> FolderMoveError {
        let cleanup_failures = sidekicks_std::file::remove_tree_awaited(&self.path)
            .await
            .err()
            .into_iter()
            .collect();
        CleanupFailures::new(failure, cleanup_failures, "copying the folder").into()
    }
}

/// Why a copy across volumes failed; whatever it copied is removed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FolderCopyError {
    /// The copy itself failed.
    #[error(transparent)]
    Copy(#[from] TreeCopyError),
    /// The blocking task that copied ended before it finished.
    #[error("the folder's copy ended before it finished")]
    Interrupted(#[source] JoinError),
    /// A copied tree disagreed with its source or could not be verified.
    #[error("the folder's copy could not be verified")]
    Verification(#[source] io::Error),
    /// The whole copy could not take its destination's name.
    #[error("the folder's copy could not take its place")]
    Place(#[source] io::Error),
}

/// Why a folder did not move.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FolderMoveError {
    /// The system refused the rename while a program holds a file in the folder open; nothing
    /// moved.
    #[error("a program holds a file in the folder open, so it could not be moved")]
    Held(#[source] io::Error),
    /// The rename failed for another reason; nothing moved.
    #[error("the folder could not be renamed")]
    Rename(#[source] io::Error),
    /// The system gave no random bytes for the copy's leftover name; nothing moved.
    #[error("the folder's copy could not be named")]
    LeftoverName(#[source] getrandom::Error),
    /// The copy across volumes failed and was removed, or its removal failed too.
    #[error(transparent)]
    Copy(#[from] CleanupFailures<FolderCopyError, io::Error>),
    /// The folder was copied whole to its new place, but the original could not be removed
    /// completely: both are kept, and nothing was deleted to undo it.
    #[error(
        "the folder was copied whole to its new place, but the original could not be removed \
         completely; both are kept"
    )]
    Incomplete(#[source] io::Error),
}

/// Why a folder renamed aside as a leftover was not removed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LeftoverRemovalError {
    /// The system gave no random bytes for the leftover's name; nothing moved.
    #[error("the folder's leftover name could not be made")]
    Name(#[source] getrandom::Error),
    /// The folder could not be renamed aside; nothing moved.
    #[error("the folder could not be renamed aside")]
    Rename(#[source] io::Error),
    /// The folder renamed aside could not be removed; the sweep finishes it.
    #[error("the folder renamed aside could not be removed")]
    Remove(#[source] io::Error),
}

/// Why a folder's file sizes could not be summed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FileSizeWalkError {
    /// The walk of the folder failed.
    #[error("the folder could not be walked")]
    Walk(#[source] ignore::Error),
    /// One entry's size could not be read.
    #[error("{} could not be read", path.display())]
    Entry {
        /// The entry.
        path: PathBuf,
        /// The read's failure.
        #[source]
        source: io::Error,
    },
    /// The blocking task that walked ended before it finished.
    #[error("the walk of the folder ended before it finished")]
    Interrupted(#[source] JoinError),
}

/// How a sum of file sizes counts a file hard-linked under several paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HardLinkCount {
    /// Once for each path, as a copy copies it once per path.
    OncePerPath,
    /// Once, as the disk holds it once.
    OncePerFile,
}

/// Transfers the identified folder to a free name. Checks ownership on both sides of
/// the exclusive rename. Fails if the source changed or the destination is occupied.
pub(crate) async fn take_folder_name(
    from: &Path,
    to: &Path,
    expected: EntryIdentity,
) -> io::Result<()> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let require = |name: &Path| {
            if super::identity::folder_identity(name)? != expected {
                return Err(io::Error::other("a Git record changed during its rename"));
            }
            Ok(())
        };
        require(&from)?;
        rename_without_replacing(&from, &to)?;
        require(&to)
    })
    .await
    .map_err(io::Error::other)?
}

/// Sums the sizes of the regular files under `folder`, no link followed and nothing ignored, a file
/// gone since the listing counting nothing. Blocks on the file system, so it runs on a blocking
/// thread. Fails with the walk's failure or an entry's read other than its absence.
pub(crate) fn sum_file_sizes(
    folder: &Path,
    hard_links: HardLinkCount,
) -> Result<u64, FileSizeWalkError> {
    let mut counted = HashSet::new();
    let mut total: u64 = 0;
    let walk = WalkBuilder::new(folder)
        .standard_filters(false)
        .follow_links(false)
        .build();
    for entry in walk {
        let entry = entry.map_err(FileSizeWalkError::Walk)?;
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let identified = match entry_identity(entry.path()) {
            Ok(identified) => identified,
            Err(failure) if failure.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(FileSizeWalkError::Entry {
                    path: entry.path().to_path_buf(),
                    source,
                });
            }
        };
        let is_counted_already =
            hard_links == HardLinkCount::OncePerFile && !counted.insert(identified.identity);
        if !is_counted_already {
            total = total.saturating_add(identified.metadata.len());
        }
    }
    Ok(total)
}

/// Moves `from` to `to` as [`rename_or_copy_folder`] does, then, after a copy, removes the
/// original; the complete copy is never deleted. Fails as that does, and with
/// [`FolderMoveError::Incomplete`] when the original could not be removed completely.
pub(crate) async fn move_folder(
    tools: FolderMoveTools<'_>,
    from: &Path,
    to: &Path,
    copy: WorktreeCopy,
) -> Result<(), FolderMoveError> {
    let identity = folder_at(from).await?;
    let (placed, _) = rename_or_copy_folder(tools, from, to, copy, identity).await?;
    match placed {
        FolderPlacement::Renamed => Ok(()),
        FolderPlacement::Copied => sidekicks_std::file::remove_tree_awaited(from)
            .await
            .map_err(FolderMoveError::Incomplete),
    }
}

async fn folder_at(path: &Path) -> Result<EntryIdentity, FolderMoveError> {
    sidekicks_std::file::bounded_read::read_within_ceiling(path, super::identity::folder_identity)
        .await
        .map_err(FolderMoveError::Rename)
}

/// Transfers the verified folder to an unused name. A copy keeps the original
/// and takes its new name only once the copy is complete. Returns the landed
/// identity for the caller's registration. Fails on replacement or a failed copy.
pub(crate) async fn rename_or_copy_folder(
    tools: FolderMoveTools<'_>,
    from: &Path,
    to: &Path,
    copy: WorktreeCopy,
    expected: EntryIdentity,
) -> Result<(FolderPlacement, EntryIdentity), FolderMoveError> {
    if did_rename(take_folder_name(from, to, expected).await)? {
        return Ok((FolderPlacement::Renamed, expected));
    }
    let staged = prepare_copy(tools, from, to, copy).await?;
    let identity = folder_at(&staged.path).await?;
    if folder_at(from).await? != expected {
        return Err(FolderMoveError::Rename(io::Error::other(
            "the source folder changed",
        )));
    }
    if let Err(error) = take_folder_name(&staged.path, to, identity).await {
        return Err(staged.discard(FolderCopyError::Place(error)).await);
    }
    Ok((FolderPlacement::Copied, identity))
}

/// Reads a folder rename result. Only a volume boundary calls for a copy. A held folder
/// and every other refusal keep their error.
pub(super) fn did_rename(result: io::Result<()>) -> Result<bool, FolderMoveError> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if is_held_file_error(&error) => Err(FolderMoveError::Held(error)),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => Ok(false),
        Err(error) => Err(FolderMoveError::Rename(error)),
    }
}

/// Removes `folder` after renaming it to a copy's leftover name beside it, so a removal cut short
/// leaves a leftover the sweep removes, never part of the folder under its own name. Fails as each
/// step does.
pub(crate) async fn remove_folder_as_leftover(
    names_in_use: &Arc<PathHolds>,
    folder: &Path,
) -> Result<(), LeftoverRemovalError> {
    let leftover = HeldLeftover::new(names_in_use, folder).map_err(LeftoverRemovalError::Name)?;
    let identity = sidekicks_std::file::bounded_read::read_within_ceiling(
        folder,
        super::identity::folder_identity,
    )
    .await
    .map_err(LeftoverRemovalError::Rename)?;
    take_folder_name(folder, &leftover.path, identity)
        .await
        .map_err(LeftoverRemovalError::Rename)?;
    sidekicks_std::file::remove_tree_awaited(&leftover.path)
        .await
        .map_err(LeftoverRemovalError::Remove)
}

/// The copies a crash cut short: those in each project folder of `worktrees_folder`, where a
/// put-back or an undone discard copies a tree, and those in each kept folder under the project's
/// removed-worktrees folder, where a discard or an undone put-back copies one. A copy this daemon
/// is making now is left out. Fails with a folder's read.
pub(crate) async fn list_leftover_copies(
    names_in_use: &PathHolds,
    worktrees_folder: &Path,
) -> io::Result<Vec<PathBuf>> {
    let mut leftovers = Vec::new();
    for project in read_folder_names(worktrees_folder).await? {
        // A project's slug never starts with a dot, so such a folder is no project's.
        if project.to_str().is_none_or(|name| name.starts_with('.')) {
            continue;
        }
        let project_folder = worktrees_folder.join(&project);
        leftovers.extend(list_leftover_copies_in(names_in_use, &project_folder).await?);
        let removed_folder = project_folder.join(REMOVED_WORKTREES_FOLDER_NAME);
        for kept in read_folder_names(&removed_folder).await? {
            leftovers
                .extend(list_leftover_copies_in(names_in_use, &removed_folder.join(kept)).await?);
        }
    }
    Ok(leftovers)
}

async fn list_leftover_copies_in(
    names_in_use: &PathHolds,
    folder: &Path,
) -> io::Result<Vec<PathBuf>> {
    Ok(read_folder_names(folder)
        .await?
        .into_iter()
        .filter(|name| is_leftover_name(name, None, LeftoverKind::Copying))
        .map(|name| folder.join(name))
        .filter(|leftover| !names_in_use.is_held(leftover))
        .collect())
}

/// Copies `from` beside `to` without publishing it, reporting progress as `copy`. Removes a
/// failed copy and reports both failures. The caller places or discards the complete copy.
pub(super) async fn prepare_copy(
    tools: FolderMoveTools<'_>,
    from: &Path,
    to: &Path,
    copy: WorktreeCopy,
) -> Result<HeldLeftover, FolderMoveError> {
    let staged =
        HeldLeftover::new(tools.names_in_use, to).map_err(FolderMoveError::LeftoverName)?;
    let in_flight: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let report = begin_report(tools.copies, from, copy, Arc::clone(&in_flight)).await;
    let follower = CopyProgress { report, in_flight };
    let (from, copy_folder) = (from.to_path_buf(), staged.path.clone());
    // After cancellation the worker still owns its report and a hold until it stops writing.
    let writing = tools.names_in_use.hold(&copy_folder);
    let copied = tokio::task::spawn_blocking(move || {
        let _writing = writing;
        copy_tree(
            &from,
            &copy_folder,
            TreeCopyPolicy::IntoEmpty,
            Some(&follower),
        )
    })
    .await
    .map_err(FolderCopyError::Interrupted)
    .and_then(|result| result.map_err(FolderCopyError::Copy));
    match copied {
        Ok(()) => Ok(staged),
        Err(error) => Err(staged.discard(error).await),
    }
}

// Lists the copy with its total from one walk of the source; a walk that fails leaves the copy
// unreported, since its progress never costs the move.
async fn begin_report(
    copies: &WorktreeCopiesUnderWay,
    from: &Path,
    copy: WorktreeCopy,
    in_flight: Arc<Mutex<Option<PathBuf>>>,
) -> Option<WorktreeCopyReport> {
    let source = from.to_path_buf();
    let total =
        tokio::task::spawn_blocking(move || sum_file_sizes(&source, HardLinkCount::OncePerPath))
            .await
            .map_err(FileSizeWalkError::Interrupted)
            .and_then(|walked| walked);
    let total = match total {
        Ok(total) => total,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                folder = %from.display(),
                "a folder's copy across volumes runs without its progress, since its size could \
                 not be read"
            );
            return None;
        }
    };
    // No disk holds 2^53 bytes, so a total past it is reported at the bound.
    let total =
        SafeInt::new(total.min(MAX_SAFE_INTEGER)).expect("a figure capped at the bound is safe");
    Some(copies.begin(with_total(copy, total), move || {
        let in_flight = lock(&in_flight).clone();
        async move { read_bytes_in_flight(in_flight.as_deref()).await }
    }))
}

// `copy` with its total set and nothing copied yet.
fn with_total(mut copy: WorktreeCopy, total: SafeInt<0>) -> WorktreeCopy {
    match &mut copy {
        WorktreeCopy::Removing {
            copied_bytes,
            total_bytes,
            ..
        }
        | WorktreeCopy::PuttingBack {
            copied_bytes,
            total_bytes,
            ..
        } => {
            *copied_bytes = SafeInt::ZERO;
            *total_bytes = total;
        }
    }
    copy
}

// What has reached the destination of the file the copy is on; nothing before it is made.
async fn read_bytes_in_flight(destination: Option<&Path>) -> io::Result<u64> {
    let Some(destination) = destination else {
        return Ok(0);
    };
    match tokio::fs::symlink_metadata(destination).await {
        Ok(metadata) => Ok(metadata.len()),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(failure) => Err(failure),
    }
}

// The copy's follower: the file it is on, for the progress ticks, and each file done, for the
// report.
struct CopyProgress {
    report: Option<WorktreeCopyReport>,
    in_flight: Arc<Mutex<Option<PathBuf>>>,
}

impl TreeCopyFollower for CopyProgress {
    fn file_began(&self, destination: &Path) {
        *lock(&self.in_flight) = Some(destination.to_path_buf());
    }

    fn file_copied(&self, bytes: u64) {
        *lock(&self.in_flight) = None;
        if let Some(report) = &self.report {
            report.add_copied(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::list_leftover_copies;
    use crate::git::worktree::leftover_name::{LeftoverKind, leftover_name};
    use crate::git::worktree::naming::REMOVED_WORKTREES_FOLDER_NAME;
    use crate::git::worktree::path_holds::PathHolds;

    #[tokio::test]
    async fn repair_lists_only_leftover_copies_that_are_no_longer_held() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let worktrees = scratch.path();
        let project = worktrees.join("app");
        let kept = project.join(REMOVED_WORKTREES_FOLDER_NAME).join("fix-1");
        fs::create_dir_all(&kept).expect("the kept folder is made");
        let in_flight =
            leftover_name(&project.join("fix"), LeftoverKind::Copying).expect("a leftover name");
        let interrupted =
            leftover_name(&kept.join("worktree"), LeftoverKind::Copying).expect("a leftover name");
        let record_aside =
            leftover_name(&project.join("other"), LeftoverKind::Removing).expect("an aside name");
        for folder in [
            &in_flight,
            &interrupted,
            &record_aside,
            &project.join("fix.copying-not-hex"),
        ] {
            fs::create_dir(folder).expect("the folder is made");
        }
        let names = Arc::new(PathHolds::default());
        let hold = names.hold(&in_flight);

        let leftovers = list_leftover_copies(&names, worktrees)
            .await
            .expect("the folders read");
        assert_eq!(leftovers, std::slice::from_ref(&interrupted));

        drop(hold);
        let mut leftovers = list_leftover_copies(&names, worktrees)
            .await
            .expect("the folders read");
        leftovers.sort();
        let mut expected = [in_flight, interrupted];
        expected.sort();
        assert_eq!(leftovers, expected);
    }
}
