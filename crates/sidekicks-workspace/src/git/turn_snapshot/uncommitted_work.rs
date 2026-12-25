//! The put-back of a rebuilt tree's uncommitted work from its captures: the newest capture of a run
//! that worked in the tree, among those whose base is the commit the tree stands on now, written
//! into the tree. A tracked file the capture changed or deleted reads as an unstaged change and a
//! file it added as untracked, since the tree's own index and HEAD stay at its branch; nothing is
//! written into the repository's git folder, the capture's objects reaching git as alternates.
//!
//! - Newest is the newest run first, then its highest epoch, then its latest point, each read from
//!   the capture's ref name, never from a commit date, which ties within a second.
//! - A file the capture left out, over the size bound or unread, keeps its base's entry in the
//!   capture, so it stays as committed; an untracked one it left out is absent and stays so.
//! - A gitlink is never written: an embedded repository is no file the capture holds.
//! - A path the caller keeps is left as it stands, and so is one under a kept folder or a folder
//!   holding a kept path, so a file the person changed in the tree since its checkout is never
//!   written over or removed.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_platforms::{
    NULL_DEVICE_PATH, create_private_folder, os_text_bytes, remove_regular_file,
};
use sidekicks_std::file::remove_tree_awaited;
use sidekicks_std::random_hex::random_hex;

use crate::git::process::{GitCall, GitError, GitRunner, in_folder};
use crate::git::turn_snapshot::capture::INDEX_COPY_GUARDS;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::capture_steps::{
    CaptureStepError, index_lock_path, joined, require_object_id,
};
use crate::git::turn_snapshot::command_capture::{TreeChange, read_tree_changes};
use crate::git::turn_snapshot::refs::{
    SnapshotPosition, USE_REPLACE_REFS_PIN, build_run_snapshot_ref_prefix, parse_snapshot_ref,
};
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::git::turn_snapshot::retention::RunContextKey;
use crate::git::turn_snapshot::service::SCRATCH_INDEX_NAME_BYTES;

/// The captures of one owner for one repository in one mount lineage that may hold a tree's
/// uncommitted work: the runs that worked in the tree, whose snapshot refs sit in the owner's
/// capture folder of that repository and lineage.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct TreeRunCaptures {
    /// The owner's folder, a session's storage folder.
    pub(crate) owner_folder: PathBuf,
    /// The repository's common git folder, as the runs' contexts record it.
    pub(crate) common_folder: PathBuf,
    /// The lineage of the mount the runs' workspace was on, which the capture folder is named for.
    pub(crate) lineage_id: RepoMountId,
    /// The runs.
    pub(crate) runs: Vec<TreeRun>,
}

/// One run that worked in a tree.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct TreeRun {
    /// The key its snapshot refs are named for.
    pub(crate) key: RunContextKey,
    /// Its place among every run that worked in the tree, 0 the newest.
    pub(crate) recency: usize,
}

