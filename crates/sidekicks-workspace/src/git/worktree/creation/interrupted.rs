//! Recovery of a creation cut short before it reached ready. Only a verified
//! registration permits removing the tree and its branch. An earlier interruption
//! can leave a complete but unverified checkout, a partial record or a different
//! occupant. The failed row keeps its location and Git keeps the checkout visible.

use std::error::Error;
use std::path::Path;
use std::sync::LazyLock;

use notify::Watcher;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::{WorktreeCreationError, WorktreeCreator, disk, mark_failed_statement};
use crate::git::worktree::rows::CreationBase;
use crate::git::worktree::service::{RecordRetirementOptions, WorktreeServiceError};

static SELECT_CREATING_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, creation_base FROM worktrees WHERE state = '{}'",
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
                        .query_map([], |row| {
                            Ok((
                                text_column(row, 0, |text| WorktreeId::new(&text))?,
                                optional_text_column(row, 1, |text| {
                                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                                })?,
                            ))
                        })?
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
        *self.interrupted.lock().await = worktree_ids;
        self.retry_interrupted_creations().await
    }

    /// Retries only the rows observed at startup. A creation started while
    /// serving requests cannot join the list. A sleeping guest stays asleep.
    /// Reports a failed read or cleanup per worktree for the next pass.
    pub async fn retry_interrupted_creations(&self) -> InterruptedCreationRepair {
        let mut repair = InterruptedCreationRepair::default();
        let mut pending = self.interrupted.lock().await;
        let mut index = 0;
        while let Some((worktree_id, base)) = pending.get(index) {
            let worktree_id = *worktree_id;
            let failures = self
                .settle_interrupted_creation(&worktree_id, base.as_ref())
                .await;
            if failures.is_empty() {
                repair.settled_worktree_ids.push(worktree_id);
                pending.swap_remove(index);
            } else {
                index += 1;
            }
            repair.failures.extend(
                failures
                    .into_iter()
                    .map(|cause| InterruptedCreationFailure::Worktree { worktree_id, cause }),
            );
        }
        repair
    }

    // A creation without a registration must never enter the cleanup sweep.
    async fn settle_interrupted_creation(
        &self,
        worktree_id: &WorktreeId,
        base: Option<&CreationBase>,
    ) -> Vec<Box<dyn Error + Send + Sync>> {
        // A durable transfer resumes or cancels its own pending checkout.
        if base.is_some_and(|base| base.transfer) {
            return Vec::new();
        }
        let worktrees = &self.deps.worktrees;
        let row = match worktrees.require_worktree(worktree_id).await {
            Ok(row) => row,
            Err(failure) => return vec![failure.into()],
        };
        if row.state != WorktreeState::Creating {
            return Vec::new();
        }
        let (Some(registration), Some(base)) = (&row.registration, base) else {
            tracing::warn!(
                %worktree_id,
                "an interrupted worktree add had no registration, so its files were left in place"
            );
            return self.mark_row_failed(worktree_id).await;
        };
        let mount = match worktrees.require_attached_mount(&row.repo_mount_id).await {
            Ok(mount) if mount.place == row.place => mount,
            Ok(_) | Err(WorktreeServiceError::MountRefused(_)) => {
                return self.mark_row_failed(worktree_id).await;
            }
            Err(failure) => return vec![failure.into()],
        };
        let folder = Path::new(row.fs_root.as_str());
        match disk::settle(
            &self.deps.git,
            mount,
            folder,
            registration,
            row.branch_name.as_str(),
            base,
        )
        .await
        {
            Ok(Some(false)) => {}
            Ok(Some(true)) => return self.mark_row_failed(worktree_id).await,
            // A sleeping guest or a failed read says nothing about whether
            // removal succeeded. Keep the registration for a later pass.
            Ok(None) => {
                return vec![
                    std::io::Error::other("the worktree's distribution is not running").into(),
                ];
            }
            Err(error) => return vec![error.into()],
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
