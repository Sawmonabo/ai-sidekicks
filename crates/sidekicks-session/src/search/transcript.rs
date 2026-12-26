//! `transcript.search`: one session's hits from the search index, over every row the session holds
//! whether or not a screen has loaded it. Each row counts once within the requested bounds.
//! A hit's line is read from the database by its key and marked on its text there;
//! a row gone since the index saw it is passed over, and so is a key whose rowid a later row may
//! have taken since, which the rowid floor log names until the index has caught up.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::session::event_cursor::{
    EventCursorPositionOutOfRange, SessionEventCursorUnresolvable, decode_event_cursor,
    encode_event_cursor,
};
use sidekicks_contracts::transcript::limits::{
    TRANSCRIPT_READ_LIMIT_MAX, TRANSCRIPT_SEARCH_TEXT_MAX_LEN,
};
use sidekicks_contracts::transcript::search::{
    TranscriptSearchContinuing, TranscriptSearchHit, TranscriptSearchOrder,
    TranscriptSearchRequest, TranscriptSearchResponse, TranscriptSearchTerminal,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText, TextError};
use sidekicks_contracts::wire::{False, True};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_search::index::{
    IndexRowKind, SearchIndex, SearchIndexError, SearchQuery, SessionFind,
};
use sidekicks_std::number::LocalNumberFormat;
use sidekicks_store::database::stored_column::unsigned_integer_column;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use crate::agent_tree::read::AgentTreeReadError;
use crate::agent_tree::read::interruptions::read_interrupted_turns;
use crate::agents::projection::switch_notice_keys_sql;
use crate::search::hits::{HitLine, HitLineReader, matching_keys};
use crate::search::index::columns::index_key_of;
use crate::search::index::rows::IndexRowReader;
use crate::search::query::parse_find_query;
use crate::search::rowid_floors::RowidFloorLog;

const SESSION_KEY_SQL: &str = "SELECT rowid FROM sessions WHERE id = ?";

