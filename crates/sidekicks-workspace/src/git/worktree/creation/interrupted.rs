//! Settling the trees a stop cut off between their row and `ready`. The row is written before git
//! runs, so it names every tree git began, and a stop may also leave one git never began or only
//! began. Such a `creating` row holds its branch under the active-branch index and no sweep reads
//! it. A tree a record of the repository names at the row's folder, one git left locked or without
//! its `.git` included, is undone as a failed creation is: its folder and record removed, the
//! branch its creation made deleted, then the row marked `failed`, and the row stays `creating`
//! for the next start when the removal fails. git makes the folder after its record's lock and
//! before the record names it, so an add killed between is undone the same way through the record
//! it was adding, its folder removed only while empty. Any other folder at the row's path is no
//! tree this creation made, so it stays, and the row is marked `failed`, which no sweep reads; so
//! is a row more than one record can be the add's of, which touches none. A row whose folder is
//! gone, or whose mount is no longer attached, is retired, so the sweep settles it; for a folder
//! gone from an attached mount, git's records naming it are removed first, since no sweep reads a
//! record of a missing folder, and so are the record an add killed before the folder was adding
//! and the branch that add made, which no retirement removes. With no such record, the branch
//! `-b` made before git's lock goes while it still names its base and no tree has it checked out.
//! The row stays `creating` for the next start when any of these cannot be removed.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::disk::{find_record_being_added, has_record_naming};
use super::undo::{
    delete_branch_left_at_base, delete_new_branch, remove_tree_being_added,
    remove_tree_without_git, remove_unrecorded_tree,
};
use super::{WorktreeCreationError, WorktreeCreator, mark_failed_statement};
use crate::git::process::read_git_common_folder;
use crate::git::worktree::service::{RecordRetirementOptions, WorktreeServiceError};
use crate::git::worktree::tree_records::RecordBeingAdded;

static SELECT_CREATING_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM worktrees WHERE state = '{}'",
        <&'static str>::from(WorktreeState::Creating)
    )
});

/// What one pass over the creations a stop cut off did; its failures stay for the next start.
#[derive(Debug, Default)]
pub struct InterruptedCreationRepair {
    /// The trees whose `creating` row was settled.
    pub settled_worktree_ids: Vec<WorktreeId>,
    /// Each step that failed, in the pass's order.
    pub failures: Vec<InterruptedCreationFailure>,
}

