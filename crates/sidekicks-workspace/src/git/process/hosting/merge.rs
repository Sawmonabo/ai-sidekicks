//! Merge once against a fresh host decision. An uncertain write is reconciled by reading the
//! request, never by issuing another mutation.

use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState, GitHostKind, MergeAction,
    MergeBlocker, MergeOptions, ReviewContext,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::{GitHosting, HostingError, github, gitlab};

/// The user's confirmation, scoped to one request, account, target and head.
pub(super) struct Confirmation<'a> {
    pub(super) request: &'a ChangeRequestIdentity,
    pub(super) head: &'a GitObjectId,
    pub(super) context: &'a ReviewContext,
    pub(super) action: MergeAction,
}

impl GitHosting<'_> {
    /// Checks the latest account, target, head and merge policy before sending one action.
    /// Returns the host's new state, or a refusal when the result could not be confirmed.
    pub async fn merge(
        &self,
        request: &ChangeRequestIdentity,
        head: &GitObjectId,
        context: &ReviewContext,
        action: MergeAction,
    ) -> Result<ChangeRequestDetail, HostingError> {
        if self.identity(request.number)? != *request {
            return Err(HostingError::Refused);
        }
        let confirmation = Confirmation {
            request,
            head,
            context,
            action,
        };
        match self.kind {
            GitHostKind::Github => github::apply(self, &confirmation).await,
            GitHostKind::Gitlab => gitlab::apply(self, &confirmation).await,
        }
    }
}

impl Confirmation<'_> {
    pub(super) async fn reconcile(
        &self,
        host: &GitHosting<'_>,
        submitted: Result<(), HostingError>,
    ) -> Result<ChangeRequestDetail, HostingError> {
        if let Err(error @ HostingError::Limited { .. }) = submitted {
            return Err(error);
        }
        let result = host.detail(self.request.number).await;
        match result {
            Ok(updated) if self.matches(&updated) => Ok(updated),
            Ok(_) => Err(submitted.err().unwrap_or_else(|| {
                HostingError::Host(
                    "Merge status unconfirmed · Check the request before trying again".into(),
                )
            })),
            Err(error @ HostingError::Limited { .. }) => Err(error),
            Err(error) => Err(HostingError::Host(format!(
                "Check the request before trying again · {}",
                submitted.err().unwrap_or(error)
            ))),
        }
    }

    /// Called with a new provider read immediately before the mutation.
    pub(super) fn check(
        &self,
        head: &GitObjectId,
        context: &ReviewContext,
        options: &MergeOptions,
    ) -> Result<(), HostingError> {
        if self.context.viewer_id != context.viewer_id {
            return Err(HostingError::Host(
                "Account changed · Reload the request".into(),
            ));
        }
        if self.head != head || self.context != context {
            return Err(HostingError::Host(
                "Request changed · Review the latest diff".into(),
            ));
        }
        let permitted = match self.action {
            MergeAction::Merge { method } => options.methods.contains(&method),
            MergeAction::EnableAutoMerge { method } => options.auto_methods.contains(&method),
            MergeAction::CancelAutoMerge { method } => {
                options.can_cancel && options.auto_method == Some(method)
            }
        };
        if !permitted {
            return Err(HostingError::Host(
                "Merge options changed · Reload the request".into(),
            ));
        }
        Ok(())
    }

    fn matches(&self, current: &ChangeRequestDetail) -> bool {
        let context = &current.review_context;
        if current.head_commit_id != *self.head
            || context.viewer_id != self.context.viewer_id
            || context.request_id != self.context.request_id
            || context.base_branch != self.context.base_branch
        {
            return false;
        }
        // Merging advances the target. Its commit is checked before, not after, the write.
        let merged = current.state == ChangeRequestState::Merged;
        let open = current.state == ChangeRequestState::Open;
        match self.action {
            MergeAction::Merge { .. } => merged,
            MergeAction::EnableAutoMerge { method } => {
                merged
                    || (open
                        && current.merge.auto_merge
                        && current.merge.auto_method == Some(method))
            }
            MergeAction::CancelAutoMerge { .. } => {
                // GitLab suppresses auto-merge details while a merge is in progress.
                open && !current.merge.auto_merge
                    && !current.merge.blockers.contains(&MergeBlocker::Merging)
            }
        }
    }
}
