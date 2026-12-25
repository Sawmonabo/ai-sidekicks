//! The discards a crash cut short: kept copies whose row has no `removed_at` yet, each with the
//! live tree it was moving while that tree's row is still live, for the daemon's start to finish
//! or undo.

use std::path::PathBuf;
use std::sync::LazyLock;

use rusqlite::{Connection, Row};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::{RemovedWorktreeId, WorktreeId, WorktreeState};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, place_column, text_column,
};

use crate::git::worktree::rows::{WorktreeRow, standing_worktree_state_predicate};
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};
use crate::row_guards::COMMON_DIR_METADATA_PATH;

/// The statements `read_unfinished_discards` runs: the one listing read.
pub const UNFINISHED_DISCARD_STATEMENT_CAPACITY: usize = 1;

static SELECT_UNFINISHED_SQL: LazyLock<String> = LazyLock::new(|| {
    let standing = standing_worktree_state_predicate("tree");
    format!(
        "SELECT kept.id, kept.mount_id, kept.original_path, kept.kept_path,
       kept.record_folder, json_extract(repo_mounts.metadata, '{COMMON_DIR_METADATA_PATH}'),
       CASE WHEN {standing} THEN tree.id END, tree.created_by_session_id, tree.branch_name,
       tree.base_ref, tree.state, repo_mounts.place, tree.git_registration, kept.original_worktree_id
  FROM removed_worktrees AS kept
  JOIN repo_mounts ON repo_mounts.id = kept.mount_id
  LEFT JOIN worktrees AS tree
    ON tree.id = kept.original_worktree_id
   AND tree.repo_mount_id = kept.mount_id
   AND tree.fs_root = kept.original_path AND tree.cleaned_at IS NULL
   AND ({standing} OR tree.state = '{}') AND repo_mounts.state = '{}'
 WHERE kept.removed_at IS NULL
 ORDER BY kept.id",
        <&'static str>::from(WorktreeState::Retired),
        <&'static str>::from(RepoMountState::Attached),
    )
});

/// A kept copy whose discard a crash cut short, and the tree it was moving while still live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnfinishedKeptWorktree {
    /// The kept copy.
    pub(crate) removed_worktree_id: RemovedWorktreeId,
    /// The exact tree that started this discard, including after it retired.
    pub(crate) original_worktree_id: WorktreeId,
    /// The mount on which the removal began.
    pub(crate) mount_id: RepoMountId,
    /// Where the tree lived.
    pub(crate) original_path: FilesystemPath,
    /// The kept folder under the project's `.removed/`.
    pub(crate) kept_folder: FilesystemPath,
    /// The exact row's record on this mount, including for a retired tree kept aside.
    pub(crate) registered: Option<RegisteredWorktree>,
    /// Where the repository is, for its git calls; absent on macOS and Linux.
    pub(crate) place: Option<Place>,
    /// Git's record of the tree as git named it, written with what the copy records just before
    /// the tree moves; `None` until then.
    pub(crate) record_folder: Option<FilesystemPath>,
    /// The original tree's row while it still lives at this path. A new claimant is unrelated.
    pub(crate) worktree: Option<WorktreeRow>,
}

/// Every discard a crash cut short, in kept-copy id order, read afresh on `reader`, the daemon's
/// read-only connection. Fails with SQLite's error, or with a conversion failure when a stored
/// value does not read as its type.
pub(crate) fn read_unfinished_discards(
    reader: &Connection,
) -> rusqlite::Result<Vec<UnfinishedKeptWorktree>> {
    reader
        .prepare_cached(&SELECT_UNFINISHED_SQL)?
        .query_map([], unfinished_kept_worktree_of)?
        .collect()
}

fn unfinished_kept_worktree_of(row: &Row<'_>) -> rusqlite::Result<UnfinishedKeptWorktree> {
    let original_path = text_column(row, 2, FilesystemPath::new)?;
    let mount_id = text_column(row, 1, |text| RepoMountId::new(&text))?;
    let registration = optional_text_column(row, 12, TreeRegistration::parse)?;
    let place = place_column(row, 11)?;
    Ok(UnfinishedKeptWorktree {
        removed_worktree_id: text_column(row, 0, |text| RemovedWorktreeId::new(&text))?,
        kept_folder: text_column(row, 3, FilesystemPath::new)?,
        original_worktree_id: text_column(row, 13, |text| WorktreeId::new(&text))?,
        registered: row
            .get::<_, Option<String>>(5)?
            .zip(registration.clone())
            .map(|(common, registration)| RegisteredWorktree {
                common: PathBuf::from(common),
                registration,
            }),
        record_folder: optional_text_column(row, 4, FilesystemPath::new)?,
        worktree: live_tree_of(row, mount_id, &original_path, place.clone(), registration)?,
        place,
        mount_id,
        original_path,
    })
}

// The live tree the left join found at the kept copy's original folder `fs_root`, `None` when it
// found none.
fn live_tree_of(
    row: &Row<'_>,
    repo_mount_id: RepoMountId,
    fs_root: &FilesystemPath,
    place: Option<Place>,
    registration: Option<TreeRegistration>,
) -> rusqlite::Result<Option<WorktreeRow>> {
    let (Some(id), Some(created_by_session_id), Some(branch_name), Some(base_ref), Some(state)) = (
        optional_text_column(row, 6, |text| WorktreeId::new(&text))?,
        optional_text_column(row, 7, |text| SessionId::new(&text))?,
        optional_text_column(row, 8, GitRefName::new)?,
        optional_text_column(row, 9, GitRefName::new)?,
        optional_text_column(row, 10, closed_word)?,
    ) else {
        return Ok(None);
    };
    Ok(Some(WorktreeRow {
        id,
        repo_mount_id,
        created_by_session_id,
        branch_name,
        base_ref,
        fs_root: fs_root.clone(),
        state,
        place,
        registration,
    }))
}