/// One step of settling the creations a stop cut off that failed.
#[derive(Debug, thiserror::Error)]
pub enum InterruptedCreationFailure {
    /// The `creating` rows could not be listed.
    #[error("the worktrees a stop left mid-creation could not be listed")]
    Listing(#[source] WorktreeCreationError),
    /// A step of settling one tree failed; the steps after it still ran.
    #[error("the worktree {worktree_id} a stop left mid-creation could not be settled")]
    Worktree {
        /// The tree.
        worktree_id: WorktreeId,
        /// Why.
        #[source]
        cause: Box<dyn Error + Send + Sync>,
    },
}

impl<W: Watcher + Send + 'static> WorktreeCreator<W> {
    /// Settles every `creating` row, as the module describes. Runs once at the daemon's start,
    /// before any creation, since a creation under way holds a `creating` row too. Each tree's
    /// failure is kept and stops no other.
    pub async fn finish_interrupted_creations(&self) -> InterruptedCreationRepair {
        let mut repair = InterruptedCreationRepair::default();
        let listed = self
            .deps
            .reads
            .read(ReadLength::Short, |connection| {
                Ok::<_, WorktreeCreationError>(
                    connection
                        .prepare_cached(SELECT_CREATING_WORKTREES_SQL.as_str())?
                        .query_map([], |row| text_column(row, 0, |text| WorktreeId::new(&text)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                )
            })
            .await;
        let worktree_ids = match listed {
            Ok(worktree_ids) => worktree_ids,
            Err(failure) => {
                repair
                    .failures
                    .push(InterruptedCreationFailure::Listing(failure));
                return repair;
            }
        };
        for worktree_id in worktree_ids {
            let failures = self.settle_interrupted_creation(&worktree_id).await;
            if failures.is_empty() {
                repair.settled_worktree_ids.push(worktree_id);
            }
            repair.failures.extend(
                failures
                    .into_iter()
                    .map(|cause| InterruptedCreationFailure::Worktree { worktree_id, cause }),
            );
        }
        repair
    }

    // Undoes the tree of one `creating` row while a record of its repository names it on an
    // attached mount, or the one record git was adding for it is left, marks the row `failed`
    // where any other folder stands there or several records can be the add's, and otherwise
    // retires the row, once the records of a folder gone from an attached mount, the one being
    // added among them, and that add's branch are removed; answers each step's failure.
    async fn settle_interrupted_creation(
        &self,
        worktree_id: &WorktreeId,
    ) -> Vec<Box<dyn Error + Send + Sync>> {
        let worktrees = &self.deps.worktrees;
        let (row, place) = match worktrees.require_worktree_at_place(worktree_id).await {
            Ok(row) => row,
            Err(failure) => return vec![failure.into()],
        };
        // Checking out an existing branch records it as its own base. The tree belongs
        // to this creation but that branch predates it.
        let created_branch = row.branch_name != row.base_ref;
        let folder = PathBuf::from(row.fs_root.as_str());
        let is_present = match crate::wsl::entry_kind(&self.deps.git, place.as_ref(), &folder)
            .await
            .map(|kind| kind.is_some())
        {
            Ok(is_present) => is_present,
            Err(failure) => return vec![failure.into()],
        };
        let mount = match worktrees.require_attached_mount(&row.repo_mount_id).await {
            Ok(mount) => Some(mount),
            Err(WorktreeServiceError::MountRefused(_)) => None,
            Err(failure) => return vec![failure.into()],
        };
        if is_present && let Some(mount) = &mount {
            let place = mount.place.as_ref();
            let repository = Path::new(mount.canonical_root.as_str());
            let common_folder =
                match read_git_common_folder(&self.deps.git, place, repository, None).await {
                    Ok(common_folder) => common_folder,
                    Err(failure) => return vec![failure.into()],
                };
            let is_named =
                match has_record_naming(&self.deps.git, place, &common_folder, &folder).await {
                    Ok(is_named) => is_named,
                    Err(failure) => return vec![failure.into()],
                };
            let being_added = if is_named {
                RecordBeingAdded::Absent
            } else {
                match find_record_being_added(&self.deps.git, place, &common_folder, &folder).await
                {
                    Ok(being_added) => being_added,
                    Err(failure) => return vec![failure.into()],
                }
            };
            let mut failures = match &being_added {
                RecordBeingAdded::Found(record_folder) => {
                    remove_tree_being_added(&self.deps.git, place, &folder, record_folder).await
                }
                RecordBeingAdded::Absent if is_named => {
                    remove_unrecorded_tree(&self.deps.git, place, repository, &folder).await
                }
                // Where several records can be the add's, none is known to be, so none is touched.
                RecordBeingAdded::Absent | RecordBeingAdded::Several => {
                    return self.mark_row_failed(worktree_id).await;
                }
            };
            if created_branch {
                failures.extend(
                    delete_new_branch(&self.deps.git, place, repository, row.branch_name.as_str())
                        .await,
                );
            }
            if !failures.is_empty() {
                return failures;
            }
            return self.mark_row_failed(worktree_id).await;
        }
        // The records go first: a row retired before them would leave no `creating` row for the
        // next start to retry a failed removal from.
        if let Some(mount) = &mount {
            let place = mount.place.as_ref();
            let repository = Path::new(mount.canonical_root.as_str());
            if let Err(record_failures) =
                remove_tree_without_git(&self.deps.git, place, repository, &folder).await
            {
                return record_failures;
            }
            let common_folder =
                match read_git_common_folder(&self.deps.git, place, repository, None).await {
                    Ok(common_folder) => common_folder,
                    Err(failure) => return vec![failure.into()],
                };
            let being_added =
                match find_record_being_added(&self.deps.git, place, &common_folder, &folder).await
                {
                    Ok(being_added) => being_added,
                    Err(failure) => return vec![failure.into()],
                };
            let failures = match &being_added {
                RecordBeingAdded::Found(record_folder) => {
                    let mut failures =
                        remove_tree_being_added(&self.deps.git, place, &folder, record_folder)
                            .await;
                    if created_branch {
                        failures.extend(
                            delete_new_branch(
                                &self.deps.git,
                                place,
                                repository,
                                row.branch_name.as_str(),
                            )
                            .await,
                        );
                    }
                    failures
                }
                RecordBeingAdded::Absent if !created_branch => Vec::new(),
                // git makes the `-b` branch before the record, so a kill between leaves the branch
                // alone, which goes while it still names its base.
                RecordBeingAdded::Absent => {
                    delete_branch_left_at_base(
                        &self.deps.git,
                        place,
                        repository,
                        row.branch_name.as_str(),
                        row.base_ref.as_str(),
                    )
                    .await
                }
                RecordBeingAdded::Several => return self.mark_row_failed(worktree_id).await,
            };
            if !failures.is_empty() {
                return failures;
            }
        }
        worktrees
            .record_retirement(&row, RecordRetirementOptions::default())
            .await
            .err()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    // Marks the row of `worktree_id` `failed`; answers the write's failure.
    async fn mark_row_failed(&self, worktree_id: &WorktreeId) -> Vec<Box<dyn Error + Send + Sync>> {
        self.deps
            .writer
            .write(vec![mark_failed_statement(worktree_id)])
            .await
            .err()
            .into_iter()
            .map(Into::into)
            .collect()
    }
}
