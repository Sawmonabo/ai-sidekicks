//! The text the search index holds for each source row, read from the database as it is now: a
//! settled message's text, a tool call's name and arguments, a session's title, a group's name and
//! a tag, with a tag's fold and its session's last activity beside it. A row's stored body is read
//! only when its text is wanted, a frame at a time into pages, so no more than a page of it is held
//! at once. The outbox applier, the rebuild and the hit reader all read rows here, so a hit's line
//! is marked on the same pages the index saw. A log row belongs to its session through the
//! session's directory row; a log row of a session with none, which only the daemon's own sentinel
//! session lacks, is no index row, and neither is a row in a range its session skipped past as
//! damaged. A row a value of which does not read as its type, such as text that is not UTF-8, its
//! payload's text, body encoding or length or its stored body, is no index row either: a read
//! hands it back damaged on rusqlite's conversion or UTF-8 error, so every reader passes it over
//! alike, and only SQLite's refusal of a read fails it.

use std::collections::{HashMap, HashSet};
use std::mem;
use std::ops::ControlFlow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, named_params};
use serde::de::DeserializeOwned;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::search::TRANSCRIPT_SEARCH_EVENTS;
use sidekicks_contracts::wire::integer::MAX_SAFE_SIGNED_INTEGER;
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_search::index::{IndexRowKind, IndexRowTag, find_page_end};
use sidekicks_std::number::LocalNumberFormat;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, unsigned_integer_column, wrong_type_failure,
};
use sidekicks_store::events::content::codec::{
    StoredBodyPlace, stored_body_encoding_sql, stored_body_length_sql, stored_body_place_sql,
};
use sidekicks_store::events::session::read::readable_event_sql;
use sidekicks_store::transcript::rejoin::row_condition_sql;

use crate::messaging::exchanges::ended_exchange_sql;
use crate::search::index::columns::{
    index_key_of, index_key_sql, index_row_kind_of, source_rowid_of, sqlite_rowid,
};
use crate::transcript::tool::{self, Display};

/// The event types searched inside a conversation, including the ones omitted across sessions.
pub(crate) static INDEXED_EVENT_TYPES_SQL: LazyLock<String> = LazyLock::new(|| {
    sql_list_of(
        TRANSCRIPT_SEARCH_EVENTS
            .iter()
            .copied()
            .map(SessionEventType::as_str),
    )
});

/// The most rows one batch handed to the index carries. A durable commit costs about the same
/// whatever its size, so a batch takes as many rows as can comfortably sit in memory while one
/// apply runs.
pub(crate) const INDEX_BATCH_ROW_LIMIT: usize = 50_000;

/// The text, in UTF-8 bytes, past which a batch handed to the index takes no further rows: 16 MiB,
/// so a batch of long messages holds near that in memory while one apply runs.
pub(crate) const INDEX_BATCH_TEXT_LIMIT: usize = 16 * 1024 * 1024;

// A log row's text before its body: a person's words, nothing before an agent's reply, or a tool's
// name; none for a payload that is not JSON, which `json_extract` would refuse with an error.
static EVENT_TEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    let user_message = SessionEventType::UserMessageSent.as_str();
    let agent_message = SessionEventType::AgentMessageSent.as_str();
    let reasoning = SessionEventType::AgentThinkingUpdated.as_str();
    let tool_call = SessionEventType::AgentToolCallInvoked.as_str();
    format!(
        "CASE
           WHEN NOT json_valid(event.payload) THEN NULL
           WHEN event.type = '{user_message}' THEN json_extract(event.payload, '$.message')
           WHEN event.type IN ('{agent_message}', '{reasoning}')
             THEN CASE WHEN event.content_payload IS NOT NULL THEN '' END
           WHEN event.type = '{tool_call}' THEN json_extract(event.payload, '$.toolName')
           WHEN event.type = '{interrupted}' AND json_extract(event.payload, '$.cause') IS NULL
             AND {exchange}
             THEN NULL
           ELSE event.payload
         END",
        interrupted = SessionEventType::AgentTurnInterrupted.as_str(),
        exchange = ended_exchange_sql(
            "event.session_id",
            "event.run_id",
            "event.turn_number",
            &readable_event_sql("exchange"),
        ),
    )
});

