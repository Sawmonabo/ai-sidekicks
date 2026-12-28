//! A session locks the original review through publication and records its result alongside the
//! settlement event. A lost reply replays that result without creating a second review.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use rusqlite::{OptionalExtension as _, params};
use serde_json::json;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::git::hosting::{
    GitReviewSubmitRequest, GitReviewSubmitResponse, ReviewNoteFailure,
};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::git_reads::{GitObjectId, PROJECT_FILE_GAP_PIECE_BYTES};
use sidekicks_contracts::review_note::{
    CommittedReviewNoteComparison, ReviewNote, ReviewNoteComparison, ReviewNoteId, ReviewNoteScope,
    ReviewNoteSide,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_workspace::git::actions::Checkout;
use sidekicks_workspace::git::process::hosting::{HostReview, HostingError, ReviewJournal};

use super::{
    NoteLocation, ReviewNoteStoreError, SessionReviewNoteStore, checked_quotes, session_exists,
    unavailable, write_while_session_exists,
};

type Publication = (GitReviewSubmitRequest, HostReview);

// The same base pins all the bytes at the checked path. Across bases, matching a
// prefix cannot prove the line stayed the same. The excerpt can end up to three
// bytes short of its limit when the cut lands inside a UTF-8 character.
fn can_match_removed_line(note: &ReviewNote, target: &ReviewNoteComparison) -> bool {
    let (ReviewNoteComparison::Committed(original), ReviewNoteComparison::Committed(current)) =
        (&note.comparison, target)
    else {
        return false;
    };
    if original.base == current.base {
        return true;
    }
    let possibly_clipped = note.quote.ends_with('…')
        && note.quote.len() >= PROJECT_FILE_GAP_PIECE_BYTES - (char::MAX.len_utf8() - 1);
    // A range quotes only its last line, so the full interval needs its original base.
    let multiline = note.start_line.is_some_and(|start| start < note.line);
    // Different byte sequences can produce the same replacement character in a quote.
    !(multiline || possibly_clipped || note.quote.contains(char::REPLACEMENT_CHARACTER))
}

/// A completed key replays its result without looking up the checkout.
pub enum ReviewAttempt<'a> {
    /// A new submission or an interrupted one to check.
    Held(Box<HeldReview<'a>>),
    /// Already settled in the session's event log.
    Completed(GitReviewSubmitResponse),
}

/// One host submission. Its snapshot remains held against concurrent edits until settlement.
pub struct HeldReview<'a> {
    hold: KeyHold<'a, SessionId>,
    request: GitReviewSubmitRequest,
    pending: Option<HostReview>,
    store: &'a SessionReviewNoteStore,
    notes: Vec<ReviewNote>,
}

