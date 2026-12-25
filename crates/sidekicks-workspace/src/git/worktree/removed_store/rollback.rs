//! The database half of returning a tree to its previous slot. The old proof
//! stays authoritative until the new checkout has been independently verified.

use std::io;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::{RemovedWorktreeId, WorktreeState};

use super::rows::return_checkout_statement;
use super::{PendingKeptCopy, RemovedWorktreeStore};
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};

/// The database owner or the guest's request channel to it.
pub(crate) trait ReturnRegistration: Sync {
    /// Commits the new checkout before its publication. Fails if the pending
    /// row, attachment, registration or Git record changed.
    fn renew(&self, next: &TreeRegistration) -> impl Future<Output = io::Result<()>> + Send;
}

/// The only registration that may change during a rollback or interrupted return.
pub(crate) struct ReturningTree<'a> {
    /// The service holding this pending row.
    pub(crate) store: &'a RemovedWorktreeStore,
    /// The pending discard id.
    pub(crate) id: RemovedWorktreeId,
    /// The registration read before returning the checkout, absent after detachment.
    pub(crate) prior: Option<&'a RegisteredWorktree>,
    /// The place whose disk holds the checkout.
    pub(crate) place: Option<&'a Place>,
    /// The original lifecycle at the start of this operation.
    pub(crate) state: WorktreeState,
}

impl ReturnRegistration for ReturningTree<'_> {
    async fn renew(&self, next: &TreeRegistration) -> io::Result<()> {
        let Some(prior) = self
            .prior
            .filter(|prior| prior.registration.same_record(next))
        else {
            return Err(io::Error::other(
                "the checkout no longer belongs to this Git record",
            ));
        };
        self.store
            .write(vec![return_checkout_statement(
                &self.id, prior, self.place, self.state, next,
            )])
            .await
            .map_err(io::Error::other)
    }
}

impl ReturnRegistration for PendingKeptCopy<'_> {
    async fn renew(&self, next: &TreeRegistration) -> io::Result<()> {
        ReturningTree {
            store: self.store,
            id: self.record.removed_worktree_id,
            prior: Some(&self.record.registered),
            place: self.record.place.as_ref(),
            state: self.record.worktree.state,
        }
        .renew(next)
        .await
    }
}
