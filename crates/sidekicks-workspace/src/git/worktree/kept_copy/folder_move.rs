//! A kept tree moves by rename or by copy to a private sibling on another volume.
//! [`stage_name`] identifies the kept row for an interrupted copy. The sweep
//! skips live holds and requires that row's claim on the stage and its parent.

use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, entry_identity, is_held_file_error,
    rename_without_replacing,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::tree_copy::{
    TreeCopyError, TreeCopyFollower, TreeCopyPolicy, copy_tree_beneath,
};
use sidekicks_std::mutex_lock::lock;
use tokio::task::JoinError;

use super::KEPT_TREE_ENTRY;
use super::identity::{ChildFolderIdentity, CopyIdentity};
use crate::git::process::GitError;
use crate::git::worktree::copy_progress::{WorktreeCopiesUnderWay, WorktreeCopyReport};
use crate::git::worktree::folder_names::read_folder_names;
use crate::git::worktree::leftover_name::{LeftoverKind, is_leftover_name};
use crate::git::worktree::naming::REMOVED_WORKTREES_FOLDER_NAME;
use crate::git::worktree::path_holds::{PathHold, PathHolds};
use crate::git::worktree::removed_store::is_kept_folder;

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

/// An unpublished copy held from exclusive creation through rename or discard.
pub(super) struct HeldLeftover {
    /// The temporary name, beside the final one.
    pub(super) path: PathBuf,
    selected: Option<(DirectoryIdentity, HeldFolder)>,
    _hold: PathHold,
}

