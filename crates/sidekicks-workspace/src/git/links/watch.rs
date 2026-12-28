//! One cursor per explicit watch. Only accepted deliveries advance the persisted cursor.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::{
    ChangeRequestCheckStatus, ChangeRequestDetail, ChangeRequestMergeability,
};
use sidekicks_contracts::git::links::RequestWatch;
use sidekicks_contracts::git::shared::HostHandle;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::id::mint_uuid_v7;

/// The observed host facts travel with the link. Sorted sets keep the stored JSON stable for
/// the link's compare-and-swap, even if the host changes the order of its results.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Position {
    /// Renewed on explicit follow-up consent. Revoking it cancels pending automatic work.
    pub grant: Option<QueueItemId>,
    /// The head these checks and conflicts describe.
    pub head: Option<GitObjectId>,
    comments: BTreeSet<HostHandle>,
    failures: BTreeSet<HostHandle>,
    conflict: bool,
    automated_wake_used: bool,
}

/// New information from a single read, excluding the viewer's own comments and automation.
#[derive(Default)]
pub struct Updates {
    /// New human discussion, including inline comments.
    pub comments: usize,
    /// Checks that failed since the last observation.
    pub failures: usize,
    /// The request now conflicts with its target.
    pub conflict: bool,
    /// A previous automated follow-up could have caused these checks to run again.
    pub notify_only: bool,
}

impl Position {
    /// Establish a baseline without delivering existing comments, failures or conflicts.
    pub fn start(detail: &ChangeRequestDetail, watch: RequestWatch) -> Self {
        let mut initial = Self::default();
        initial.advance(detail);
        initial.automated_wake_used = false;
        initial.resume(watch);
        initial
    }

    /// Resume delivery under a new grant without forgetting accepted changes or wake limits.
    pub fn resume(&mut self, watch: RequestWatch) {
        self.grant = (watch == RequestWatch::FollowUp).then(|| {
            QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id")
        });
    }

    /// Advance a candidate copy. Commit it with the notification or queue entry, never before.
    pub fn advance(&mut self, detail: &ChangeRequestDetail) -> Updates {
        let mut updates = Updates::default();
        for comment in detail.comments.iter().chain(
            detail
                .threads
                .iter()
                .flat_map(|thread| thread.comments.as_slice()),
        ) {
            // Establish the baseline even when an author is unavailable. Afterward,
            // leave unverified comments eligible for a later successful author lookup.
            if self.head.is_some()
                && (!comment.can_wake
                    || comment
                        .author
                        .as_str()
                        .eq_ignore_ascii_case(detail.viewer_login.as_str()))
            {
                continue;
            }
            if self.comments.insert(comment.comment_id.clone()) && self.head.is_some() {
                updates.comments += 1;
            }
        }
        if self.head.as_ref() != Some(&detail.head_commit_id) {
            self.head = Some(detail.head_commit_id.clone());
            self.conflict = false;
        }
        // Check IDs are stable across reads, including a force push back to an old head.
        for check in &detail.checks {
            if check.status == ChangeRequestCheckStatus::Failure
                && self.failures.insert(check.check_id.clone())
            {
                updates.failures += 1;
            }
        }
        // An absent mergeability is an unsettled read, never proof a conflict was resolved.
        if let Some(status) = detail.mergeable {
            let conflict = status == ChangeRequestMergeability::Conflicting;
            updates.conflict = conflict && !self.conflict;
            self.conflict = conflict;
        }
        // A follow-up can push a new head. Further machine-only changes raise notifications
        // until someone else participates, even across restarts or a move.
        if updates.comments > 0 {
            self.automated_wake_used = false;
        }
        if updates.conflict || updates.failures > 0 {
            updates.notify_only = self.automated_wake_used;
            self.automated_wake_used = true;
        }
        updates
    }
}
