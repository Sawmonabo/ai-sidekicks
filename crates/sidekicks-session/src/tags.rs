//! A session's tags: any number per session, across projects, kept as written and matched on their
//! case fold, so `Billing` and `billing` are one tag.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::{Connection, Row};
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::tags::{
    SessionTagListRequest, SessionTagListResponse, SessionTagRequest,
};
use sidekicks_contracts::tag::{Tag, TagList};
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use crate::directory::lookups::{
    SESSION_CHANGE_STATEMENT_INDEX, SessionWriteError, write_session_changes,
};
use crate::follower_wakes::{FollowerWake, SessionFollowerWakes};

/// The statements the service's reads run: the tags in use.
pub const SESSION_TAG_SERVICE_STATEMENT_CAPACITY: usize = 1;

// The array costs two brackets, each JSON string's UTF-8 bytes and a comma for each old
// tag. Check in the insert so racing additions cannot both spend the same remaining bytes.
// A duplicate counts as success even if older data is over budget. Keeping the original
// spelling also leaves the search index alone.
const ADD_TAG_SQL: &str = "INSERT INTO session_tags (session_id, tag, tag_folded)
  SELECT @sessionId, @tag, @tagFolded
   WHERE EXISTS (SELECT 1 FROM session_tags WHERE session_id = @sessionId AND tag_folded = @tagFolded)
      OR 2 + length(CAST(json_quote(@tag) AS BLOB)) +
         (SELECT COALESCE(SUM(length(CAST(json_quote(tag) AS BLOB)) + 1), 0)
            FROM session_tags WHERE session_id = @sessionId) <= @maxBytes
  ON CONFLICT (session_id, tag_folded) DO UPDATE SET tag = session_tags.tag";

const REMOVE_TAG_SQL: &str =
    "DELETE FROM session_tags WHERE session_id = @sessionId AND tag_folded = @tagFolded";

// One spelling per tag in use, in the fold's order.
const TAGS_IN_USE_SQL: &str = "SELECT MIN(tag) AS tag FROM session_tags
  WHERE tag_folded > ? GROUP BY tag_folded ORDER BY tag_folded";

const SELECT_TAGS_SQL: &str =
    "SELECT tag FROM session_tags WHERE session_id = ? ORDER BY tag_folded";

/// A stored tag that is not a tag, which only a write outside the tag verbs can leave.
#[derive(Debug, thiserror::Error)]
#[error("the stored tag is not a tag")]
struct NotATag;

fn read_tag(row: &Row<'_>) -> rusqlite::Result<Tag> {
    text_column(row, 0, |text| Tag::new(text).ok_or(NotATag))
}

fn tag_list(tags: Vec<Tag>) -> TagList {
    TagList(UniqueList::new(tags).expect("a tag list has no count bound"))
}

