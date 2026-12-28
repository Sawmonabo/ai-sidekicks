//! The review notes a session holds on its diff's lines, one `session_review_notes` row per note,
//! kept with the session beside its draft so a half-written review reaches the person's other
//! devices. The client mints a note's id, so a resent add answers the note already held.
//!
//! Whether a note is stranded is never stored. Each read finds the original comparison, file
//! and line again. A missing comparison or a different quote leaves the note stranded.
//!
//! A follower gets the whole set at once, then again after each note change and each change to the
//! folder the session works in. Each follower reads on a task of its own, one read at a time, and a
//! burst of changes during a read costs one more read, never one per change.

use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{
    CommittedReviewNoteComparison, ReviewNote, ReviewNoteComparison, ReviewNoteId, ReviewNoteSet,
    ReviewNoteSide, SessionReviewNoteAddRequest, SessionReviewNoteDeleteRequest,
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
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::retry::waits::retry_wait;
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
use sidekicks_workspace::git::diff::DiffError;
use sidekicks_workspace::git::worktree::watch::WatchSubscription;

use crate::directory::lookups::{
    SESSION_CHANGE_STATEMENT_INDEX, SessionWriteError, session_exists, write_while_session_exists,
};
use crate::follower_wakes::{FollowerReadFailure, SessionFollowerWakes, send_each_read};
use crate::review_note::diff_line::{NoteLocation, NotedLineReader};

// All exits erase the private payload in the same write that retires the id.
macro_rules! retire_notes {
    ($selection:literal) => {
        concat!(
            "UPDATE session_review_notes SET retired = 1, scope = NULL, base = NULL,
               head_commit_id = NULL, working_tree_blob_id = NULL, request_number = NULL,
               request_url = NULL, review_branch = NULL, path = NULL, old_path = NULL, side = NULL, line = NULL,
               start_line = NULL, quote = NULL, body = NULL, created_at = NULL, updated_at = NULL
             WHERE retired = 0 AND session_id = @sessionId AND ",
            $selection
        )
    };
}

mod publication;

pub use publication::{HeldReview, ReviewAttempt};

/// The statements the store's reads prepare on a read connection: the session's notes, one note,
/// pending submissions, a settled receipt and whether the session has a row.
pub const REVIEW_NOTE_STORE_STATEMENT_CAPACITY: usize = 5;

// The note columns every read takes, in the order `stored_note_of` reads them.
macro_rules! select_notes {
    ($rest:literal) => {
        concat!(
            "SELECT note_id, scope, base, head_commit_id, working_tree_blob_id, request_number,
                    path, old_path, side, line, start_line, quote, body, created_at, updated_at,
                    request_url, retired, review_branch
               FROM session_review_notes ",
            $rest
        )
    };
}

const SELECT_NOTES_SQL: &str =
    select_notes!("WHERE retired = 0 AND session_id = @sessionId ORDER BY created_at, note_id");

const SELECT_NOTE_SQL: &str = select_notes!("WHERE session_id = @sessionId AND note_id = @noteId");

// A note added again under its id is kept as held.
const INSERT_NOTE_SQL: &str = "INSERT INTO session_review_notes (session_id, note_id, scope, base,
    head_commit_id, working_tree_blob_id, request_number, path, old_path, side, line, start_line,
    quote, body, created_at, updated_at, request_url, review_branch)
  VALUES (@sessionId, @noteId, @scope, @base, @headCommitId, @workingTreeBlobId, @requestNumber,
    @path, @oldPath, @side, @line, @startLine, @quote, @body, @createdAt, @updatedAt, @requestUrl, @reviewBranch)
  ON CONFLICT (session_id, note_id) DO NOTHING";

const UPDATE_BODY_SQL: &str =
    "UPDATE session_review_notes SET body = @body, updated_at = @updatedAt
  WHERE retired = 0 AND session_id = @sessionId AND note_id = @noteId
    AND updated_at = @originalTime AND body = @originalBody";