/// Why a `transcript.search` call failed.
#[derive(Debug, thiserror::Error)]
pub enum TranscriptSearchError {
    /// The session is not one this daemon holds.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// A cursor names no position or the requested bounds are reversed.
    #[error(transparent)]
    CursorUnresolvable(#[from] SessionEventCursorUnresolvable),
    /// A database read failed, or a stored value did not read as its type.
    #[error("the transcript search's database read failed")]
    Database(#[from] rusqlite::Error),
    /// The conversation's current child counts could not be read.
    #[error(transparent)]
    Tree(#[from] AgentTreeReadError),
    /// The search index failed a read or is closed.
    #[error("the transcript search's index read failed")]
    Index(#[from] SearchIndexError),
    /// A hit's stored sequence names no position an event cursor can carry.
    #[error("a hit's stored sequence names no position an event cursor can carry")]
    HitPosition(#[from] EventCursorPositionOutOfRange),
    /// A hit's stored event id is not text a row id can carry.
    #[error("a hit's stored event id is not text a row id can carry")]
    HitRowId(#[from] TextError),
}

/// One page of the session's matching rows between the requested bounds, read on
/// `reader` and `index` in one read transaction. A session whose history is damaged from
/// `damaged_from_sequence` on is searched before that point alone, its hits and its match count
/// both, as its reads stop there; `applied_floor_position` is where the rowid floor log stood when
/// the index last matched the database, read before the call. Fails with `session.notFound` for a
/// session the daemon does not hold, with [`SessionEventCursorUnresolvable`] for a cursor that
/// names no position, and as a database or index read fails.
pub(crate) fn search_transcript(
    find_descriptor: &ProviderDescriptorLookup,
    reader: &Connection,
    index: &SearchIndex,
    request: &TranscriptSearchRequest,
    damaged_from_sequence: Option<i64>,
    applied_floor_position: i64,
) -> Result<TranscriptSearchResponse, TranscriptSearchError> {
    let transaction = reader.unchecked_transaction()?;
    let response = answer(
        find_descriptor,
        &transaction,
        index,
        request,
        damaged_from_sequence,
        applied_floor_position,
    )?;
    transaction.commit()?;
    Ok(response)
}

fn answer(
    find_descriptor: &ProviderDescriptorLookup,
    reader: &Connection,
    index: &SearchIndex,
    request: &TranscriptSearchRequest,
    damaged_from_sequence: Option<i64>,
    applied_floor_position: i64,
) -> Result<TranscriptSearchResponse, TranscriptSearchError> {
    let session_key: Option<u64> = reader
        .prepare_cached(SESSION_KEY_SQL)?
        .query_row([request.session_id.text().as_str()], |row| {
            unsigned_integer_column(row, 0)
        })
        .optional()?;
    let Some(session_key) = session_key else {
        return Err(session_not_found(&request.session_id).into());
    };
    let before_sequence = request
        .before_cursor
        .as_ref()
        .map(decode_event_cursor)
        .transpose()?;
    let after_sequence = request
        .after_cursor
        .as_ref()
        .map(decode_event_cursor)
        .transpose()?;
    if let (Some(after), Some(before)) = (after_sequence, before_sequence)
        && after >= before
    {
        return Err(SessionEventCursorUnresolvable.into());
    }
    let Some(search_query) = parse_find_query(request.query.as_str()) else {
        return Ok(terminal_page(SafeInt::ZERO, Vec::new()));
    };
    let SessionFind { mut row_keys, .. } = held_matches(
        reader,
        index,
        session_key,
        &search_query,
        applied_floor_position,
    )?;
    let rows = with_current_text(
        reader,
        find_descriptor,
        request,
        session_read_bound(|_| damaged_from_sequence, &request.session_id, None),
        &search_query,
        &mut row_keys,
    )?;
    // The first place, highest key first, whose row sits before `sequence`.
    let place_before = |sequence: Option<i64>| -> rusqlite::Result<usize> {
        let Some(sequence) = sequence else {
            return Ok(0);
        };
        let highest_key = rows.highest_key_before(&request.session_id, sequence)?;
        Ok(highest_key.map_or(row_keys.len(), |highest_key| {
            row_keys.partition_point(|&key| key > highest_key)
        }))
    };
    let first = place_before(damaged_from_sequence)?.max(place_before(before_sequence)?);
    // The cursor codec bounds sequences to the safe integer range, leaving room for this offset.
    let end = match after_sequence {
        Some(after) => place_before(Some(after + 1))?.max(first),
        None => row_keys.len(),
    };
    let keys = &mut row_keys[first..end];
    let match_count = SafeInt::new(u64::try_from(keys.len()).expect("a row count fits u64"))
        .expect("at most one match per session event, whose sequence fits a safe integer");
    if request.order == TranscriptSearchOrder::OldestFirst {
        keys.reverse();
    }
    let limit = request.limit.map_or(TRANSCRIPT_READ_LIMIT_MAX, |limit| {
        usize::try_from(limit.get()).expect("a read limit is from 1 to the read limit's bound")
    });
    let hit_lines = HitLineReader::new(rows, TRANSCRIPT_SEARCH_TEXT_MAX_LEN, true);
    // One candidate past the limit shows whether more remain.
    let lines = hit_lines
        .read_lines(&[keys], &search_query, limit + 1)?
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut candidates = lines
        .into_iter()
        .filter_map(|hit_line| hit_of(hit_line).transpose())
        .collect::<Result<Vec<_>, _>>()?;
    let page_size =
        count_entries_fitting_one_frame(&candidates, limit, PAGE_MAX_BYTES, json_utf8_byte_length)
            .expect("a transcript search hit serializes: it holds only text and integers");
    let has_more = candidates.len() > page_size;
    candidates.truncate(page_size);
    let next_cursor = candidates.last().map(|last_hit| last_hit.cursor.clone());
    Ok(match next_cursor.filter(|_| has_more) {
        Some(next_cursor) => TranscriptSearchResponse::Continuing(TranscriptSearchContinuing {
            match_count,
            hits: BoundedVec::new(candidates)
                .expect("a page with more after it holds 1 to the read limit's hits"),
            has_more: True::default(),
            next_cursor,
        }),
        None => terminal_page(match_count, candidates),
    })
}

// Switches use the current account registry. Counts can change with the window's number locale.
static CURRENT_TEXT_KEYS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{switches}
          UNION ALL
         SELECT event.rowid, FALSE FROM session_events AS event
          WHERE @counts AND event.session_id = @session_id AND {readable}
            AND event.type IN ('{step}', '{added}', '{exchange}')
            AND (event.type != '{exchange}' OR
                 CASE WHEN json_valid(event.payload)
                      THEN json_extract(event.payload, '$.undeliveredMessageCount') > 0 END)",
        switches = switch_notice_keys_sql(),
        step = SessionEventType::AgentRunStepLimitReached.as_str(),
        added = SessionEventType::AgentRunRecoveryStepsAdded.as_str(),
        exchange = SessionEventType::SessionExchangeEnded.as_str(),
        readable = readable_event_sql("event"),
    )
});

// The index holds whole rows. Recheck changing text and rows cut by damage before paging,
// then use the same read bound for snippets.
fn with_current_text<'read>(
    reader: &'read Connection,
    find_descriptor: &'read ProviderDescriptorLookup,
    request: &TranscriptSearchRequest,
    read_bound: i64,
    query: &SearchQuery,
    keys: &mut Vec<u64>,
) -> Result<IndexRowReader<'read>, TranscriptSearchError> {
    let live: HashMap<_, _> = read_interrupted_turns(reader, &request.session_id, read_bound)?
        .into_iter()
        .map(|(rowid, count)| (index_key_of(rowid, IndexRowKind::Event), count.live.get()))
        .collect();
    let mut changing: HashSet<_> = live.keys().copied().collect();
    let mut omitted = Vec::new();
    let locale = request
        .number_locale
        .as_ref()
        .and_then(|tag| tag.as_str().parse().ok());
    {
        let mut statement = reader.prepare_cached(&CURRENT_TEXT_KEYS_SQL)?;
        let current = statement.query_map(
            named_params! {
                "@session_id": request.session_id.text().as_str(),
                "@read_bound": read_bound,
                "@counts": locale.is_some() && request.query.as_str().contains(char::is_numeric),
            },
            |row| {
                let key = index_key_of(unsigned_integer_column(row, 0)?, IndexRowKind::Event);
                Ok((key, row.get::<_, bool>(1)?))
            },
        )?;
        for row in current {
            let (key, hidden) = row?;
            changing.insert(key);
            if hidden {
                omitted.push(key);
            }
        }
    }
    let rows = IndexRowReader::new(reader, Some(find_descriptor))
        .before(read_bound)
        .with_transcript_text(LocalNumberFormat::of_locale(locale.as_ref()), live);
    changing.extend(rows.cut_rows(&request.session_id)?);
    if !changing.is_empty() {
        keys.retain(|key| !changing.contains(key));
        for key in omitted {
            changing.remove(&key);
        }
        keys.extend(matching_keys(&rows, changing, query)?);
        keys.sort_unstable_by(|left, right| right.cmp(left));
    }
    Ok(rows)
}

// The last page, holding `hits`.
fn terminal_page(
    match_count: SafeInt<0>,
    hits: Vec<TranscriptSearchHit>,
) -> TranscriptSearchResponse {
    TranscriptSearchResponse::Terminal(TranscriptSearchTerminal {
        match_count,
        hits: BoundedVec::new(hits).expect("a page holds at most the read limit's hits"),
        has_more: False::default(),
    })
}

// The session's hits, highest key first, and each one's match count, without a key whose rowid a
// later row may have taken since the index last matched the database: that row can be another
// session's, and its position would start the next page in another session's log.
fn held_matches(
    reader: &Connection,
    index: &SearchIndex,
    session_key: u64,
    search_query: &SearchQuery,
    applied_floor_position: i64,
) -> Result<SessionFind, TranscriptSearchError> {
    let held_row_check = RowidFloorLog::new(reader).held_row_check(applied_floor_position)?;
    let found = index.find_in_session(session_key, search_query)?;
    let Some(check) = held_row_check else {
        return Ok(found);
    };
    let (row_keys, match_counts) = found
        .row_keys
        .into_iter()
        .zip(found.match_counts)
        .filter(|&(key, _)| check.is_held(key))
        .unzip();
    Ok(SessionFind {
        row_keys,
        match_counts,
    })
}

// A hit as the page shows it; `None` for a row that names no place in the session's log.
fn hit_of(hit_line: HitLine) -> Result<Option<TranscriptSearchHit>, TranscriptSearchError> {
    let HitLine {
        log_row, marked, ..
    } = hit_line;
    let Some(log_row) = log_row else {
        return Ok(None);
    };
    Ok(Some(TranscriptSearchHit {
        row_id: FreeFormText::new(log_row.event_id)?,
        cursor: encode_event_cursor(log_row.sequence)?,
        snippet: BoundedText::new(marked.line)
            .expect("a snippet holds its first match and is cut to its bound in code points"),
        match_ranges: BoundedVec::new(marked.match_ranges)
            .expect("a hit's first match starts inside its cut line, so its range is kept"),
    }))
}