impl SessionReviewNoteStore {
    /// Reserves the eligible notes for a new review or retrieves the original submission.
    /// Refuses unknown sessions, a reused key with other input and overlapping publications.
    pub async fn begin_review(
        &self,
        session: SessionId,
        key: &ClientUuid,
        new: Option<&GitReviewSubmitRequest>,
    ) -> Result<ReviewAttempt<'_>, ReviewNoteStoreError> {
        let hold = self.changes.acquire(session).await;
        let lookup = key.clone();
        let prior = self
            .pool
            .read(ReadLength::Short, move |reader| {
                if !session_exists(reader, &session)? {
                    return Err(ReviewNoteStoreError::from(session_not_found(&session)));
                }
                Ok(reader
                    .prepare_cached(
                        "SELECT request_digest, result FROM session_review_submissions
                         WHERE session_id=? AND client_idempotency_key=?",
                    )?
                    .query_row(params![session.text().as_str(), lookup.as_str()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            optional_text_column(row, 1, |text| {
                                serde_json::from_str(&text).map_err(StoredJsonFault::from)
                            })?,
                        ))
                    })
                    .optional()?)
            })
            .await?;
        if let Some((original, result)) = prior {
            if new.is_some_and(|request| digest(request) != original) {
                return Err(unavailable("This review key was already used."));
            }
            if let Some(result) = result {
                return Ok(ReviewAttempt::Completed(result));
            }
        } else if new.is_none() {
            // Only a successful lookup of the exact key can release an uncertain submission.
            return Err(DomainError::new(
                "No record of this review. Check the draft before posting again.",
                RefusalCode::GitReviewNotFound,
            )
            .into());
        }
        let publications = self.pending_reviews(session).await?;
        let stored = self.stored_notes(session).await?;
        let (request, pending, notes) = if let Some(request) = new {
            if publications.iter().any(|(prior, _)| {
                request.targets(&prior.request_url) || &prior.client_idempotency_key == key
            }) {
                return Err(unavailable(
                    "Check the previous review before posting again.",
                ));
            }
            let reserved: HashSet<_> = publications
                .iter()
                .flat_map(|(_, receipt)| receipt.note_ids())
                .collect();
            let mut selected: HashMap<_, _> = request
                .notes
                .iter()
                .map(|version| (version.note_id, version))
                .collect();
            if selected.len() != request.notes.len() {
                return Err(unavailable("This review lists a note twice."));
            }
            let eligible = stored
                .into_iter()
                .filter(|note| {
                    if reserved.contains(&note.note_id)
                        || !selected.remove(&note.note_id).is_some_and(|version| {
                            version.body == note.body && version.updated_at == note.updated_at
                        })
                    {
                        return false;
                    }
                    let ReviewNoteComparison::Committed(comparison) = &note.comparison else {
                        return false;
                    };
                    match comparison.scope {
                        ReviewNoteScope::Changes => false,
                        ReviewNoteScope::Branch => {
                            comparison.branch.is_some()
                                && comparison.request_number.is_none()
                                && comparison.request_url.is_none()
                                && comparison.head_commit_id == request.head_commit_id
                        }
                        ReviewNoteScope::ChangeRequest => {
                            comparison
                                .request_url
                                .as_ref()
                                .is_some_and(|url| request.targets(url))
                                && comparison.request_number.is_some_and(|id| {
                                    id.get() == request.change_request_number.get()
                                })
                        }
                    }
                })
                .collect();
            let notes = self.resolve_lines(session, eligible).await;
            if notes.len() != request.notes.len() || notes.iter().any(|note| note.stranded) {
                return Err(unavailable(
                    "Review notes changed · Check the notes before posting",
                ));
            }
            (request.clone(), None, notes)
        } else {
            let (request, receipt) = publications
                .into_iter()
                .find(|(prior, _)| &prior.client_idempotency_key == key)
                .ok_or_else(|| unavailable("Couldn’t verify the saved review."))?;
            let ids: HashSet<_> = receipt.note_ids().into_iter().collect();
            let mut notes = Vec::with_capacity(ids.len());
            for note in stored {
                if ids.contains(&note.note_id) {
                    notes.push(note.into_note(true));
                }
            }
            (request, Some(receipt), notes)
        };
        Ok(ReviewAttempt::Held(Box::new(HeldReview {
            hold,
            store: self,
            request,
            pending,
            notes,
        })))
    }

    pub(super) async fn pending_reviews(
        &self,
        session: SessionId,
    ) -> Result<Vec<Publication>, ReviewNoteStoreError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ReviewNoteStoreError>(
                    reader
                        .prepare_cached(
                            "SELECT publication FROM session_review_submissions
                             WHERE session_id=? AND publication IS NOT NULL",
                        )?
                        .query_map([session.text().as_str()], |row| {
                            text_column(row, 0, |text| {
                                serde_json::from_str(&text).map_err(StoredJsonFault::from)
                            })
                        })?
                        .collect::<rusqlite::Result<_>>()?,
                )
            })
            .await
    }

    pub(super) async fn require_editable(
        &self,
        session: SessionId,
        notes: &[ReviewNoteId],
    ) -> Result<(), ReviewNoteStoreError> {
        if self
            .pending_reviews(session)
            .await?
            .iter()
            .any(|(_, receipt)| receipt.note_ids().iter().any(|id| notes.contains(id)))
        {
            return Err(unavailable(
                "Check the previous review before changing these notes.",
            ));
        }
        Ok(())
    }
}