const RETIRE_NOTES_SQL: &str = retire_notes!(
    "(note_id, updated_at, body) IN (
    SELECT json_extract(value, '$.noteId'), json_extract(value, '$.updatedAt'),
           json_extract(value, '$.body') FROM json_each(@notes)
  )
  RETURNING note_id"
);

/// Why the session's working folder could not be read or followed for its notes; the
/// implementation's own failure is kept as the cause.
#[derive(Debug, thiserror::Error)]
#[error("the session's working folder could not be read or followed for its review notes")]
pub struct ReviewNoteFolderError(#[source] pub(crate) Box<dyn Error + Send + Sync>);

/// The live project and the verification required before using any quotes from it.
pub(crate) struct CheckedNoteReader<'a> {
    /// Reader opened on the original registered checkout.
    pub(crate) reader: NotedLineReader,
    /// Checks the session, registration and working folder again after the read.
    pub(crate) recheck: BoxFuture<'a, bool>,
}

/// Reads and watches of the session's live project.
pub(crate) trait ReviewNoteFolders: Send + Sync {
    /// A missing or unavailable project leaves the stored notes stranded.
    fn open_line_reader(
        &self,
        session_id: SessionId,
        url: Option<HostingAddress>,
    ) -> BoxFuture<'_, Option<CheckedNoteReader<'_>>>;