impl HeldLeftover {
    async fn remove(self) -> io::Result<()> {
        let Some((identity, held)) = self.selected else {
            // The exclusive creation never selected a folder. A competing
            // creation or an occupant of this name cannot be discarded.
            return Ok(());
        };
        tokio::task::spawn_blocking(move || {
            let _hold = self._hold;
            held.require_identity(&self.path, identity)?;
            held.remove_tree(&self.path, None)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Removes a failed copy, preserving the original error and any cleanup failure.
    pub(super) async fn discard(self, failure: FolderCopyError) -> FolderMoveError {
        let cleanup_failures = self.remove().await.err().into_iter().collect();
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
    /// Git could not refresh the staged index against the private copy.
    #[error("the copied tree's index could not be refreshed")]
    Refresh(#[source] GitError),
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

async fn folder_at(path: &Path) -> Result<EntryIdentity, FolderMoveError> {
    sidekicks_std::file::bounded_read::read_within_ceiling(path, super::identity::folder_identity)
        .await
        .map_err(FolderMoveError::Rename)
}

/// Transfers the verified folder to an unused name. A copy keeps the original
/// and takes its new name only once the copy is complete. Returns the landed
/// identity for the caller's registration. Fails on replacement or a failed copy.
pub(in super::super) async fn rename_or_copy_folder(
    tools: FolderMoveTools<'_>,
    from: &Path,
    to: &Path,
    copy: WorktreeCopy,
    expected: EntryIdentity,
    reserve: impl FnOnce(ChildFolderIdentity) -> io::Result<()> + Send + 'static,
    authorize_copy: impl AsyncFnOnce(&Path, EntryIdentity) -> Result<(), FolderCopyError>,
) -> Result<(FolderPlacement, EntryIdentity), FolderMoveError> {
    if did_rename(take_folder_name(from, to, expected).await)? {
        return Ok((FolderPlacement::Renamed, expected));
    }
    let WorktreeCopy::PuttingBack {
        removed_worktree_id,
        ..
    } = copy
    else {
        return Err(FolderMoveError::Rename(io::ErrorKind::InvalidInput.into()));
    };
    let (staged, ()) = prepare_copy(tools, from, to, copy, removed_worktree_id, reserve).await?;
    let (identity, _) = *staged
        .selected
        .as_ref()
        .ok_or_else(|| FolderMoveError::Rename(io::ErrorKind::InvalidData.into()))?;
    if let Err(error) = authorize_copy(&staged.path, identity.identity).await {
        return Err(staged.discard(error).await);
    }
    if folder_at(from).await? != expected {
        return Err(FolderMoveError::Rename(io::Error::other(
            "the source folder changed",
        )));
    }
    if let Err(error) = take_folder_name(&staged.path, to, identity.identity).await {
        return Err(staged.discard(FolderCopyError::Place(error)).await);
    }
    Ok((FolderPlacement::Copied, identity.identity))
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

/// The suffix names a kept row. The name alone is never deletion authority.
pub(super) fn stage_name(id: RemovedWorktreeId) -> String {
    format!(
        "{KEPT_TREE_ENTRY}.copying-{}",
        uuid::Uuid::from(id).simple()
    )
}

/// Resolve a candidate on its own disk. Require the exact stage recorded
/// in the corresponding kept directory. Fails on a changed or ambiguous claim.
pub(crate) async fn remove_interrupted_copy(
    names: &Arc<PathHolds>,
    root: &Path,
    path: &Path,
) -> io::Result<()> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    if !is_leftover_name(name.as_ref(), Some(KEPT_TREE_ENTRY), LeftoverKind::Copying) {
        return Ok(());
    }
    let Some(id) = name
        .rsplit_once('-')
        .and_then(|(_, suffix)| uuid::Uuid::parse_str(suffix).ok())
        .and_then(|id| RemovedWorktreeId::try_from(id).ok())
    else {
        return Ok(());
    };
    let suffix = format!("-{id}");
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let kept = if is_kept_folder(root, parent) {
        parent.to_owned()
    } else if parent.parent() == Some(root)
        && parent
            .file_name()
            .is_some_and(|part| !part.to_string_lossy().starts_with('.'))
    {
        let removed = parent.join(REMOVED_WORKTREES_FOLDER_NAME);
        let mut candidates = read_folder_names(&removed)
            .await?
            .into_iter()
            .filter(|name| name.to_string_lossy().ends_with(&suffix));
        let Some(candidate) = candidates.next() else {
            return Ok(());
        };
        if candidates.next().is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        removed.join(candidate)
    } else {
        return Ok(());
    };
    if !kept
        .file_name()
        .is_some_and(|part| part.to_string_lossy().ends_with(&suffix))
        || names.is_held(path)
    {
        return Ok(());
    }
    let names = Arc::clone(names);
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let claim = CopyIdentity::read(&kept, id)?;
        if names.is_held(&path) {
            return Ok(());
        }
        claim.remove_stage(&kept, &path)
    })
    .await
    .map_err(io::Error::other)?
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
pub(super) async fn prepare_copy<Proof: Send + 'static>(
    tools: FolderMoveTools<'_>,
    from: &Path,
    to: &Path,
    copy: WorktreeCopy,
    id: RemovedWorktreeId,
    reserve: impl FnOnce(ChildFolderIdentity) -> io::Result<Proof> + Send + 'static,
) -> Result<(HeldLeftover, Proof), FolderMoveError> {
    let path = to.with_file_name(stage_name(id));
    let mut staged = HeldLeftover {
        _hold: tools.names_in_use.hold(&path),
        path,
        selected: None,
    };
    let in_flight: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let report = begin_report(tools.copies, from, copy, Arc::clone(&in_flight)).await;
    let follower = CopyProgress { report, in_flight };
    let (from, copy_folder) = (from.to_path_buf(), staged.path.clone());
    // The worker retains the original hold even if the caller leaves.
    let (staged, copied) = tokio::task::spawn_blocking(move || {
        let mut reserve = Some(reserve);
        let mut proof = None;
        let result = copy_tree_beneath(
            (from.parent().expect("a checkout has a parent"), &from),
            (
                copy_folder.parent().expect("a staged name has a parent"),
                &copy_folder,
            ),
            TreeCopyPolicy::IntoEmpty,
            Some(&follower),
            Some(&mut |held| {
                let selected = ChildFolderIdentity::read(&copy_folder)?;
                let held_stage = HeldFolder::open_stored(&copy_folder, &copy_folder)?;
                held.require_identity(&copy_folder, selected.folder)?;
                held_stage.require_identity(&copy_folder, selected.folder)?;
                staged.selected = Some((selected.folder, held_stage));
                let save = reserve.take().ok_or(io::ErrorKind::InvalidInput)?;
                proof = Some(save(selected)?);
                Ok(())
            }),
        );
        (
            staged,
            result.map_err(FolderCopyError::Copy).and_then(|()| {
                proof
                    .ok_or_else(|| FolderCopyError::Verification(io::ErrorKind::InvalidData.into()))
            }),
        )
    })
    .await
    .map_err(|error| {
        CleanupFailures::new(
            FolderCopyError::Interrupted(error),
            Vec::new(),
            "copying the folder",
        )
    })?;
    match copied {
        Ok(proof) => Ok((staged, proof)),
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