// A log row's body, which a page read decodes a frame at a time after its text: an agent's reply,
// or a tool's arguments after a space; the separator, then where the body is stored, as
// `StoredBodyPlace` reads it: the row's rowid when it holds a body, its encoding and its length.
static EVENT_BODY_SQL: LazyLock<String> = LazyLock::new(|| {
    let agent_message = SessionEventType::AgentMessageSent.as_str();
    let reasoning = SessionEventType::AgentThinkingUpdated.as_str();
    let tool_call = SessionEventType::AgentToolCallInvoked.as_str();
    format!(
        "CASE WHEN event.type = '{tool_call}' THEN ' ' ELSE '' END,
           CASE WHEN json_valid(event.payload)
                 AND event.type IN ('{agent_message}', '{reasoning}', '{tool_call}')
                 AND event.content_payload IS NOT NULL
                THEN event.rowid END,
           CASE WHEN json_valid(event.payload) THEN {encoding} END,
           CASE WHEN json_valid(event.payload) THEN {length} END",
        encoding = stored_body_encoding_sql("event"),
        length = stored_body_length_sql("event"),
    )
});

// A provider can continue a message across events. Each piece is read one frame at a time,
// using the same row anchor and damage boundaries as the transcript.
static CONTINUATIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM session_events AS first
           JOIN session_events AS piece
             ON piece.session_id = first.session_id
            AND piece.joins_sequence = coalesce(first.joins_sequence, first.sequence)
            AND piece.sequence > first.sequence
          WHERE first.rowid = @rowid AND piece.content_payload IS NOT NULL
            AND json_valid(piece.payload) AND {}
          ORDER BY piece.sequence",
        stored_body_place_sql("piece"),
        readable_event_sql("piece"),
    )
});

// Both joined pieces and a late tool label can change what matches before a damage point.
static CUT_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.rowid FROM session_events AS event
          WHERE event.session_id = @session_id AND {readable}
            AND event.join_key IS NOT NULL AND event.type IN ({types}) AND {is_row}
            AND EXISTS (
              SELECT 1 FROM session_events AS piece
               WHERE piece.session_id = event.session_id
                 AND piece.joins_sequence = coalesce(event.joins_sequence, event.sequence)
                 AND piece.sequence >= @read_bound)
          UNION SELECT event.rowid FROM session_events AS later
            JOIN session_events AS event ON event.rowid = {opening}
           WHERE later.session_id = @session_id AND later.sequence >= @read_bound
             AND {changes} AND {readable}",
        opening = tool::opening_sql("later"),
        changes = tool::changes_sql("later"),
        readable = readable_event_sql("event"),
        types = INDEXED_EVENT_TYPES_SQL.as_str(),
        is_row = row_condition_sql("event"),
    )
});

// The rowid of the session's newest log row before a position: one entry of the session's
// sequence index. A deleted row's rowid can come back on a later row, but a new row is appended at
// its session's next sequence with a rowid above every rowid then held, so within a session the
// rows held keep rowid order and log order alike, and that row's rowid is the highest before it.
const LAST_ROWID_BEFORE_SQL: &str = "
  SELECT rowid FROM session_events WHERE session_id = ? AND sequence < ?
   ORDER BY sequence DESC LIMIT 1";

// The columns a row other than a tag holds none of.
const NO_TAG_SQL: &str = "NULL AS tag_fold, NULL AS session_last_activity_at";

// The body columns a row other than a log row holds none of.
const NO_BODY_SQL: &str = "NULL, NULL, NULL, NULL, FALSE, NULL, NULL";

// Where the body columns start, after the key, owner, text, log position and tag columns.
const BODY_COLUMN: usize = 7;

/// What one batch handed to the index may still take: rows, and text in UTF-8 bytes. Each read of
/// a batch takes what it reads from the one room, so the reads share its limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndexBatchRoom {
    /// The rows the batch may still take.
    pub(crate) rows: usize,
    /// The text, in UTF-8 bytes, the batch may still take.
    pub(crate) text_bytes: usize,
}

impl IndexBatchRoom {
    // Whether the batch can take no further row.
    fn is_full(self) -> bool {
        self.rows == 0 || self.text_bytes == 0
    }
}

/// The room of a batch nothing has been read into yet.
pub(crate) fn empty_index_batch_room() -> IndexBatchRoom {
    IndexBatchRoom {
        rows: INDEX_BATCH_ROW_LIMIT,
        text_bytes: INDEX_BATCH_TEXT_LIMIT,
    }
}

