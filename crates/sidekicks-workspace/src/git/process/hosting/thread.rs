//! A retry keeps the last comment the person saw. Only a later, matching post by
//! that account in that exact discussion can confirm an interrupted reply.

use sidekicks_contracts::git::hosting::{
    GitHostKind, GitReviewThreadReplyRequest, GitReviewThreadReplyResponse,
    GitReviewThreadResolveRequest, GitReviewThreadResolveResponse, ResolvedThreadState,
};
use sidekicks_contracts::git::shared::{HostHandle, HostingAddress};

use super::{GitHosting, HostingError, github, gitlab};

pub(super) struct Comment {
    pub(super) id: HostHandle,
    pub(super) own: bool,
    pub(super) body: String,
    pub(super) url: Option<HostingAddress>,
}

pub(super) fn confirmed(
    request: &GitReviewThreadReplyRequest,
    comments: impl Iterator<Item = Comment>,
) -> Result<Option<GitReviewThreadReplyResponse>, HostingError> {
    let mut later = comments.skip_while(|comment| comment.id != request.after_comment_id);
    if later.next().is_none() {
        return Err(HostingError::Host(
            "Discussion changed · Reload the request".into(),
        ));
    }
    let mut matches = later.filter(|comment| comment.own && comment.body == request.body.as_str());
    let Some(found) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(HostingError::Host(
            "Multiple matching replies · Check the discussion".into(),
        ));
    }
    Ok(Some(GitReviewThreadReplyResponse {
        comment_id: found.id,
        url: found.url,
    }))
}

impl GitHosting<'_> {
    async fn previous_reply(
        &self,
        request: &GitReviewThreadReplyRequest,
    ) -> Result<Option<GitReviewThreadReplyResponse>, HostingError> {
        match self.kind {
            GitHostKind::Github => github::previous_reply(self, request).await,
            GitHostKind::Gitlab => gitlab::previous_reply(self, request).await,
        }
    }

    /// Replies to a thread of this repository's request, returning the posted comment.
    pub async fn reply(
        &self,
        request: &GitReviewThreadReplyRequest,
    ) -> Result<GitReviewThreadReplyResponse, HostingError> {
        if let Some(posted) = self.previous_reply(request).await? {
            return Ok(posted);
        }
        let sent = match self.kind {
            GitHostKind::Github => github::reply(self, request).await,
            GitHostKind::Gitlab => gitlab::reply(self, request).await,
        };
        match sent {
            Ok(reply) => Ok(reply),
            Err(error @ HostingError::Limited { .. }) => Err(error),
            Err(error) => self.previous_reply(request).await?.ok_or(error),
        }
    }

    /// Marks the selected thread resolved. An already resolved thread succeeds too.
    pub async fn resolve(
        &self,
        request: &GitReviewThreadResolveRequest,
    ) -> Result<GitReviewThreadResolveResponse, HostingError> {
        match self.kind {
            GitHostKind::Github => github::resolve(self, request).await?,
            GitHostKind::Gitlab => gitlab::resolve(self, request).await?,
        }
        Ok(GitReviewThreadResolveResponse {
            thread_id: request.thread_id.clone(),
            state: ResolvedThreadState::Value,
        })
    }
}