    /// Calls `on_change` on each change until the subscription drops, waiting through periods
    /// with no folder. An unavailable watch can be retried. Other failures stop the follow.
    fn follow_working_folder(
        &self,
        session_id: SessionId,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> BoxFuture<'_, Result<Option<WatchSubscription>, ReviewNoteFolderError>>;
}

/// Why a review note call was refused or failed; a refused change keeps nothing.
#[derive(Debug, thiserror::Error)]
pub enum ReviewNoteStoreError {
    /// A session, note or comparison is missing, or pending publication prevents editing.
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
    Line(#[from] DiffError),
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

    fn into_note(self, stranded: bool) -> ReviewNote {
        ReviewNote {
            comparison: self.comparison,
            path: self.path,
            old_path: self.old_path,
            side: self.side,
            line: self.line,
            start_line: self.start_line,
            note_id: self.note_id,
            quote: self.quote,
            body: self.body,
            stranded,
            created_at: self.created_at,
            updated_at: self.updated_at,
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

    /// Returns an already held note on retry. For a new note the caller verifies the checkout
    /// and comparison around the quote read. Refuses a missing session, note or reviewed line.
    /// Fails if the folder, line or database cannot be read or the note cannot be written.
    pub async fn add<F: Future<Output = Result<(), DomainError>>>(
        &self,
        request: &SessionReviewNoteAddRequest,
        verify: impl Fn() -> F,
    ) -> Result<SessionReviewNoteResponse, ReviewNoteStoreError> {
        let session_id = request.session_id;
        let _change = self.changes.acquire(session_id).await;
        let note_id = request.note_id;
        if let Some(held) = self.read_note(session_id, note_id).await? {
            return Ok(SessionReviewNoteResponse {
                note: self.resolve_one(session_id, held).await,
            });
        }
        verify().await?;
        let location = NoteLocation {
            comparison: &request.comparison,
            path: &request.path,
            old_path: request.old_path.as_ref(),
            side: request.side,
            line: request.line,
        };
        let quote = self
            .quote(session_id, location)
            .await
            .ok_or_else(|| unavailable("This line changed. Reload the comparison."))?;
        verify().await?;
        let now = WireInstant::now();
        let note = ReviewNote {
            comparison: request.comparison.clone(),
            path: request.path.clone(),
            old_path: request.old_path.clone(),
            side: request.side,
            line: request.line,
            start_line: request.start_line,
            note_id,
            quote,
            body: request.body.clone(),
            stranded: false,
            created_at: now.clone(),
            updated_at: now,
        };
        let added = self
            .write(session_id, insert_note(session_id, &note))
            .await?;
        if added.row_count == 0 {
            return Err(review_note_not_found(note_id).into());
        }
        Ok(SessionReviewNoteResponse { note })
    }

    /// Replaces the original words unless the note changed or is awaiting publication.
    /// Fails on an unknown session, missing note, read or write failure.
    pub async fn update(
        &self,
        request: SessionReviewNoteUpdateRequest,
    ) -> Result<SessionReviewNoteResponse, ReviewNoteStoreError> {
        let SessionReviewNoteUpdateRequest {
            session_id,
            original,
            body,
        } = request;
        let note_id = original.note_id;
        let _change = self.changes.acquire(session_id).await;
        self.require_editable(session_id, &[note_id]).await?;
        let held = self
            .read_note(session_id, note_id)
            .await?
            .ok_or_else(|| review_note_not_found(note_id))?;
        let mut note = self.resolve_one(session_id, held).await;
        let updated_at = WireInstant::now();
        let change = WriteStatement {
            sql: Cow::Borrowed(UPDATE_BODY_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@noteId", note_id.text().as_str()),
                text_binding("@originalTime", original.updated_at.as_str()),
                (
                    Cow::Borrowed("@originalBody"),
                    Value::Text(original.body.into_string()),
                ),
                text_binding("@body", body.as_str()),
                text_binding("@updatedAt", updated_at.as_str()),
            ]),
            expected_row_count: Some(1),
        };
        match self.write(session_id, change).await {
            Ok(_updated) => {}
            Err(SessionWriteError::Write(WriteError::Refused {
                statement_index: SESSION_CHANGE_STATEMENT_INDEX,
                ..
            })) => {
                return Err(if self.read_note(session_id, note_id).await?.is_some() {
                    unavailable("This note changed. Copy your edit before reopening the note.")
                } else {
                    review_note_not_found(note_id).into()
                });
            }
            Err(error) => return Err(error.into()),
        }
        note.body = body;
        note.updated_at = updated_at;
        Ok(SessionReviewNoteResponse { note })
    }

    /// Removes unchanged notes in one write and returns the ids it discarded.
    /// Refuses pending notes and unknown sessions. Fails when
    /// the write is not kept or a discarded id does not read.
    pub async fn delete(
        &self,
        request: SessionReviewNoteDeleteRequest,
    ) -> Result<SessionReviewNoteDeleteResponse, ReviewNoteStoreError> {
        let session_id = request.session_id;
        let _change = self.changes.acquire(session_id).await;
        let notes = request.notes.as_slice();
        let ids: Vec<_> = notes.iter().map(|note| note.note_id).collect();
        self.require_editable(session_id, &ids).await?;
        let change = WriteStatement {
            sql: Cow::Borrowed(RETIRE_NOTES_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                (
                    Cow::Borrowed("@notes"),
                    Value::Text(serde_json::to_string(notes).expect("note versions contain text")),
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
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || folder_wake.notify_one());
        let mut subscription = match self
            .folders
            .follow_working_folder(session_id, Arc::clone(&notify))
            .await
        {
            Ok(subscription) => subscription,
            Err(error) => {
                self.followers.remove(session_id, &wake);
                return Err(error.into());
            }
        };
        // The first read: the whole set at once.
        wake.notify_one();
        let store = Arc::clone(self);
        let read_wake = Arc::clone(&wake);
        let reading = tokio::spawn(async move {
            let sending = send_each_read(
                read_wake,
                outlet,
                || store.read_notes(session_id),
                |_notes: &ReviewNoteSet| false,
            );
            tokio::pin!(sending);
            // The folder may be gone at subscribe time. Keep streaming durable edits while
            // the watch is unavailable and refresh once it can observe the project again.
            for attempt in 0.. {
                if subscription.is_some() {
                    sending.await;
                    break;
                }
                let retry = async {
                    tokio::time::sleep(retry_wait(attempt)).await;
                    store
                        .folders
                        .follow_working_folder(session_id, Arc::clone(&notify))
                        .await
                };
                let attached = tokio::select! {
                    () = &mut sending => break,
                    attached = retry => attached,
                };
                match attached {
                    Ok(watch) => {
                        subscription = watch;
                        if subscription.is_some() {
                            notify();
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the review note watch stopped");
                        break;
                    }
                }
            }
            drop(subscription);
        });
        let store = Arc::clone(self);
        Ok(Box::new(move || {
            reading.abort();
            store.followers.remove(session_id, &wake);
        }))
    }

    // The session's notes, oldest first, each with its stranded mark read now.
    async fn read_notes(
        &self,
        session_id: SessionId,
    ) -> Result<ReviewNoteSet, ReviewNoteStoreError> {
        let stored = self.stored_notes(session_id).await?;
        let pending_reviews = self
            .pending_reviews(session_id)
            .await?
            .into_iter()
            .map(
                |(request, receipt)| sidekicks_contracts::git::hosting::PendingReview {
                    host_kind: receipt.kind(),
                    note_ids: receipt.note_ids(),
                    request,
                },
            )
            .collect();
        Ok(ReviewNoteSet {
            pending_reviews,
            notes: self.resolve_lines(session_id, stored).await,
        })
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

    async fn quote(&self, session_id: SessionId, location: NoteLocation<'_>) -> Option<String> {
        let url = request_url(location.comparison).cloned();
        let reader = self.folders.open_line_reader(session_id, url).await;
        checked_quotes(reader, &[location]).await.pop().flatten()
    }

    async fn resolve_one(&self, session_id: SessionId, held: StoredNote) -> ReviewNote {
        let quote = self.quote(session_id, held.location()).await;
        let stranded = quote.as_deref() != Some(held.quote.as_str());
        held.into_note(stranded)
    }

    async fn resolve_lines(
        &self,
        session_id: SessionId,
        stored: Vec<StoredNote>,
    ) -> Vec<ReviewNote> {
        if stored.is_empty() {
            return Vec::new();
        }
        // A session can hold drafts for several attached repositories simultaneously.
        let mut groups = HashMap::<_, Vec<usize>>::new();
        for (index, note) in stored.iter().enumerate() {
            groups
                .entry(request_url(&note.comparison))
                .or_default()
                .push(index);
        }
        let mut quotes = vec![None; stored.len()];
        for (url, indices) in groups {
            let reader = self
                .folders
                .open_line_reader(session_id, url.cloned())
                .await;
            let locations: Vec<_> = indices
                .iter()
                .map(|&index| stored[index].location())
                .collect();
            for (index, quote) in indices
                .into_iter()
                .zip(checked_quotes(reader, &locations).await)
            {
                quotes[index] = quote;
            }
        }
        stored
            .into_iter()
            .zip(quotes)
            .map(|(note, quote)| {
                let stranded = quote.as_deref() != Some(note.quote.as_str());
                note.into_note(stranded)
            })
            .collect()
    }

    // The note `note_id` of the session, `None` when it holds none.
    async fn read_note(
        &self,
        session_id: SessionId,
        note_id: ReviewNoteId,
    ) -> Result<Option<StoredNote>, ReviewNoteStoreError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                if !session_exists(connection, &session_id)? {
                    return Err(ReviewNoteStoreError::from(session_not_found(&session_id)));
                }
                let result = connection
                    .prepare_cached(SELECT_NOTE_SQL)?
                    .query_row(
                        named_params! {
                            "@sessionId": session_id.text().as_str(),
                            "@noteId": note_id.text().as_str(),
                        },
                        |row| {
                            if row.get::<_, bool>(16)? {
                                Ok(None)
                            } else {
                                stored_note_of(row).map(Some)
                            }
                        },
                    )
                    .optional()?;
                match result {
                    Some(None) => Err(review_note_not_found(note_id).into()),
                    Some(Some(note)) => Ok(Some(note)),
                    None => Ok(None),
                }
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

fn request_url(comparison: &ReviewNoteComparison) -> Option<&HostingAddress> {
    match comparison {
        ReviewNoteComparison::Committed(pair) => pair.request_url.as_ref(),
        ReviewNoteComparison::WorkingTree(_) => None,
    }
}

// A missing, replaced or unavailable checkout strands its notes. The session's stored
// words and pending reviews stay available even when no comparison can be read.
async fn checked_quotes(
    source: Option<CheckedNoteReader<'_>>,
    locations: &[NoteLocation<'_>],
) -> Vec<Option<String>> {
    if let Some(CheckedNoteReader { reader, recheck }) = source {
        let quotes = Box::pin(reader.read(locations)).await;
        if recheck.await {
            return quotes;
        }
    }
    vec![None; locations.len()]
}

fn unavailable(message: &str) -> ReviewNoteStoreError {
    DomainError::new(message, RefusalCode::GitActionUnavailable).into()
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

/// Read unsent notes without granting publication rights or probing the checkout.
pub(crate) fn portable_notes(
    reader: &Connection,
    session: &SessionId,
) -> rusqlite::Result<Vec<ReviewNote>> {
    Ok(read_stored_notes(reader, session)?
        .into_iter()
        .map(|note| note.into_note(false))
        .collect())
}

/// Store a note with its original quote and timestamps. A repeated id keeps the first note.
pub(crate) fn insert_note(session: SessionId, note: &ReviewNote) -> WriteStatement {
    let branch = match &note.comparison {
        ReviewNoteComparison::Committed(committed) => committed
            .branch
            .as_ref()
            .map(|branch| json!(branch).to_string()),
        ReviewNoteComparison::WorkingTree(_) => None,
    };
    let (scope, base, head_commit_id, working_tree_blob_id, request_number, request_url) =
        match &note.comparison {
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
                working_tree
                    .working_tree_blob_id
                    .as_ref()
                    .map(GitObjectId::as_str),
                working_tree.request_number,
                None,
            ),
        };
    WriteStatement {
        sql: Cow::Borrowed(INSERT_NOTE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session.text().as_str()),
            text_binding("@noteId", note.note_id.text().as_str()),
            text_binding("@scope", <&'static str>::from(scope)),
            text_binding("@base", base.as_str()),
            nullable_text_binding("@headCommitId", head_commit_id),
            nullable_text_binding("@workingTreeBlobId", working_tree_blob_id),
            optional_integer_binding("@requestNumber", request_number),
            nullable_text_binding("@requestUrl", request_url),
            nullable_text_binding("@reviewBranch", branch.as_deref()),
            text_binding("@path", note.path.as_str()),
            nullable_text_binding(
                "@oldPath",
                note.old_path.as_ref().map(FilesystemPath::as_str),
            ),
            text_binding("@side", <&'static str>::from(note.side)),
            (Cow::Borrowed("@line"), Value::Integer(i64::from(note.line))),
            optional_integer_binding("@startLine", note.start_line),
            text_binding("@quote", &note.quote),
            text_binding("@body", note.body.as_str()),
            text_binding("@createdAt", note.created_at.as_str()),
            text_binding("@updatedAt", note.updated_at.as_str()),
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

#[derive(Debug, thiserror::Error)]
#[error("the stored review note's review branch does not read")]
struct InvalidReviewBranch(#[source] StoredJsonFault);

// Reads the columns `select_notes!` takes, in its order.
fn stored_note_of(row: &Row<'_>) -> rusqlite::Result<StoredNote> {
    let scope = text_column(row, 1, closed_word)?;
    let base = text_column(row, 2, git_object_id)?;
    let head_commit_id = optional_text_column(row, 3, git_object_id)?;
    let working_tree_blob_id = optional_text_column(row, 4, git_object_id)?;
    let request_number = optional_safe_int_column(row, 5)?;
    // The schema permits both ids to be absent only on a working deletion.
    let comparison = match head_commit_id {
        Some(head_commit_id) => ReviewNoteComparison::Committed(CommittedReviewNoteComparison {
            scope,
            base,
            head_commit_id,
            request_number,
            branch: optional_text_column(row, 17, |text| {
                serde_json::from_str(&text).map_err(|error| InvalidReviewBranch(error.into()))
            })?,
            request_url: optional_text_column(row, 15, |text| {
                sidekicks_contracts::web_address::WebAddress::new(&text)
                    .map(HostingAddress)
                    .ok_or(StoredNoteMemberInvalid("request url"))
            })?,
        }),
        None => ReviewNoteComparison::WorkingTree(WorkingTreeReviewNoteComparison {
            scope,
            base,
            working_tree_blob_id,
            request_number,
        }),
    };
    Ok(StoredNote {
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