/// A source row as the index holds it, and where a log row sits in its session's log.
#[derive(Clone, Debug)]
pub(crate) struct SourceRow {
    /// The row's index key.
    pub(crate) key: u64,
    /// What the row holds.
    pub(crate) kind: IndexRowKind,
    /// The session the row belongs to; for a group's name, the group.
    pub(crate) owner_key: u64,
    /// The row's text as the database holds it now before its stored body, the body's separator
    /// included: all of its text when it has no body.
    pub(crate) text: String,
    /// Where a log row's stored body sits, read only through [`IndexRowReader::for_each_page`];
    /// `None` on a row without one.
    pub(crate) body: Option<StoredBodyPlace>,
    continuation_bytes: u64,
    /// Reasoning and system messages belong only to a find in the open session.
    pub(crate) transcript_only: bool,
    /// A log row's id and position in its session's log; `None` on a title, group or tag.
    pub(crate) log_row: Option<LogRowPosition>,
    /// A tag row's fold and its session's last activity; `None` on every other row.
    pub(crate) tag: Option<IndexRowTag>,
}

impl SourceRow {
    /// The row's text length in UTF-8 bytes, its body's as its payload states it.
    pub(crate) fn text_len(&self) -> usize {
        let body_len = self
            .body
            .as_ref()
            .and_then(|body| body.content_length)
            .unwrap_or(0)
            .saturating_add(self.continuation_bytes);
        self.text
            .len()
            .saturating_add(usize::try_from(body_len).unwrap_or(usize::MAX))
    }
}

/// A log row's event id and its sequence in its session's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogRowPosition {
    /// The event's id.
    pub(crate) event_id: String,
    /// The event's sequence in its session's log.
    pub(crate) sequence: i64,
}

/// A source row as a read finds it: whole, or damaged in a value of its own.
#[derive(Debug)]
pub(crate) enum SourceRowRead {
    /// Every value of the row read as its type.
    Whole(SourceRow),
    /// A value of the row did not read as its type.
    Damaged(DamagedSourceRow),
}

impl SourceRowRead {
    /// The row's index key.
    pub(crate) fn key(&self) -> u64 {
        match self {
            Self::Whole(row) => row.key,
            Self::Damaged(damaged) => damaged.key,
        }
    }

    /// The text the row charges to a batch's bound, in UTF-8 bytes: none for a damaged row.
    pub(crate) fn text_len(&self) -> usize {
        match self {
            Self::Whole(row) => row.text_len(),
            Self::Damaged(_) => 0,
        }
    }
}

/// A source row a value of which does not read as its type: its payload's text, body encoding or
/// length, its stored body or another column. It is no index row. Only rusqlite's conversion or
/// UTF-8 error makes one; SQLite's own refusal of a read stays a failed read.
#[derive(Debug)]
pub(crate) struct DamagedSourceRow {
    /// The row's index key.
    pub(crate) key: u64,
    /// The session the row belongs to; for a group's name, the group.
    pub(crate) owner_key: u64,
    /// A log row's sequence in its session's log; `None` on a title, group or tag.
    pub(crate) sequence: Option<i64>,
    /// The conversion or UTF-8 error the value failed with, keeping why.
    pub(crate) damage: rusqlite::Error,
}

/// Why [`IndexRowReader::for_each_page`] did not hand over every page of a row.
#[derive(Debug)]
pub(crate) enum PageReadError {
    /// The row's stored body is damaged.
    Damaged(DamagedSourceRow),
    /// SQLite refused the body's read.
    Refused(rusqlite::Error),
}

// How a read chooses its rows: the rows at some keys, or the next rows in order within a range of
// rowids.
#[derive(Clone, Copy)]
enum RowChoice {
    Keys,
    Between,
}

/// Reads index rows from their source tables on one connection. A row a value of which does not
/// read as its type, on rusqlite's conversion or UTF-8 error, is handed back damaged; SQLite's
/// refusal fails the read with its error.
pub(crate) struct IndexRowReader<'connection> {
    /// The connection the rows are read on.
    reader: &'connection Connection,
    find_descriptor: Option<&'connection ProviderDescriptorLookup>,
    numbers: LocalNumberFormat,
    live_children: HashMap<u64, u64>,
    is_transcript_search: bool,
    read_bound: i64,
}