/// Why a tree's uncommitted work could not be put back; what was written before stays.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UncommittedWorkError {
    /// A capture folder could not be opened, or its scratch index made or named.
    #[error("the capture folder could not be opened")]
    CaptureFolder(#[source] io::Error),
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The capture's changes could not be read.
    #[error(transparent)]
    Changes(#[from] CaptureStepError),
    /// A file the capture deleted could not be removed from the tree.
    #[error("{} could not be removed", path.display())]
    Removal {
        /// The file.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
}

/// Writes into the tree at `tree`, whose HEAD is `head`, the newest capture among `captures` whose
/// base is `head`, run for the project at `place`, and answers whether one was found; none found
/// writes nothing. Each path in `kept`, relative to the tree, is left as it stands. Fails as git or
/// the file system does, leaving what it wrote.
pub(crate) async fn put_back_uncommitted_work(
    git: &GitRunner,
    place: Option<&Place>,
    packing: &CapturePacking,
    tree: &Path,
    head: &str,
    captures: &[TreeRunCaptures],
    kept: &BTreeSet<PathBuf>,
) -> Result<bool, UncommittedWorkError> {
    if let Some(distribution) = crate::wsl::distribution_place(place) {
        let mut captures = captures.to_vec();
        for capture in &mut captures {
            capture.owner_folder =
                sidekicks_platforms::wsl::data_relative(git.spawner(), &capture.owner_folder)
                    .map_err(UncommittedWorkError::CaptureFolder)?;
        }
        let task = super::distribution::Task::Recover {
            tree: tree.into(),
            head: head.into(),
            captures,
            kept: kept.clone(),
        };
        return super::distribution::request(git, distribution, task)
            .await
            .map_err(UncommittedWorkError::CaptureFolder);
    }
    let Some((capture_folder, capture)) =
        find_newest_capture_on(git, place, packing, head, captures).await?
    else {
        return Ok(false);
    };
    let head = require_object_id(head.as_bytes())?;
    let changes = read_tree_changes(git, place, tree, &capture_folder, &head, &capture).await?;
    let mut written = Vec::new();
    for change in &changes {
        match change {
            TreeChange::Deleted { path, .. }
            | TreeChange::Added { path, .. }
            | TreeChange::Modified { path, .. }
            | TreeChange::TypeChanged { path, .. }
                if is_kept(kept, path) => {}
            TreeChange::Deleted { path, before } if !before.is_gitlink() => {
                let root = tree.to_path_buf();
                let relative = path.clone();
                let removal =
                    tokio::task::spawn_blocking(move || remove_regular_file(&root, &relative));
                match joined(removal.await) {
                    Ok(()) => {}
                    Err(failure) if failure.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(UncommittedWorkError::Removal {
                            path: tree.join(path),
                            source,
                        });
                    }
                }
            }
            TreeChange::Added { path, after }
            | TreeChange::Modified { path, after, .. }
            | TreeChange::TypeChanged { path, after, .. }
                if !after.is_gitlink() =>
            {
                written.push(path.as_path());
            }
            TreeChange::Deleted { .. }
            | TreeChange::Added { .. }
            | TreeChange::Modified { .. }
            | TreeChange::TypeChanged { .. } => {}
        }
    }
    if !written.is_empty() {
        write_capture_files(git, place, tree, &capture_folder, &capture, &written).await?;
    }
    Ok(true)
}

// The newest capture in any of `captures`' folders whose one parent is `head`, by its run's recency
// and then its place in the run, with its folder; `None` when no folder holds one.
async fn find_newest_capture_on(
    git: &GitRunner,
    place: Option<&Place>,
    packing: &CapturePacking,
    head: &str,
    captures: &[TreeRunCaptures],
) -> Result<Option<(CaptureFolder, GitObjectId)>, UncommittedWorkError> {
    let mut newest: Option<(CaptureAge, CaptureFolder, GitObjectId)> = None;
    for runs in captures {
        let Some(capture_folder) = CaptureFolder::open_existing(
            packing,
            &runs.owner_folder,
            &runs.common_folder,
            runs.lineage_id,
        )
        .await
        .map_err(UncommittedWorkError::CaptureFolder)?
        else {
            continue;
        };
        // Each run's prefix ends in its slash, so a run never matches another run's refs.
        let prefixes: Vec<String> = runs
            .runs
            .iter()
            .map(|run| build_run_snapshot_ref_prefix(run.key))
            .collect();
        // A ref name holds no space, so the name and the commit split off first.
        let mut arguments = vec![
            "for-each-ref",
            "--format=%(refname) %(objectname) %(parent)",
        ];
        arguments.extend(prefixes.iter().map(String::as_str));
        let listing = in_git_folder(
            capture_folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &arguments,
        );
        let output = git.run(place, GitCall::read(listing)).await?;
        let found = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let (name, commit, parent) = (fields.next()?, fields.next()?, fields.next()?);
                if parent != head || fields.next().is_some() {
                    return None;
                }
                let parsed = parse_snapshot_ref(name)?;
                let run = runs.runs.iter().find(|run| run.key == parsed.run_key)?;
                Some((
                    CaptureAge {
                        recency: Reverse(run.recency),
                        position: parsed.position,
                    },
                    commit.to_owned(),
                ))
            })
            .max_by_key(|(age, _)| *age);
        if let Some((age, commit)) = found
            && newest
                .as_ref()
                .is_none_or(|(newest_age, ..)| age > *newest_age)
        {
            let commit = require_object_id(commit.as_bytes())?;
            newest = Some((age, capture_folder, commit));
        }
    }
    Ok(newest.map(|(_, capture_folder, commit)| (capture_folder, commit)))
}

