//! Keep the host's draft identities before a write whose response can be lost. A retry of
//! an interrupted publication checks those identities without posting another review.

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::{
    GitHostKind, GitReviewSubmitRequest, GitReviewSubmitResponse,
};
use sidekicks_contracts::git::shared::HostHandle;
use sidekicks_contracts::review_note::{ReviewNote, ReviewNoteId};
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{GitHosting, HostingError, github, gitlab};

/// A host's durable identifier for one staged note, scoped to its request by the session.
#[derive(Clone, Serialize, Deserialize)]
pub enum HostDraft {
    /// GitHub submits a pending review atomically.
    Github {
        /// The pending review created for these notes.
        review: HostHandle,
        /// The staged comment, used to exclude unrelated drafts from publication.
        comment: HostHandle,
    },
    /// GitLab publishes individual draft notes even in a bulk submission.
    Gitlab {
        /// The draft created for this note.
        id: u64,
        /// Only this viewer can see the pending draft.
        author: u64,
    },
}

/// The session's record of a publication in flight, protected by its draft lock.
pub trait ReviewJournal: Sync {
    /// The prior submission's notes whose publication has not been confirmed yet.
    fn pending(&self) -> &[(ReviewNoteId, HostDraft)];

    /// Saves the selected drafts before publication. A failed write stops the submission.
    fn remember(
        &self,
        drafts: &[(ReviewNoteId, HostDraft)],
    ) -> impl Future<Output = Result<(), HostingError>> + Send;

    /// Releases notes confirmed unpublished. A failed write keeps them pending.
    fn release(
        &self,
        notes: &[ReviewNoteId],
    ) -> impl Future<Output = Result<(), HostingError>> + Send;
}

/// Checks the previous submission alone. Its verdict may differ from the one on this press.
pub(super) async fn reconcile(
    host: &GitHosting<'_>,
    request: &GitReviewSubmitRequest,
    notes: &[ReviewNote],
    journal: &impl ReviewJournal,
) -> Result<GitReviewSubmitResponse, HostingError> {
    let mut response = GitReviewSubmitResponse {
        review_url: None,
        verdict_failure: NonEmptyText::new(
            "Checked the previous submission. Check its verdict before submitting a new review."
                .into(),
        ),
        posted_note_ids: Vec::new(),
        failures: Vec::new(),
    };
    match host.kind {
        GitHostKind::Github => github::reconcile(host, request, journal, &mut response).await?,
        GitHostKind::Gitlab => {
            gitlab::reconcile(host, request, notes, journal, &mut response).await?
        }
    }
    Ok(response)
}
