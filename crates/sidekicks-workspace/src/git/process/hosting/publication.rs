//! The host identifiers needed to check a submission after a lost reply. The session keeps
//! one receipt even when the only thing submitted was a summary or a decision.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::{
    GitHostKind, GitReviewSubmitRequest, GitReviewSubmitResponse, ReviewNoteFailure,
    ReviewResolution, ReviewSubmitVerdict,
};
use sidekicks_contracts::git::shared::HostHandle;
use sidekicks_contracts::review_note::ReviewNoteId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::HostingError;

/// A single submission, scoped to the original request and account by the session.
#[derive(Serialize, Deserialize)]
pub enum HostReview {
    /// Draft creation was interrupted before all host ids were available.
    Preparing {
        /// The service where unfinished drafts may remain.
        kind: GitHostKind,
        /// Notes that could be present in the unfinished review.
        notes: Vec<ReviewNoteId>,
    },
    /// GitHub submits a pending review atomically.
    Github {
        /// The pending review, including one with no threads.
        review: HostHandle,
        /// Each accepted thread's first comment.
        comments: Vec<(ReviewNoteId, HostHandle)>,
    },
    /// GitLab may publish only some drafts and records an approval separately.
    Gitlab {
        /// The selected draft ids, never other drafts from the same account.
        drafts: Vec<(ReviewNoteId, Option<u64>)>,
        /// Earlier comments, even identical ones, cannot prove publication.
        after_note: u64,
        /// A preexisting decision cannot confirm a lost response.
        prior_verdict: bool,
    },
}

impl HostReview {
    /// The hosting service whose ids these are.
    pub fn kind(&self) -> GitHostKind {
        match self {
            Self::Preparing { kind, .. } => *kind,
            Self::Github { .. } => GitHostKind::Github,
            Self::Gitlab { .. } => GitHostKind::Gitlab,
        }
    }

    /// Held notes waiting for confirmation of this specific submission.
    pub fn note_ids(&self) -> Vec<ReviewNoteId> {
        match self {
            Self::Preparing { notes, .. } => notes.clone(),
            Self::Github { comments, .. } => comments.iter().map(|(id, _)| *id).collect(),
            Self::Gitlab { drafts, .. } => drafts.iter().map(|(id, _)| *id).collect(),
        }
    }

    /// Applies only what the person verified. Refuses unrelated, duplicated or impossible items.
    pub fn resolve(
        &self,
        request: &GitReviewSubmitRequest,
        resolution: ReviewResolution,
    ) -> Result<GitReviewSubmitResponse, HostingError> {
        let mut remaining: HashSet<_> = self.note_ids().into_iter().collect();
        let decision = request.verdict != ReviewSubmitVerdict::Comment;
        if (resolution.verdict_posted && !decision)
            || (resolution.summary_posted && request.body.is_none())
            || resolution
                .posted_note_ids
                .iter()
                .any(|id| !remaining.remove(id))
        {
            return Err(HostingError::Refused);
        }
        let posted = resolution.verdict_posted
            || resolution.summary_posted
            || !resolution.posted_note_ids.is_empty();
        Ok(GitReviewSubmitResponse {
            summary_posted: resolution.summary_posted,
            review_url: posted.then(|| request.request_url.clone()),
            verdict_failure: if decision && !resolution.verdict_posted {
                NonEmptyText::new("The verdict was not posted.".into())
            } else if !posted {
                NonEmptyText::new("The review was not posted.".into())
            } else {
                None
            },
            posted_note_ids: resolution.posted_note_ids,
            failures: remaining
                .into_iter()
                .map(|note_id| ReviewNoteFailure {
                    note_id,
                    reason: NonEmptyText::new("This note is still held.".into()).expect("nonempty"),
                })
                .collect(),
        })
    }
}

/// The session records a receipt before publication. A failed write stops the submission.
pub trait ReviewJournal: Sync {
    /// Saves this review's identity even when no line notes were accepted.
    fn remember(
        &self,
        review: &HostReview,
    ) -> impl Future<Output = Result<(), HostingError>> + Send;
}