// How new a capture is, greater newer: its run's recency, then its place in the run.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CaptureAge {
    recency: Reverse<usize>,
    position: SnapshotPosition,
}

// Writes each of `paths` from `capture` into the tree at `tree` through a scratch index in the
// capture folder, which is removed after, so the tree's own index is never touched. Conversion is
// pinned as the capture staged the files, so the bytes come back as they were.
async fn write_capture_files(
    git: &GitRunner,
    place: Option<&Place>,
    tree: &Path,
    capture_folder: &CaptureFolder,
    capture: &GitObjectId,
    paths: &[&Path],
) -> Result<(), UncommittedWorkError> {
    let indexes = capture_folder.indexes_folder();
    joined(tokio::task::spawn_blocking(move || create_private_folder(&indexes)).await)
        .map_err(UncommittedWorkError::CaptureFolder)?;
    let name = random_hex(SCRATCH_INDEX_NAME_BYTES)
        .map_err(|failure| UncommittedWorkError::CaptureFolder(io::Error::other(failure)))?;
    let scratch_index = capture_folder.scratch_index(&name);
    let mut listing = Vec::new();
    for path in paths {
        listing.extend_from_slice(
            &os_text_bytes(path.as_os_str()).map_err(UncommittedWorkError::CaptureFolder)?,
        );
        listing.push(0);
    }
    let written = stage_and_check_out(
        git,
        place,
        tree,
        capture_folder,
        capture,
        &scratch_index,
        listing,
    )
    .await;
    // Never outlives the put-back, nor does the lock a git ended mid-write leaves beside it; a
    // failed removal is logged, and the sweep of scratch indexes takes it later.
    for removal_path in [index_lock_path(&scratch_index), scratch_index] {
        if let Err(failure) = remove_tree_awaited(&removal_path).await {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                path = %removal_path.display(),
                "a put-back's scratch index could not be removed"
            );
        }
    }
    written
}

// `read-tree` of the capture into the scratch index, then `checkout-index` of the listed paths from
// it into the tree.
async fn stage_and_check_out(
    git: &GitRunner,
    place: Option<&Place>,
    tree: &Path,
    capture_folder: &CaptureFolder,
    capture: &GitObjectId,
    scratch_index: &Path,
    listing: Vec<u8>,
) -> Result<(), UncommittedWorkError> {
    let read_tree = ["read-tree", capture.as_str()];
    git.run(
        place,
        on_scratch_index(tree, capture_folder, scratch_index, &read_tree),
    )
    .await?;
    let attributes_file = format!("core.attributesFile={NULL_DEVICE_PATH}");
    let check_out = [
        "-c",
        "core.autocrlf=false",
        "-c",
        attributes_file.as_str(),
        "checkout-index",
        "--force",
        "-z",
        "--stdin",
    ];
    let call = on_scratch_index(tree, capture_folder, scratch_index, &check_out)
        .with_environment("GIT_ATTR_NOSYSTEM", "1")
        .with_input(listing);
    git.run(place, call).await?;
    Ok(())
}

// A git call of `arguments` in the tree at `tree` on the scratch index `scratch_index`, the index
// guards set and the capture folder's objects attached. Both the tree and the blobs must
// resolve to the objects the capture recorded.
fn on_scratch_index(
    tree: &Path,
    capture_folder: &CaptureFolder,
    scratch_index: &Path,
    arguments: &[&str],
) -> GitCall {
    let mut arguments_with_guards: Vec<OsString> = INDEX_COPY_GUARDS
        .iter()
        .chain(&USE_REPLACE_REFS_PIN)
        .map(OsString::from)
        .collect();
    arguments_with_guards.extend(in_folder(tree, arguments));
    let mut call =
        GitCall::read(arguments_with_guards).with_environment("GIT_INDEX_FILE", scratch_index);
    for (name, value) in capture_folder.read_environment() {
        call = call.with_environment(name, value);
    }
    call
}

// Whether `path` is kept: it or a folder above it is in `kept`, or a kept path sits below it.
// Paths order by their components, so the first kept path after `path` is below it if any is.
fn is_kept(kept: &BTreeSet<PathBuf>, path: &Path) -> bool {
    path.ancestors().any(|folder| kept.contains(folder))
        || kept
            .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
            .next()
            .is_some_and(|after| after.starts_with(path))
}