impl<'connection> IndexRowReader<'connection> {
    /// A reader over `reader`.
    pub(crate) fn new(
        reader: &'connection Connection,
        find_descriptor: Option<&'connection ProviderDescriptorLookup>,
    ) -> Self {
        Self {
            reader,
            find_descriptor,
            numbers: LocalNumberFormat::of_locale(None),
            live_children: HashMap::new(),
            is_transcript_search: false,
            read_bound: MAX_SAFE_SIGNED_INTEGER,
        }
    }

    /// Stop before this sequence in every session read together, including joined body pieces.
    pub(crate) fn before(mut self, read_bound: i64) -> Self {
        self.read_bound = read_bound;
        self
    }

    /// The keys of rows spanning this session's damage point. Fails if SQLite refuses the read.
    pub(crate) fn cut_rows(&self, session_id: &SessionId) -> rusqlite::Result<HashSet<u64>> {
        if self.read_bound == MAX_SAFE_SIGNED_INTEGER {
            return Ok(HashSet::new());
        }
        let mut statement = self.reader.prepare_cached(&CUT_ROWS_SQL)?;
        let keys = statement.query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@read_bound": self.read_bound,
            },
            |row| {
                let rowid = unsigned_integer_column(row, 0)?;
                Ok(index_key_of(rowid, IndexRowKind::Event))
            },
        )?;
        keys.collect()
    }

    /// Resolve account names and child counts in the same snapshot as the transcript hits.
    pub(crate) fn with_transcript_text(
        mut self,
        numbers: LocalNumberFormat,
        live_children: HashMap<u64, u64>,
    ) -> Self {
        self.numbers = numbers;
        self.live_children = live_children;
        self.is_transcript_search = true;
        self
    }

    /// The highest rowid of the `kind` rows' source table, 0 when it holds none.
    pub(crate) fn last_rowid(&self, kind: IndexRowKind) -> rusqlite::Result<i64> {
        let highest: Option<i64> = self
            .reader
            .prepare_cached(last_rowid_sql(kind))?
            .query_row([], |row| row.get(0))?;
        Ok(highest.unwrap_or(0))
    }

    /// The highest key a log row of the session before `before_sequence` can have, so a log row's
    /// key above it sits at or past that position; `None` when the session has no row before it.
    /// Fails as SQLite refuses the read.
    pub(crate) fn highest_key_before(
        &self,
        session_id: &SessionId,
        before_sequence: i64,
    ) -> rusqlite::Result<Option<u64>> {
        let rowid = self
            .reader
            .prepare_cached(LAST_ROWID_BEFORE_SQL)?
            .query_row((session_id.text().as_str(), before_sequence), |row| {
                unsigned_integer_column(row, 0)
            })
            .optional()?;
        Ok(rowid.map(|rowid| index_key_of(rowid, IndexRowKind::Event)))
    }

    /// The rows at these keys as the database holds them now, each whole or damaged, by key. A key
    /// whose row is gone, or no longer holds text, has none.
    pub(crate) fn read_rows(
        &self,
        keys: impl IntoIterator<Item = u64>,
    ) -> rusqlite::Result<HashMap<u64, SourceRowRead>> {
        let mut rowids_by_kind: Vec<(IndexRowKind, Vec<u64>)> = Vec::new();
        for key in keys {
            let kind = index_row_kind_of(key);
            let rowid = source_rowid_of(key);
            match rowids_by_kind
                .iter_mut()
                .find(|(listed, _)| *listed == kind)
            {
                Some((_, rowids)) => rowids.push(rowid),
                None => rowids_by_kind.push((kind, vec![rowid])),
            }
        }
        let mut rows = HashMap::new();
        for (kind, rowids) in rowids_by_kind {
            let rowids = serde_json::to_string(&rowids)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            let mut statement = self
                .reader
                .prepare_cached(&row_sql(kind, RowChoice::Keys))?;
            let mut read = if kind == IndexRowKind::Event {
                statement.query(named_params! {
                    "@rowids": rowids, "@read_bound": self.read_bound,
                })?
            } else {
                statement.query(named_params! { "@rowids": rowids })?
            };
            while let Some(row) = read.next()? {
                let row = source_row_of(kind, row, self)?;
                rows.insert(row.key(), row);
            }
        }
        Ok(rows)
    }

    /// The `kind` rows past the source rowid `after_rowid` through `through_rowid`, in rowid
    /// order, each whole or damaged and taken out of `room`, up to the first that `fits` refuses:
    /// none once the room holds no row or no text, and the row whose text passes the room's is the
    /// last. None once every row in the range has been read.
    pub(crate) fn read_rows_between(
        &self,
        kind: IndexRowKind,
        after_rowid: i64,
        through_rowid: i64,
        room: &mut IndexBatchRoom,
        mut fits: impl FnMut(&SourceRowRead) -> bool,
    ) -> rusqlite::Result<Vec<SourceRowRead>> {
        let mut rows = Vec::new();
        if room.is_full() {
            return Ok(rows);
        }
        let mut statement = self
            .reader
            .prepare_cached(&row_sql(kind, RowChoice::Between))?;
        let mut read = if kind == IndexRowKind::Event {
            statement.query(named_params! {
                "@after_rowid": after_rowid, "@through_rowid": through_rowid,
                "@read_bound": self.read_bound,
            })?
        } else {
            statement.query(named_params! {
                "@after_rowid": after_rowid, "@through_rowid": through_rowid,
            })?
        };
        while let Some(row) = read.next()? {
            let row = source_row_of(kind, row, self)?;
            if !fits(&row) {
                break;
            }
            room.rows = room.rows.saturating_sub(1);
            room.text_bytes = room.text_bytes.saturating_sub(row.text_len());
            rows.push(row);
            if room.is_full() {
                break;
            }
        }
        Ok(rows)
    }

    /// Hands `row`'s text to `each` a page at a time, in order, so no more than a page of its body
    /// is held at once: its text before the body with the body's first frame, then each later
    /// frame, each page ending before the word it would cut and the next beginning with that word.
    /// Stops once `each` breaks, answering what it broke with; `None` once every page was handed.
    /// Fails with [`PageReadError::Damaged`] when the body is damaged, after handing the pages
    /// before the damage, and with [`PageReadError::Refused`] when SQLite refuses the body's read.
    pub(crate) fn for_each_page<Stop>(
        &self,
        row: &SourceRow,
        mut each: impl FnMut(String) -> ControlFlow<Stop>,
    ) -> Result<Option<Stop>, PageReadError> {
        let mut page = row.text.clone();
        let Some(body) = &row.body else {
            return Ok(each(page).break_value());
        };
        let streamed = self
            .stream_body(row, body, |frame| {
                // Small streamed pieces can split even a single word. Assemble them to the
                // size of a stored frame before choosing a token boundary.
                if !page.is_empty() && page.len() + frame.len() > PAGE_MAX_BYTES {
                    let cut_word = page.split_off(find_page_end(&page));
                    if let ControlFlow::Break(stop) = each(mem::replace(&mut page, cut_word)) {
                        return ControlFlow::Break(stop);
                    }
                }
                page.push_str(frame);
                ControlFlow::Continue(())
            })
            .map_err(|error| {
                let sequence = row.log_row.as_ref().map(|log_row| log_row.sequence);
                match damage_of(error, row.key, row.owner_key, sequence) {
                    Ok(damaged) => PageReadError::Damaged(damaged),
                    Err(refused) => PageReadError::Refused(refused),
                }
            })?;
        match streamed {
            ControlFlow::Break(stop) => Ok(Some(stop)),
            ControlFlow::Continue(()) => Ok(each(page).break_value()),
        }
    }

    fn stream_body<Stop>(
        &self,
        row: &SourceRow,
        body: &StoredBodyPlace,
        mut each: impl FnMut(&str) -> ControlFlow<Stop>,
    ) -> rusqlite::Result<ControlFlow<Stop>> {
        let first = body.stream_column(self.reader, BODY_COLUMN + 1, &mut each)?;
        if first.is_break() || row.continuation_bytes == 0 {
            return Ok(first);
        }
        let mut statement = self.reader.prepare_cached(&CONTINUATIONS_SQL)?;
        let mut pieces = statement.query(named_params! {
            "@rowid": sqlite_rowid(source_rowid_of(row.key)),
            "@read_bound": self.read_bound,
        })?;
        while let Some(piece) = pieces.next()? {
            if let Some(place) = StoredBodyPlace::read(piece, 0)?
                && let ControlFlow::Break(stop) = place.stream_column(self.reader, 0, &mut each)?
            {
                return Ok(ControlFlow::Break(stop));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

// The condition and order that choose a read's rows by the source table's rowid, `rowid_sql`.
fn chosen_rows_sql(choice: RowChoice, rowid_sql: &str) -> String {
    match choice {
        RowChoice::Keys => format!("AND {rowid_sql} IN (SELECT value FROM json_each(@rowids))"),
        RowChoice::Between => format!(
            "AND {rowid_sql} > @after_rowid AND {rowid_sql} <= @through_rowid
       ORDER BY {rowid_sql} LIMIT {INDEX_BATCH_ROW_LIMIT}"
        ),
    }
}

// Each kind's source table's highest rowid.
fn last_rowid_sql(kind: IndexRowKind) -> &'static str {
    match kind {
        IndexRowKind::Event => "SELECT max(rowid) FROM session_events",
        IndexRowKind::Title => "SELECT max(rowid) FROM sessions",
        IndexRowKind::Group => "SELECT max(rowid) FROM session_groups",
        IndexRowKind::Tag => "SELECT max(rowid) FROM session_tags",
    }
}

// Each kind's rows: the key, the owner's key, the text and, for a log row, its id and position,
// and for a tag, its fold and its session's last activity. An unreadable piece makes the length
// NULL so the row is marked damaged instead of joining the text on either side.
fn row_sql(kind: IndexRowKind, choice: RowChoice) -> String {
    match kind {
        IndexRowKind::Event => format!(
            "SELECT {key} AS key, session.rowid AS owner_key,
           CASE WHEN event.type = '{tool_call}' AND json_type(event.payload, '$.toolName') = 'text'
                THEN {label} ELSE {event_text} END AS text,
           event.id AS event_id, event.sequence, {NO_TAG_SQL},
           {event_body},
           CASE WHEN event.join_key IS NOT NULL THEN (
              SELECT CASE WHEN min(json_valid(piece.payload)) = 0 THEN NULL
                     ELSE coalesce(sum(CASE WHEN json_valid(piece.payload)
                          THEN coalesce({piece_length}, length(piece.content_payload)) END), 0) END
                FROM session_events AS piece
               WHERE piece.session_id = event.session_id
                 AND piece.joins_sequence = coalesce(event.joins_sequence, event.sequence)
                 AND piece.sequence > event.sequence AND {piece_readable}) ELSE 0 END,
           event.type,
           CASE WHEN event.type IN ({scoped_types}) THEN (
             SELECT json_extract(creation.payload, '$.mainAgent.agentId')
               FROM session_events AS creation WHERE creation.session_id = event.session_id
                AND creation.type = '{created}' AND {creation_readable}
                AND json_valid(creation.payload) LIMIT 1) END
      FROM session_events AS event
      JOIN sessions AS session ON session.id = event.session_id
     WHERE event.type IN ({types}) AND ({event_text}) IS NOT NULL
       AND {readable} AND {is_row}
       {chosen}",
            key = index_key_sql("event.rowid", IndexRowKind::Event),
            event_text = EVENT_TEXT_SQL.as_str(),
            tool_call = SessionEventType::AgentToolCallInvoked.as_str(),
            label = tool::display_sql("event", Display::Search, "@read_bound"),
            event_body = EVENT_BODY_SQL.as_str(),
            piece_length = stored_body_length_sql("piece"),
            piece_readable = readable_event_sql("piece"),
            creation_readable = readable_event_sql("creation"),
            types = INDEXED_EVENT_TYPES_SQL.as_str(),
            readable = readable_event_sql("event"),
            is_row = row_condition_sql("event"),
            scoped_types = sql_list_of(
                [
                    SessionEventType::SessionGoalUpdated,
                    SessionEventType::SessionGoalCleared,
                    SessionEventType::SessionNoticePosted,
                    SessionEventType::ApprovalReviewerFlagged,
                    SessionEventType::AgentProviderBindingChanged,
                    SessionEventType::AgentProviderBindingChangeFailed,
                    SessionEventType::AgentTurnRerouted
                ]
                .map(SessionEventType::as_str)
            ),
            created = SessionEventType::SessionCreated.as_str(),
            chosen = chosen_rows_sql(choice, "event.rowid"),
        ),
        IndexRowKind::Title => format!(
            "SELECT {key} AS key, rowid AS owner_key, name AS text,
           NULL AS event_id, NULL AS sequence, {NO_TAG_SQL}, {NO_BODY_SQL}
      FROM sessions
     WHERE name IS NOT NULL {chosen}",
            key = index_key_sql("rowid", IndexRowKind::Title),
            chosen = chosen_rows_sql(choice, "rowid"),
        ),
        IndexRowKind::Group => format!(
            "SELECT {key} AS key, rowid AS owner_key, name AS text,
           NULL AS event_id, NULL AS sequence, {NO_TAG_SQL}, {NO_BODY_SQL}
      FROM session_groups
     WHERE TRUE {chosen}",
            key = index_key_sql("rowid", IndexRowKind::Group),
            chosen = chosen_rows_sql(choice, "rowid"),
        ),
        IndexRowKind::Tag => format!(
            "SELECT {key} AS key, session.rowid AS owner_key, tag.tag AS text,
           NULL AS event_id, NULL AS sequence, tag.tag_folded AS tag_fold,
           session.last_activity_at AS session_last_activity_at, {NO_BODY_SQL}
      FROM session_tags AS tag
      JOIN sessions AS session ON session.id = tag.session_id
     WHERE TRUE {chosen}",
            key = index_key_sql("tag.rowid", IndexRowKind::Tag),
            chosen = chosen_rows_sql(choice, "tag.rowid"),
        ),
    }
}

// `error` as the damage of the row it was read from when it is rusqlite's conversion or UTF-8
// error, which a value that does not read as its type fails with; any other error fails the read,
// handed back.
fn damage_of(
    error: rusqlite::Error,
    key: u64,
    owner_key: u64,
    sequence: Option<i64>,
) -> Result<DamagedSourceRow, rusqlite::Error> {
    if !matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::Utf8Error(..)
    ) {
        return Err(error);
    }
    Ok(DamagedSourceRow {
        key,
        owner_key,
        sequence,
        damage: error,
    })
}

// A row read from its columns: its body's place, not its body, which is read only when wanted.
// Its key, owner and sequence are read first, so a later value that does not read as its type
// hands the row back damaged.
fn source_row_of(
    kind: IndexRowKind,
    row: &Row<'_>,
    reader: &IndexRowReader<'_>,
) -> rusqlite::Result<SourceRowRead> {
    let key = unsigned_integer_column(row, 0)?;
    let owner_key = unsigned_integer_column(row, 1)?;
    let sequence: Option<i64> = row.get(4)?;
    match whole_source_row_of(kind, row, key, owner_key, sequence, reader) {
        Ok(whole) => Ok(SourceRowRead::Whole(whole)),
        Err(error) => damage_of(error, key, owner_key, sequence).map(SourceRowRead::Damaged),
    }
}

// The rest of a row's values, after its key, owner and sequence.
fn whole_source_row_of(
    kind: IndexRowKind,
    row: &Row<'_>,
    key: u64,
    owner_key: u64,
    sequence: Option<i64>,
    reader: &IndexRowReader<'_>,
) -> rusqlite::Result<SourceRow> {
    let event_id: Option<String> = row.get(3)?;
    let tag_fold: Option<String> = row.get(5)?;
    let session_last_activity_ms = optional_text_column(row, 6, |text| last_activity_ms(&text))?;
    let mut text = row_text_column(row, 2)?;
    let event_type: Option<String> = row.get(BODY_COLUMN + 5)?;
    let transcript_only = match event_type
        .as_deref()
        .and_then(SessionEventType::from_wire_name)
    {
        None
        | Some(
            SessionEventType::UserMessageSent
            | SessionEventType::AgentMessageSent
            | SessionEventType::AgentToolCallInvoked,
        ) => false,
        Some(SessionEventType::AgentThinkingUpdated) => true,
        Some(
            kind @ (SessionEventType::AgentProviderBindingChanged
            | SessionEventType::AgentProviderBindingChangeFailed),
        ) => {
            // The index must never retain a label after its account is renamed or removed.
            text = if reader.is_transcript_search {
                let lead: Option<String> = row.get(BODY_COLUMN + 6)?;
                let words = super::binding::SwitchText {
                    reader: reader.reader,
                    find_descriptor: reader.find_descriptor,
                    numbers: &reader.numbers,
                    lead: lead.as_deref(),
                };
                if kind == SessionEventType::AgentProviderBindingChanged {
                    words.changed(&event_payload(&text)?)?
                } else {
                    words.failed(&event_payload(&text)?)?
                }
                .unwrap_or_default()
            } else {
                String::new()
            };
            true
        }
        Some(kind) => {
            let lead: Option<String> = row.get(BODY_COLUMN + 6)?;
            text = super::system_messages::message_text(
                kind,
                &event_payload(&text)?,
                lead.as_deref(),
                reader.find_descriptor,
                &reader.numbers,
                reader.live_children.get(&key).copied(),
            )
            .unwrap_or_default();
            true
        }
    };
    let body = StoredBodyPlace::read(row, BODY_COLUMN + 1)?;
    if body.is_some() {
        text.push_str(row.get_ref(BODY_COLUMN)?.as_str()?);
    }
    Ok(SourceRow {
        key,
        kind,
        owner_key,
        text,
        body,
        continuation_bytes: unsigned_integer_column(row, BODY_COLUMN + 4)?,
        transcript_only,
        log_row: event_id
            .zip(sequence)
            .map(|(event_id, sequence)| LogRowPosition { event_id, sequence }),
        tag: tag_fold
            .zip(session_last_activity_ms)
            .map(|(fold, session_last_activity_ms)| IndexRowTag {
                fold,
                session_last_activity_ms,
            }),
    })
}

fn event_payload<Payload: DeserializeOwned>(text: &str) -> rusqlite::Result<Payload> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(StoredJsonFault::from(error)),
        )
    })
}