/// Reads the session's original spellings in case-fold order. Fails for a malformed row
/// or a failed SQLite read.
pub(crate) fn read_session_tags(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<TagList> {
    reader
        .prepare_cached(SELECT_TAGS_SQL)?
        .query_map([session_id.text().as_str()], read_tag)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map(tag_list)
}

/// Why a tag change or the tags in use failed; a refused change keeps nothing.
#[derive(Debug, thiserror::Error)]
pub enum SessionTagError {
    /// The session is not one this daemon holds (`session.notFound`), or the write was not kept.
    #[error(transparent)]
    Write(#[from] SessionWriteError),
    /// Adding the tag would put the session's tags over the page budget.
    #[error("the session's tags would exceed the response byte limit")]
    LimitReached,
    /// SQLite refused the read, or a stored tag is not a tag.
    #[error("a read of the tags in use failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

impl From<SessionTagError> for HandlerError {
    /// A change refused for its session answers as that refusal does; a failed read is a fault in
    /// the daemon.
    fn from(error: SessionTagError) -> Self {
        match error {
            SessionTagError::Write(write) => write.into(),
            SessionTagError::LimitReached => Self::Refused(DomainError::new(
                "This tag would exceed the byte limit for this session’s tags. Remove a tag or try a shorter one.",
                RefusalCode::SessionTagLimitReached,
            )),
            fault @ (SessionTagError::Database(_) | SessionTagError::Pool(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

/// Adds, removes and lists session tags, reading through the daemon's read pool and writing
/// through its writer.
pub struct SessionTagService {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    followers: Arc<SessionFollowerWakes>,
}

impl SessionTagService {
    /// The service reading through `pool` and writing through `writer`.
    pub fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self {
            pool,
            writer,
            followers: Arc::default(),
        }
    }

    /// Tags the session, preserving an existing spelling. Fails on a missing session,
    /// a refused write or an addition that would exceed the response byte limit.
    pub async fn add(&self, request: &SessionTagRequest) -> Result<(), SessionTagError> {
        let mut bindings = tag_bindings(request);
        bindings.push(text_binding("@tag", request.tag.as_str()));
        bindings.push((
            Cow::Borrowed("@maxBytes"),
            i64::try_from(PAGE_MAX_BYTES)
                .expect("page budget fits SQLite")
                .into(),
        ));
        let change = WriteStatement {
            sql: Cow::Borrowed(ADD_TAG_SQL),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        match self.change(request.session_id, change).await {
            Err(SessionWriteError::Write(WriteError::Refused {
                statement_index: SESSION_CHANGE_STATEMENT_INDEX,
                ..
            })) => Err(SessionTagError::LimitReached),
            result => result.map_err(SessionTagError::from),
        }
    }

    /// Removes a tag ignoring case, including from an oversized set. Fails on a missing
    /// session or a refused write. An absent tag is already gone.
    pub async fn remove(&self, request: &SessionTagRequest) -> Result<(), SessionTagError> {
        let change = WriteStatement {
            sql: Cow::Borrowed(REMOVE_TAG_SQL),
            bindings: StatementBindings::Named(tag_bindings(request)),
            expected_row_count: None,
        };
        self.change(request.session_id, change)
            .await
            .map_err(SessionTagError::from)
    }

    async fn change(
        &self,
        session_id: SessionId,
        change: WriteStatement,
    ) -> Result<(), SessionWriteError> {
        let followers = Arc::clone(&self.followers);
        write_session_changes(
            &self.writer,
            &session_id,
            [change],
            Some(Box::new(move |_| followers.wake(session_id))),
        )
        .await?;
        Ok(())
    }

    /// Subscribe before the first read so a racing commit always leaves another wake.
    pub fn follow(self: &Arc<Self>, session_id: SessionId) -> SessionTagFollow {
        SessionTagFollow {
            service: Arc::clone(self),
            session_id,
            wake: self.followers.add(session_id),
        }
    }

    /// One page of the tags in use for `Add tag`. Fails for a malformed row or a failed
    /// pool or database read.
    pub async fn list(
        &self,
        request: SessionTagListRequest,
    ) -> Result<SessionTagListResponse, SessionTagError> {
        self.pool
            .read(ReadLength::Long, move |connection| {
                let after = request
                    .after_tag
                    .map(|tag| fold_name(tag.as_str()))
                    .unwrap_or_default();
                let mut statement = connection.prepare_cached(TAGS_IN_USE_SQL)?;
                let mut tags = Vec::new();
                // Once even the unquoted text fills a frame, the candidates include a
                // continuation. Charge quotes, escapes and separators with the shared pager.
                let mut bytes = 0;
                for row in statement.query_map([after], read_tag)? {
                    let tag = row?;
                    bytes += tag.as_str().len();
                    tags.push(tag);
                    if bytes >= PAGE_MAX_BYTES {
                        break;
                    }
                }
                let count = count_entries_fitting_one_frame(
                    &tags,
                    tags.len(),
                    PAGE_MAX_BYTES,
                    json_utf8_byte_length,
                )
                .expect("tags serialize as strings");
                let has_more = count < tags.len();
                tags.truncate(count);
                Ok(SessionTagListResponse {
                    tags: tag_list(tags),
                    has_more,
                })
            })
            .await
    }
}

fn tag_bindings(request: &SessionTagRequest) -> Vec<(Cow<'static, str>, rusqlite::types::Value)> {
    vec![
        text_binding("@sessionId", request.session_id.text().as_str()),
        text_binding("@tagFolded", &fold_name(request.tag.as_str())),
    ]
}

/// One context subscriber's tag wake. Bursts of edits coalesce until it can read again.
pub struct SessionTagFollow {
    service: Arc<SessionTagService>,
    session_id: SessionId,
    wake: FollowerWake,
}

impl SessionTagFollow {
    /// Waits for a commit to this session's tags.
    pub async fn changed(&self) {
        self.wake.notified().await;
    }

    /// Reads all current tags. Fails for a malformed row or a failed pool or database read.
    pub async fn read(&self) -> Result<TagList, SessionTagError> {
        let id = self.session_id;
        self.service
            .pool
            .read(ReadLength::Long, move |connection| {
                Ok(read_session_tags(connection, &id)?)
            })
            .await
    }
}

impl Drop for SessionTagFollow {
    fn drop(&mut self) {
        self.service.followers.remove(self.session_id, &self.wake);
    }
}
