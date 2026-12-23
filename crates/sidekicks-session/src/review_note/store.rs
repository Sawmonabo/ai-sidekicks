//! The review notes a session holds on its diff's lines, one `session_review_notes` row per note,
//! kept with the session beside its draft so a half-written review reaches the person's other
//! devices. The client mints a note's id, so a resent add answers the note already held.
//!
//! A note quotes its line from that side's file at its comparison when it was added. Whether it is
//! stranded is never stored: each read looks its line up again in that file as it reads now, and a
//! note whose line is gone, or no longer says what it quoted, is stranded. A session working in no
//! repository's folder has no diff, so its notes read stranded.
//!
//! A follower gets the whole set at once, then again after each note change and each change to the
//! folder the session works in. Each follower reads on a task of its own, one read at a time, and a
//! burst of changes during a read costs one more read, never one per change.

use std::borrow::Cow;
use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use serde_json::json;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::hosting::{GitReviewSubmitRequest, ReviewNoteFailure};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostingAddress};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{
    CommittedReviewNoteComparison, ReviewNote, ReviewNoteComparison, ReviewNoteId, ReviewNoteScope,
    ReviewNoteSet, ReviewNoteSide, SessionReviewNoteAddRequest, SessionReviewNoteDeleteRequest,
    SessionReviewNoteDeleteResponse, SessionReviewNoteResponse, SessionReviewNoteUpdateRequest,
    WorkingTreeReviewNoteComparison,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::latest_value::LatestValueOutlet;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_safe_int_column, optional_text_column, returned_parsed,
    safe_int_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_workspace::git::process::hosting::HostDraft;

use crate::directory::lookups::{
    SESSION_CHANGE_STATEMENT_INDEX, SessionWriteError, session_exists, write_while_session_exists,
};
use crate::follower_wakes::{FollowerReadFailure, SessionFollowerWakes, send_each_read};
use crate::review_note::diff_line::{NoteLocation, NotedLineError, NotedLineReader};

mod publication;

/// The statements the store's reads prepare on a read connection: the session's notes, one note,
/// and whether the session has a row.
pub const REVIEW_NOTE_STORE_STATEMENT_CAPACITY: usize = 3;

// The note columns every read takes, in the order `stored_note_of` reads them.
macro_rules! select_notes {
    ($rest:literal) => {
        concat!(
            "SELECT note_id, scope, base, head_commit_id, working_tree_blob_id, request_number,
                    path, old_path, side, line, start_line, quote, body, created_at, updated_at,
                    request_url, publication
               FROM session_review_notes ",
            $rest
        )
    };
}

const SELECT_NOTES_SQL: &str =
    select_notes!("WHERE sent = 0 AND session_id = @sessionId ORDER BY created_at, note_id");

const SELECT_NOTE_SQL: &str =
    select_notes!("WHERE sent = 0 AND session_id = @sessionId AND note_id = @noteId");

// A note added again under its id is kept as held.
const INSERT_NOTE_SQL: &str = "INSERT INTO session_review_notes (session_id, note_id, scope, base,
    head_commit_id, working_tree_blob_id, request_number, path, old_path, side, line, start_line,
    quote, body, created_at, updated_at, request_url)
  VALUES (@sessionId, @noteId, @scope, @base, @headCommitId, @workingTreeBlobId, @requestNumber,
    @path, @oldPath, @side, @line, @startLine, @quote, @body, @createdAt, @createdAt, @requestUrl)
  ON CONFLICT (session_id, note_id) DO NOTHING";

const UPDATE_BODY_SQL: &str =
    "UPDATE session_review_notes SET body = @body, updated_at = @updatedAt
  WHERE sent = 0 AND session_id = @sessionId AND note_id = @noteId";

const DELETE_NOTES_SQL: &str = "DELETE FROM session_review_notes
  WHERE sent = 0 AND session_id = @sessionId AND note_id IN (SELECT value FROM json_each(@noteIds))
  RETURNING note_id";

/// Stops following a session's working folder when called.
pub(crate) type WorkingFolderDetach = Box<dyn FnOnce() + Send>;