impl ReviewJournal for HeldReview<'_> {
    async fn remember(&self, review: &HostReview) -> Result<(), HostingError> {
        let session = *self.hold.key();
        let change = WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_review_submissions
                    (session_id, client_idempotency_key, request_digest, publication)
                 VALUES (@sessionId, @key, @digest, @publication)
                 ON CONFLICT (session_id, client_idempotency_key) DO UPDATE
                    SET publication = excluded.publication
                    WHERE result IS NULL AND request_digest = excluded.request_digest",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session.text().as_str()),
                text_binding("@key", self.request.client_idempotency_key.as_str()),
                text_binding("@digest", &digest(&self.request)),
                text_binding("@publication", &json!((&self.request, review)).to_string()),
            ]),
            expected_row_count: Some(1),
        };
        write_while_session_exists(&self.store.writer, &session, change)
            .await
            .map_err(|error| HostingError::Journal(Box::new(error)))?;
        Ok(())
    }
}

impl HeldReview<'_> {
    /// The original submission, also when recovery starts on another branch.
    pub fn request(&self) -> &GitReviewSubmitRequest {
        &self.request
    }

    /// The host identities to check, absent on a new submission.
    pub fn pending(&self) -> Option<&HostReview> {
        self.pending.as_ref()
    }

    /// An explicit link can address another project or branch. Bind branch drafts
    /// through the checkout itself. A recovery always keeps exactly the journaled IDs.
    pub async fn select_branch_notes(&self, checkout: &Checkout) -> Result<(), HostingError> {
        if self.pending.is_some() {
            return Ok(());
        }
        let mut sources = self.notes.iter().filter_map(|note| match &note.comparison {
            ReviewNoteComparison::Committed(pair) if pair.scope == ReviewNoteScope::Branch => {
                pair.branch.as_ref()
            }
            ReviewNoteComparison::Committed(_) | ReviewNoteComparison::WorkingTree(_) => None,
        });
        let Some(first) = sources.next() else {
            return Ok(());
        };
        if !sources.all(|source| source == first)
            || !checkout
                .hosting()
                .await?
                .accepts_branch_notes(&self.request, first)
                .await?
        {
            return Err(HostingError::Host(
                "Branch changed · Review the notes before posting".into(),
            ));
        }
        Ok(())
    }

    /// The previous submission to check, or the eligible notes to post, oldest first.
    pub fn notes(&self) -> &[ReviewNote] {
        &self.notes
    }

    /// A different target branch can put different text under a removed line even at the
    /// same head. Keep those drafts in the store and report them separately to the caller.
    pub async fn check_removed_lines(
        &mut self,
        base: GitObjectId,
        head: GitObjectId,
    ) -> Result<Vec<ReviewNoteFailure>, ReviewNoteStoreError> {
        let mut reader = self
            .store
            .folders
            .open_line_reader(*self.hold.key(), Some(self.request.request_url.clone()))
            .await;
        let base = match reader.as_mut() {
            Some(checked) => checked.reader.request_base(&base, &head).await?,
            None => None,
        };
        let comparison = base.map(|base| {
            ReviewNoteComparison::Committed(CommittedReviewNoteComparison {
                scope: ReviewNoteScope::ChangeRequest,
                branch: None,
                base,
                head_commit_id: head,
                request_number: SafeInt::new(self.request.change_request_number.get()),
                request_url: Some(self.request.request_url.clone()),
            })
        });
        let mut verified = HashSet::new();
        if let Some(comparison) = &comparison {
            let candidates: Vec<_> = self
                .notes
                .iter()
                .filter(|note| {
                    note.side == ReviewNoteSide::Removed && can_match_removed_line(note, comparison)
                })
                .collect();
            let locations: Vec<_> = candidates
                .iter()
                .map(|note| NoteLocation {
                    comparison,
                    path: &note.path,
                    old_path: note.old_path.as_ref(),
                    side: note.side,
                    line: note.line,
                })
                .collect();
            let quotes = checked_quotes(reader, &locations).await;
            for (note, text) in candidates.into_iter().zip(quotes) {
                if text.as_deref() == Some(note.quote.as_str()) {
                    verified.insert(note.note_id);
                }
            }
        }
        let mut failures = Vec::new();
        self.notes.retain(|note| {
            if note.side != ReviewNoteSide::Removed || verified.contains(&note.note_id) {
                return true;
            }
            failures.push(ReviewNoteFailure {
                note_id: note.note_id,
                reason: NonEmptyText::new(
                    "Couldn't verify the removed line in this request".to_owned(),
                )
                .expect("a nonempty explanation"),
            });
            false
        });
        Ok(failures)
    }

    /// A refusal before publication is final. A lost reply after saving a receipt instead
    /// exposes the pending review so a check can settle the original submission.
    pub async fn record_refusal(
        self,
        appender: &SessionEventAppender,
        event: GitSettledPayload,
    ) -> Result<(), HandlerError> {
        let session = *self.hold.key();
        self.store.followers.wake(session);
        if !self
            .store
            .pending_reviews(session)
            .await?
            .iter()
            .any(|(request, _)| {
                request.client_idempotency_key == self.request.client_idempotency_key
            })
        {
            let draft = SessionEventDraft::of_session(session, &SessionEvent::GitSettled(event))
                .map_err(|error| HandlerError::Internal(error.into()))?;
            appender
                .append(draft, SessionEventLinkage::default())
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?;
        }
        Ok(())
    }

    /// Records the outcome and retires only accepted drafts in the same write. A failed append
    /// leaves the drafts intact and returns the storage error.
    pub async fn settle(
        self,
        appender: &SessionEventAppender,
        event: GitSettledPayload,
        result: &GitReviewSubmitResponse,
    ) -> Result<(), SessionEventEmitError> {
        let session = *self.hold.key();
        let draft = SessionEventDraft::of_session(session, &SessionEvent::GitSettled(event))?;
        let mut linkage = SessionEventLinkage::default();
        let posted = &result.posted_note_ids;
        linkage.transactional_prelude.push(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_review_submissions
                    (session_id, client_idempotency_key, request_digest, result)
                 VALUES (@sessionId, @key, @digest, @result)
                 ON CONFLICT (session_id, client_idempotency_key) DO UPDATE
                    SET publication = NULL, result = excluded.result
                    WHERE result IS NULL AND request_digest = excluded.request_digest",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session.text().as_str()),
                text_binding("@key", self.request.client_idempotency_key.as_str()),
                text_binding("@digest", &digest(&self.request)),
                text_binding("@result", &json!(result).to_string()),
            ]),
            expected_row_count: Some(1),
        });
        if !posted.is_empty() {
            // Keep the ids for idempotence and release the private draft text.
            linkage.transactional_prelude.push(WriteStatement {
                sql: Cow::Borrowed(retire_notes!(
                    "note_id IN (SELECT value FROM json_each(@noteIds))"
                )),
                bindings: StatementBindings::Named(vec![
                    text_binding("@sessionId", session.text().as_str()),
                    text_binding("@noteIds", &json!(posted).to_string()),
                ]),
                expected_row_count: Some(posted.len()),
            });
        }
        let recorded = appender.append(draft, linkage).await;
        self.store.followers.wake(session);
        recorded?;
        Ok(())
    }
}

fn digest(request: &GitReviewSubmitRequest) -> String {
    digest_canonical_json(&json!(request))
        .expect("a review request has bounded nesting")
        .as_str()
        .to_owned()
}
