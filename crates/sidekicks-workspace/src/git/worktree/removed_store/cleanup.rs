//! Cleanup of a listed copy. The worker keeps its row lock until all filesystem work
//! settles, even if the caller stops waiting in the middle of a removal.

use std::sync::Arc;

use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_std::mutex_lock::lock;

use super::{
    HeldWorkSubject, RemovedWorktreeRow, RemovedWorktreeStore, RemovedWorktreeStoreError, at,
    common_folder_of_kept, copies, log_landed_late,
};
use crate::git::worktree::stale_record::RecordRetirement;
use crate::git::worktree::tree_records::try_hold_records_in;

impl RemovedWorktreeStore {
    async fn with_available_copy<T, F>(
        self: &Arc<Self>,
        id: RemovedWorktreeId,
        operation: &'static str,
        skipped: T,
        work: impl FnOnce(Arc<Self>, RemovedWorktreeRow) -> F + Send + 'static,
    ) -> Result<T, RemovedWorktreeStoreError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, RemovedWorktreeStoreError>> + Send + 'static,
    {
        let store = Arc::clone(self);
        self.deps
            .kept_copy_lock
            .run_held(
                id,
                async move {
                    let Some(kept) = store.find_row(id).await? else {
                        return Ok(skipped);
                    };
                    if !copies::is_available(&store.deps.git, kept.place.as_ref()) {
                        return Ok(skipped);
                    }
                    work(store, kept).await
                },
                log_landed_late(operation, HeldWorkSubject::KeptCopy(id)),
            )
            .await?
    }

    /// Undoes a put-back of this kept copy a crash cut short, under the copy's lock, so the copy
    /// stands whole again, and clears its mark; answers whether there was one. A failure keeps the
    /// mark for the next try.
    pub(crate) async fn finish_interrupted_put_back(
        self: &Arc<Self>,
        removed_worktree_id: RemovedWorktreeId,
    ) -> Result<bool, RemovedWorktreeStoreError> {
        self.with_available_copy(
            removed_worktree_id,
            "undoing an interrupted put-back",
            false,
            |store, kept| async move { store.undo_interrupted_put_back(&kept).await },
        )
        .await
    }

    /// Removes a kept copy's old tree record when it is still the copy's own, under the copy's
    /// lock, so git never counts it a duplicate of a tree put back, then the names a put-back cut
    /// short before its mark left. Remember only finished cleanups. A busy repository,
    /// a claim, an interrupted cleanup or a failure gets another look on the next pass.
    /// Fails as the removal does.
    pub(crate) async fn remove_stale_record_of(
        self: &Arc<Self>,
        removed_worktree_id: RemovedWorktreeId,
    ) -> Result<(), RemovedWorktreeStoreError> {
        if lock(&self.stale_record_checked_ids).contains(&removed_worktree_id) {
            return Ok(());
        }
        self.with_available_copy(
            removed_worktree_id,
            "removing a stale Git record",
            (),
            move |store, kept| async move {
                // An add can hold the records across a checkout hook. Defer a busy
                // repository to the next pass without waiting under the copy's lock.
                let common_folder = common_folder_of_kept(&kept)?;
                let Some(records_hold) =
                    try_hold_records_in(&store.deps.git, kept.place.as_ref(), common_folder)
                        .await
                        .map_err(|failure| {
                            RemovedWorktreeStoreError::failed(at(common_folder)(failure))
                        })?
                else {
                    return Ok(());
                };
                let result = store
                    .remove_stale_record(&kept, &records_hold, true)
                    .await?;
                if matches!(
                    result,
                    RecordRetirement::Removed | RecordRetirement::Settled
                ) && kept.put_back_mark.is_none()
                {
                    lock(&store.stale_record_checked_ids).insert(removed_worktree_id);
                }
                Ok(())
            },
        )
        .await
    }

    /// Deletes what is left of the kept copy of a tree put back, its pins, its folder and its row,
    /// under the copy's lock, once the tree put back stands sound or has gone through its own
    /// removal. A failure, or a live tree that is not sound, keeps the copy for the next cleanup.
    pub(crate) async fn delete_restored_copy(
        self: &Arc<Self>,
        removed_worktree_id: RemovedWorktreeId,
    ) -> Result<(), RemovedWorktreeStoreError> {
        self.with_available_copy(
            removed_worktree_id,
            "deleting a restored copy",
            (),
            |store, kept| async move {
                let Some(restored) = kept.restored_worktree_id else {
                    return Ok(());
                };
                if let Some((_, unsound)) = store.find_unsound_restored_tree(restored).await? {
                    return Err(RemovedWorktreeStoreError::failed(unsound));
                }
                store.delete_kept(&kept).await
            },
        )
        .await
    }
}