/// Why the session's working folder could not be read or followed for its notes; the
/// implementation's own failure is kept as the cause.
#[derive(Debug, thiserror::Error)]
#[error("the session's working folder could not be read or followed for its review notes")]
pub struct ReviewNoteFolderError(#[source] pub(crate) Box<dyn Error + Send + Sync>);

/// The folder reads the note store needs from the session's live working folder.
///
/// `open_line_reader` answers `None` when the session works in no repository's folder, and also
/// when its root's `real_path` fails with `NotFound` or `NotADirectory`: the folder is gone, so the
/// session's notes read stranded and a follow goes on until the folder is back. Any other failure
/// is an error.
pub(crate) trait ReviewNoteFolders: Send + Sync {
    /// A reader of notes' lines in the folder `session_id` works in now, made fresh for one read
    /// of its notes; `None` as the trait's rule says. Fails with the folder's read failure.
    fn open_line_reader(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<NotedLineReader>, ReviewNoteFolderError>>;

    /// Calls `on_change` on each change to the folder `session_id` works in until the returned
    /// detach runs; `None` when the session works in no folder, so there is nothing to follow.
    /// Fails when the folder cannot be followed.
    fn follow_working_folder(
        &self,
        session_id: SessionId,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> BoxFuture<'_, Result<Option<WorkingFolderDetach>, ReviewNoteFolderError>>;
}

/// Why a review note call was refused or failed; a refused change keeps nothing.
#[derive(Debug, thiserror::Error)]
pub enum ReviewNoteStoreError {
    /// The session or note is missing, or a pending publication prevents editing the note.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The session is unknown (`session.notFound`), or the write was not kept.
    #[error(transparent)]
    Write(#[from] SessionWriteError),
    /// SQLite refused a read, or a stored note did not read.
    #[error("a read of the session's review notes failed")]
    Read(#[from] rusqlite::Error),
    /// No read connection could be had.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The session's working folder could not be read or followed.
    #[error(transparent)]
    Folder(#[from] ReviewNoteFolderError),
    /// A note's line could not be read.
    #[error("a review note's line could not be read")]
    Line(#[from] NotedLineError),
}

impl From<ReviewNoteStoreError> for HandlerError {
    /// A refusal answers by its code; any other failure is a fault in the daemon.
    fn from(error: ReviewNoteStoreError) -> Self {
        match error {
            ReviewNoteStoreError::Refused(refusal) => Self::Refused(refusal),
            ReviewNoteStoreError::Write(write) => write.into(),
            fault @ (ReviewNoteStoreError::Read(_)
            | ReviewNoteStoreError::Pool(_)
            | ReviewNoteStoreError::Folder(_)
            | ReviewNoteStoreError::Line(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

impl FollowerReadFailure for ReviewNoteStoreError {
    fn is_pool_closed(&self) -> bool {
        matches!(self, Self::Pool(DatabaseReadError::Closed))
    }
}

/// One stored note, its line not yet looked up.
struct StoredNote {
    publication: Option<(HostingAddress, HostDraft)>,
    note_id: ReviewNoteId,
    comparison: ReviewNoteComparison,
    path: FilesystemPath,
    old_path: Option<FilesystemPath>,
    side: ReviewNoteSide,
    line: SafeInt<1>,
    start_line: Option<SafeInt<1>>,
    quote: String,
    body: NonEmptyText,
    created_at: WireInstant,
    updated_at: WireInstant,
}

impl StoredNote {
    // Where the note sits, as the line reader names a line.
    fn location(&self) -> NoteLocation<'_> {
        NoteLocation {
            comparison: &self.comparison,
            path: &self.path,
            old_path: self.old_path.as_ref(),
            side: self.side,
            line: self.line,
        }
    }
}

/// Holds each session's review notes and answers them with their stranded marks read fresh.
pub struct SessionReviewNoteStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    folders: Arc<dyn ReviewNoteFolders>,
    /// Each followed session's followers, woken after each of its note changes.
    followers: SessionFollowerWakes,
    // Editing and discarding cannot race the host accepting this session's drafts.
    changes: KeyedLock<SessionId>,
}

impl SessionReviewNoteStore {
    /// The store reading through `pool`, writing through `writer`, and reading and following each
    /// session's working folder through `folders`.
    pub(crate) fn new(
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        folders: Arc<dyn ReviewNoteFolders>,
    ) -> Self {
        Self {
            pool,
            writer,
            folders,
            followers: SessionFollowerWakes::default(),
            changes: KeyedLock::new(),
        }
    }

    /// Holds a new note, quoting its line from that side's file at its comparison, and answers it;
    /// a note already held under its id is answered as held. Refused `session.notFound` for an
    /// unknown session and `session.reviewNote.notFound` when the note is deleted elsewhere before
    /// it is answered; fails as a read, a write or a line read fails.
    pub async fn add(
        &self,
        request: SessionReviewNoteAddRequest,
    ) -> Result<SessionReviewNoteResponse, ReviewNoteStoreError> {
        let session_id = request.session_id;
        let _change = self.changes.acquire(session_id).await;
        let note_id = request.note_id;
        let mut line_reader = self.folders.open_line_reader(session_id).await?;
        if let Some(held) = self.read_note(session_id, note_id).await? {
            return Ok(SessionReviewNoteResponse {
                note: note_of(held, line_reader.as_mut()).await?,
            });
        }
        let location = NoteLocation {
            comparison: &request.comparison,
            path: &request.path,
            old_path: request.old_path.as_ref(),
            side: request.side,
            line: request.line,
        };
        let quote = match line_reader.as_mut() {
            Some(reader) => reader.read(&location).await?.unwrap_or_default(),
            None => String::new(),
        };
        self.write(session_id, insert_statement(&request, quote))
            .await?;
        let held = self
            .read_note(session_id, note_id)
            .await?
            .ok_or_else(|| review_note_not_found(note_id))?;
        Ok(SessionReviewNoteResponse {
            note: note_of(held, line_reader.as_mut()).await?,
        })
    }

    /// Replaces a held note's words unless a prior publication needs confirmation.
    /// Fails on an unknown session, missing note, read or write failure.
    pub async fn update(
        &self,
        request: SessionReviewNoteUpdateRequest,
    ) -> Result<SessionReviewNoteResponse, ReviewNoteStoreError> {
        let SessionReviewNoteUpdateRequest {
            session_id,
            note_id,
            body,
        } = request;
        let _change = self.changes.acquire(session_id).await;
        if self
            .read_note(session_id, note_id)
            .await?
            .is_some_and(|note| note.publication.is_some())
        {
            return Err(DomainError::new(
                "Check the previous submission with Submit review before editing this note.",
                RefusalCode::GitActionUnavailable,
            )
            .into());
        }
        let updated_at = WireInstant::now();
        let change = WriteStatement {
            sql: Cow::Borrowed(UPDATE_BODY_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@noteId", note_id.text().as_str()),
                (Cow::Borrowed("@body"), Value::Text(body.into_string())),
                text_binding("@updatedAt", updated_at.as_str()),
            ]),
            expected_row_count: Some(1),
        };
        match self.write(session_id, change).await {
            Ok(_updated) => {}
            Err(SessionWriteError::Write(WriteError::Refused {
                statement_index: SESSION_CHANGE_STATEMENT_INDEX,
                ..
            })) => return Err(review_note_not_found(note_id).into()),
            Err(error) => return Err(error.into()),
        }
        let mut line_reader = self.folders.open_line_reader(session_id).await?;
        let held = self
            .read_note(session_id, note_id)
            .await?
            .ok_or_else(|| review_note_not_found(note_id))?;
        Ok(SessionReviewNoteResponse {
            note: note_of(held, line_reader.as_mut()).await?,
        })
    }

    /// Discards the named notes in one write and answers the ids it discarded; an id the session
    /// does not hold is passed over. Refused `session.notFound` for an unknown session; fails when
    /// the write is not kept or a discarded id does not read.
    pub async fn delete(
        &self,
        request: SessionReviewNoteDeleteRequest,
    ) -> Result<SessionReviewNoteDeleteResponse, ReviewNoteStoreError> {
        let session_id = request.session_id;
        let _change = self.changes.acquire(session_id).await;
        let note_ids: Vec<String> = request
            .note_ids
            .as_slice()
            .iter()
            .map(|note_id| note_id.text().as_str().to_owned())
            .collect();
        let change = WriteStatement {
            sql: Cow::Borrowed(DELETE_NOTES_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                (
                    Cow::Borrowed("@noteIds"),
                    Value::Text(json!(note_ids).to_string()),
                ),
            ]),
            expected_row_count: None,
        };
        let deleted = self.write(session_id, change).await?;
        let removed_note_ids = deleted
            .rows
            .iter()
            .map(|row| returned_parsed(row, 0, ReviewNoteId::new))
            .collect::<rusqlite::Result<_>>()?;
        Ok(SessionReviewNoteDeleteResponse { removed_note_ids })
    }

    /// Reserves this session's drafts until the host answers. Only committed, unstranded notes
    /// belonging to this request are eligible. Fails if the draft read fails.
    pub async fn begin_review(
        &self,
        request: &GitReviewSubmitRequest,
    ) -> Result<HeldReview<'_>, ReviewNoteStoreError> {
        let session_id = request.session_id;
        let number = request.change_request_number;
        let hold = self.changes.acquire(session_id).await;
        let mut pending = Vec::new();
        let mut held = Vec::new();
        let stored = self.stored_notes(session_id).await?;
        let mut eligible = Vec::new();
        for mut note in stored {
            if let Some((url, draft)) = note.publication.take() {
                if url == request.request_url {
                    pending.push((note.note_id, draft));
                    held.push(note_of(note, None).await?);
                }
                continue;
            }
            let ReviewNoteComparison::Committed(comparison) = &note.comparison else {
                continue;
            };
            let matches = match comparison.scope {
                ReviewNoteScope::Changes => false,
                ReviewNoteScope::Branch => {
                    comparison.request_number.is_none() && comparison.request_url.is_none()
                }
                ReviewNoteScope::ChangeRequest => {
                    comparison.request_url.as_ref() == Some(&request.request_url)
                        && comparison
                            .request_number
                            .is_some_and(|id| id.get() == number.get())
                }
            };
            if matches {
                eligible.push(note);
            }
        }
        if pending.is_empty() {
            held = self.resolve_lines(session_id, eligible).await?.notes;
            held.retain(|note| !note.stranded);
        }
        Ok(HeldReview {
            hold,
            number,
            request_url: request.request_url.clone(),
            pending,
            store: self,
            notes: held,
        })
    }

    /// Sends the session's notes through `outlet` now, then again after each note change and each
    /// change to the folder it works in, until the returned detach runs; a later read that fails
    /// ends the stream with that failure, and the read pool closing at the daemon's stop ends it
    /// finished. Refused `session.notFound` for an unknown session, following nothing; fails when
    /// the folder cannot be followed.
    pub async fn follow(
        self: &Arc<Self>,
        session_id: SessionId,
        outlet: LatestValueOutlet<ReviewNoteSet>,
    ) -> Result<Box<dyn FnOnce() + Send>, ReviewNoteStoreError> {
        let is_known = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, ReviewNoteStoreError>(session_exists(connection, &session_id)?)
            })
            .await?;
        if !is_known {
            return Err(session_not_found(&session_id).into());
        }
        let wake = self.followers.add(session_id);
        let folder_wake = Arc::clone(&wake);
        let folder_detach = match self
            .folders
            .follow_working_folder(session_id, Arc::new(move || folder_wake.notify_one()))
            .await
        {
            Ok(detach) => detach,
            Err(error) => {
                self.followers.remove(session_id, &wake);
                return Err(error.into());
            }
        };
        // The first read: the whole set at once.
        wake.notify_one();
        let store = Arc::clone(self);
        let reading = tokio::spawn(send_each_read(
            Arc::clone(&wake),
            outlet,
            move || {
                let store = Arc::clone(&store);
                async move { store.read_notes(session_id).await }
            },
            |_notes: &ReviewNoteSet| false,
        ));
        let store = Arc::clone(self);
        Ok(Box::new(move || {
            reading.abort();
            store.followers.remove(session_id, &wake);
            if let Some(folder_detach) = folder_detach {
                folder_detach();
            }
        }))
    }

    // The session's notes, oldest first, each with its stranded mark read now. One note at a time,
    // so a session's notes start one git process at a time.
    async fn read_notes(
        &self,
        session_id: SessionId,
    ) -> Result<ReviewNoteSet, ReviewNoteStoreError> {
        let stored = self.stored_notes(session_id).await?;
        self.resolve_lines(session_id, stored).await
    }

    async fn stored_notes(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<StoredNote>, ReviewNoteStoreError> {
        self.pool
            .read(ReadLength::Long, move |connection| {
                Ok::<_, ReviewNoteStoreError>(read_stored_notes(connection, &session_id)?)
            })
            .await
    }

    async fn resolve_lines(
        &self,
        session_id: SessionId,
        stored: Vec<StoredNote>,
    ) -> Result<ReviewNoteSet, ReviewNoteStoreError> {
        if stored.is_empty() {
            return Ok(ReviewNoteSet { notes: Vec::new() });
        }
        let mut line_reader = self.folders.open_line_reader(session_id).await?;
        let mut notes = Vec::with_capacity(stored.len());
        for note in stored {
            notes.push(note_of(note, line_reader.as_mut()).await?);
        }
        Ok(ReviewNoteSet { notes })
    }

    // The note `note_id` of the session, `None` when it holds none.
    async fn read_note(
        &self,
        session_id: SessionId,
        note_id: ReviewNoteId,
    ) -> Result<Option<StoredNote>, ReviewNoteStoreError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, ReviewNoteStoreError>(
                    connection
                        .prepare_cached(SELECT_NOTE_SQL)?
                        .query_row(
                            named_params! {
                                "@sessionId": session_id.text().as_str(),
                                "@noteId": note_id.text().as_str(),
                            },
                            stored_note_of,
                        )
                        .optional()?,
                )
            })
            .await
    }

    // Runs `change` behind the session's existence check, then wakes the session's followers.
    async fn write(
        &self,
        session_id: SessionId,
        change: WriteStatement,
    ) -> Result<StatementResult, SessionWriteError> {
        let result = write_while_session_exists(&self.writer, &session_id, change).await?;
        self.followers.wake(session_id);
        Ok(result)
    }
}

/// One host submission. Its snapshot remains held against concurrent edits until settlement.
pub struct HeldReview<'a> {
    hold: KeyHold<'a, SessionId>,
    number: ChangeRequestNumber,
    request_url: HostingAddress,
    pending: Vec<(ReviewNoteId, HostDraft)>,
    store: &'a SessionReviewNoteStore,
    notes: Vec<ReviewNote>,
}

impl HeldReview<'_> {
    /// Whether a previous submission needs reconciliation before any further writes.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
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
            .open_line_reader(*self.hold.key())
            .await?;
        let comparison = ReviewNoteComparison::Committed(CommittedReviewNoteComparison {
            scope: ReviewNoteScope::ChangeRequest,
            base: NonEmptyText::new(base.as_str().to_owned()).expect("a commit id"),
            head_commit_id: head,
            request_number: SafeInt::new(self.number.get()),
            request_url: Some(self.request_url.clone()),
        });
        let mut failures = Vec::new();
        for note in std::mem::take(&mut self.notes) {
            if note.side == ReviewNoteSide::Removed {
                let location = NoteLocation {
                    comparison: &comparison,
                    path: &note.path,
                    old_path: note.old_path.as_ref(),
                    side: note.side,
                    line: note.line,
                };
                let text = match &mut reader {
                    Some(reader) => reader.read(&location).await?,
                    None => None,
                };
                if text.as_deref() != Some(note.quote.as_str()) {
                    failures.push(ReviewNoteFailure {
                        note_id: note.note_id,
                        reason: NonEmptyText::new(
                            "The removed line differs in this request.".to_owned(),
                        )
                        .expect("a nonempty explanation"),
                    });
                    continue;
                }
            }
            self.notes.push(note);
        }
        Ok(failures)
    }

    /// Records the outcome and retires only accepted drafts in the same write. A failed append
    /// leaves the drafts intact and returns the storage error.
    pub async fn settle(
        self,
        appender: &SessionEventAppender,
        event: GitSettledPayload,
        posted: &[ReviewNoteId],
    ) -> Result<(), SessionEventEmitError> {
        let session = *self.hold.key();
        let draft = SessionEventDraft::of_session(session, &SessionEvent::GitSettled(event))?;
        let mut linkage = SessionEventLinkage::default();
        if !posted.is_empty() {
            // Keep the ids for idempotence and release the private draft text.
            linkage.transactional_prelude.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_review_notes SET sent=1, body='', quote='', publication=NULL
                    WHERE session_id=@sessionId AND sent=0
                    AND note_id IN (SELECT value FROM json_each(@noteIds))",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@sessionId", session.text().as_str()),
                    text_binding("@noteIds", &json!(posted).to_string()),
                ]),
                expected_row_count: Some(posted.len()),
            });
        }
        appender.append(draft, linkage).await?;
        if !posted.is_empty() {
            self.store.followers.wake(session);
        }
        Ok(())
    }
}