// A row's text, read from `index`: a payload's member is any JSON value, so one that is not text
// fails with rusqlite's conversion error, as the damage it is.
fn row_text_column(row: &Row<'_>, index: usize) -> rusqlite::Result<String> {
    match row.get::<_, Value>(index)? {
        Value::Text(text) => Ok(text),
        other @ (Value::Null | Value::Integer(_) | Value::Real(_) | Value::Blob(_)) => {
            Err(wrong_type_failure(index, &other))
        }
    }
}

// A stored instant as milliseconds since the Unix epoch, as the index orders a tag's sessions;
// fails on text that is not an instant.
fn last_activity_ms(text: &str) -> Result<u64, jiff::Error> {
    let instant: jiff::Timestamp = text.parse()?;
    // The index only orders by it, so an instant before 1970 holds 0 and sorts first.
    Ok(u64::try_from(instant.as_millisecond()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;

    use super::{IndexRowReader, SourceRow, SourceRowRead, empty_index_batch_room};
    use crate::transcript::test_log::TranscriptTestLog;
    use serde_json::json;
    use sidekicks_search::index::IndexRowKind;
    use sidekicks_store::database::schema::session_directory::insert_session_row;

    // Every page of the whole row `read`'s text, in order.
    fn pages_of(rows: &IndexRowReader<'_>, read: &SourceRowRead) -> Vec<String> {
        let row = whole(read);
        let mut pages = Vec::new();
        let stopped = rows
            .for_each_page(row, |page| {
                pages.push(page);
                ControlFlow::<()>::Continue(())
            })
            .expect("the pages read");
        assert!(stopped.is_none(), "every page is handed");
        pages
    }

    fn whole(read: &SourceRowRead) -> &SourceRow {
        let SourceRowRead::Whole(row) = read else {
            panic!("the row reads whole, not {read:?}");
        };
        row
    }

    // A reply and a tool call's arguments past 1 KiB are stored compressed, and the index takes
    // their decoded text whole, a word at their end among it. Killed by indexing the stored bytes
    // or a body cut short.
    #[test]
    fn the_index_takes_a_compressed_body_as_its_whole_text() {
        let log = TranscriptTestLog::new(crate::questions::schema::schema_parts());
        insert_session_row(
            &log.session_log.writer,
            log.session_log.session_id.text().as_str(),
            None,
            None,
        );
        let reply = format!("{} quokka", "words ".repeat(400));
        log.session_log.reply("m1", None, &reply);
        let arguments = format!(
            "{{\"path\": \"{}\", \"note\": \"wombat\"}}",
            "a/".repeat(700)
        );
        log.session_log.write(
            json!({
                "type": "agent.toolCall.invoked",
                "payload": {
                    "sessionId": log.session_log.session_id,
                    "runId": log.session_log.run_id,
                    "toolName": "edit",
                },
            }),
            Some(&arguments),
        );

        let reader = log.session_log.reader();
        let rows = IndexRowReader::new(&reader, None);
        let mut room = empty_index_batch_room();
        let texts: Vec<String> = rows
            .read_rows_between(IndexRowKind::Event, 0, i64::MAX, &mut room, |_| true)
            .expect("the rows read")
            .iter()
            .map(|row| pages_of(&rows, row).concat())
            .collect();
        assert_eq!(texts, [reply, format!("Tool edit {arguments}")]);
    }
}