// The note as answered: its stored members and whether its line still reads as it quoted.
async fn note_of(
    stored: StoredNote,
    line_reader: Option<&mut NotedLineReader>,
) -> Result<ReviewNote, NotedLineError> {
    let line_text = match line_reader {
        Some(reader) => reader.read(&stored.location()).await?,
        None => None,
    };
    let stranded = line_text.as_deref() != Some(stored.quote.as_str());
    Ok(ReviewNote {
        comparison: stored.comparison,
        path: stored.path,
        old_path: stored.old_path,
        side: stored.side,
        line: stored.line,
        start_line: stored.start_line,
        note_id: stored.note_id,
        quote: stored.quote,
        body: stored.body,
        stranded,
        created_at: stored.created_at,
        updated_at: stored.updated_at,
    })
}

/// The refusal of `note_id`, which the session does not hold: it was sent, posted or deleted,
/// perhaps on another device.
fn review_note_not_found(note_id: ReviewNoteId) -> DomainError {
    DomainError::new(
        "This session holds no such review note.",
        RefusalCode::SessionReviewNoteNotFound,
    )
    .with_detail(json!({ "noteId": note_id }))
}

// The insert of the note `request` adds, quoting `quote`, made now.
fn insert_statement(request: &SessionReviewNoteAddRequest, quote: String) -> WriteStatement {
    let (scope, base, head_commit_id, working_tree_blob_id, request_number, request_url) =
        match &request.comparison {
            ReviewNoteComparison::Committed(committed) => (
                committed.scope,
                &committed.base,
                Some(committed.head_commit_id.as_str()),
                None,
                committed.request_number,
                committed.request_url.as_ref().map(|url| url.0.as_str()),
            ),
            ReviewNoteComparison::WorkingTree(working_tree) => (
                working_tree.scope,
                &working_tree.base,
                None,
                Some(working_tree.working_tree_blob_id.as_str()),
                working_tree.request_number,
                None,
            ),
        };
    let created_at = WireInstant::now();
    WriteStatement {
        sql: Cow::Borrowed(INSERT_NOTE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", request.session_id.text().as_str()),
            text_binding("@noteId", request.note_id.text().as_str()),
            text_binding("@scope", <&'static str>::from(scope)),
            text_binding("@base", base.as_str()),
            nullable_text_binding("@headCommitId", head_commit_id),
            nullable_text_binding("@workingTreeBlobId", working_tree_blob_id),
            optional_integer_binding("@requestNumber", request_number),
            nullable_text_binding("@requestUrl", request_url),
            text_binding("@path", request.path.as_str()),
            nullable_text_binding(
                "@oldPath",
                request.old_path.as_ref().map(FilesystemPath::as_str),
            ),
            text_binding("@side", <&'static str>::from(request.side)),
            (
                Cow::Borrowed("@line"),
                Value::Integer(i64::from(request.line)),
            ),
            optional_integer_binding("@startLine", request.start_line),
            (Cow::Borrowed("@quote"), Value::Text(quote)),
            text_binding("@body", request.body.as_str()),
            text_binding("@createdAt", created_at.as_str()),
        ]),
        expected_row_count: None,
    }
}

// A named binding of `number`, `NULL` when it is `None`.
fn optional_integer_binding(
    name: &'static str,
    number: Option<SafeInt<1>>,
) -> (Cow<'static, str>, Value) {
    (
        Cow::Borrowed(name),
        number.map_or(Value::Null, |number| Value::Integer(i64::from(number))),
    )
}

fn read_stored_notes(
    connection: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<StoredNote>> {
    connection
        .prepare_cached(SELECT_NOTES_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            stored_note_of,
        )?
        .collect()
}

/// A stored note's member that does not read as its type; it names the member only.
#[derive(Debug, thiserror::Error)]
#[error("the stored review note's {0} does not read")]
struct StoredNoteMemberInvalid(&'static str);

// Reads the columns `select_notes!` takes, in its order.
fn stored_note_of(row: &Row<'_>) -> rusqlite::Result<StoredNote> {
    let scope = text_column(row, 1, closed_word)?;
    let base = text_column(row, 2, |text| {
        NonEmptyText::new(text).ok_or(StoredNoteMemberInvalid("base"))
    })?;
    let head_commit_id = optional_text_column(row, 3, git_object_id)?;
    let working_tree_blob_id = optional_text_column(row, 4, git_object_id)?;
    let request_number = optional_safe_int_column(row, 5)?;
    // The table holds exactly one of the head commit and the working file's blob.
    let comparison = match (head_commit_id, working_tree_blob_id) {
        (Some(head_commit_id), _) => {
            ReviewNoteComparison::Committed(CommittedReviewNoteComparison {
                scope,
                base,
                head_commit_id,
                request_number,
                request_url: optional_text_column(row, 15, |text| {
                    sidekicks_contracts::web_address::WebAddress::new(&text)
                        .map(HostingAddress)
                        .ok_or(StoredNoteMemberInvalid("request url"))
                })?,
            })
        }
        (None, Some(working_tree_blob_id)) => {
            ReviewNoteComparison::WorkingTree(WorkingTreeReviewNoteComparison {
                scope,
                base,
                working_tree_blob_id,
                request_number,
            })
        }
        (None, None) => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                3,
                Type::Null,
                Box::new(StoredNoteMemberInvalid("comparison")),
            ));
        }
    };
    Ok(StoredNote {
        publication: optional_text_column(row, 16, |text| {
            serde_json::from_str(&text).map_err(StoredJsonFault::from)
        })?,
        note_id: text_column(row, 0, |text| ReviewNoteId::new(&text))?,
        comparison,
        path: text_column(row, 6, FilesystemPath::new)?,
        old_path: optional_text_column(row, 7, FilesystemPath::new)?,
        side: text_column(row, 8, closed_word)?,
        line: safe_int_column(row, 9)?,
        start_line: optional_safe_int_column(row, 10)?,
        quote: row.get(11)?,
        body: text_column(row, 12, |text| {
            NonEmptyText::new(text).ok_or(StoredNoteMemberInvalid("body"))
        })?,
        created_at: text_column(row, 13, WireInstant::try_from)?,
        updated_at: text_column(row, 14, WireInstant::try_from)?,
    })
}

fn git_object_id(text: String) -> Result<GitObjectId, StoredNoteMemberInvalid> {
    GitObjectId::new(text).ok_or(StoredNoteMemberInvalid("commit or blob id"))
}
