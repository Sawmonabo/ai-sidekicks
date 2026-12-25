//! Bounded reads of session events with their stored text. A page decides which rows
//! fit from their declared lengths before opening any of the stored pieces.

use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::event::envelope::{EventEnvelope, HydratedSessionEvent};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

use super::completion::PatchMembers;
use super::{
    SELECTED_COLUMNS, STORED_EVENT_COLUMN_COUNT, SessionEventReads, SessionLogReadError,
    StoredEventRow, body_read_error, readable_event_sql,
};
use crate::events::content::codec::{StoredBodyPlace, stored_body_place_sql};
use crate::events::content::read::{
    StoredEventContentRow, hydrate_stored_event, joined_content_length,
};
use crate::transcript::rejoin::{body_member_sql, expected_patch_parts_sql, row_condition_sql};

// One record per readable piece, or one with no body. Select bodies by place, never load them.
static HYDRATED_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS}, member.sequence, member.patch_file_index,
                member.patch_text_offset,
                CASE WHEN member.sequence = event.sequence THEN {expected_parts} END,
                {member_body}
       FROM session_events AS event
       LEFT JOIN session_events AS member
         ON member.session_id = event.session_id
        AND (member.sequence = event.sequence
          OR (member.joins_sequence = coalesce(event.joins_sequence, event.sequence)
              AND member.sequence > event.sequence))
        AND member.content_payload IS NOT NULL
        AND {readable_member}
        AND (member.sequence < @page_bound OR member.patch_file_index IS NOT NULL)
        AND (@archive OR {body_member})",
        expected_parts = expected_patch_parts_sql(),
        member_body = stored_body_place_sql("member"),
        readable_member = readable_event_sql("member"),
        body_member = body_member_sql("event", "member"),
    )
});

// A run's first `@limit` rows of the given types after `@after_position`.
static RUN_PAGE_HYDRATED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{hydrated}
      WHERE event.session_id = @session_id
        AND event.sequence IN (
          SELECT page.sequence FROM session_events AS page
           WHERE page.session_id = @session_id AND page.run_id = @run_id
             AND page.sequence > @after_position
             AND page.sequence < @page_bound
             AND page.type IN (SELECT value FROM json_each(@event_types))
             AND {readable_page} AND {page_row}
           ORDER BY page.sequence ASC
           LIMIT @limit)
      ORDER BY event.sequence ASC, member.sequence ASC",
        hydrated = *HYDRATED_ROWS_SQL,
        readable_page = readable_event_sql("page"),
        page_row = row_condition_sql("page"),
    )
});

// A session's first `@limit` rows after `@after_position`, every type and run.
static SESSION_PAGE_HYDRATED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{hydrated}
      WHERE event.session_id = @session_id
        AND event.sequence IN (
          SELECT page.sequence FROM session_events AS page
           WHERE page.session_id = @session_id AND page.sequence > @after_position
             AND page.sequence < @page_bound
             AND {readable_page} AND {page_row}
           ORDER BY page.sequence ASC
           LIMIT @limit)
      ORDER BY event.sequence ASC, member.sequence ASC",
        hydrated = *HYDRATED_ROWS_SQL,
        readable_page = readable_event_sql("page"),
        page_row = row_condition_sql("page"),
    )
});

/// The most rows one hydrated page holds.
const HYDRATED_PAGE_ROWS: i64 = 64;

/// The most text, in UTF-8 bytes as the payloads state it, one hydrated page loads: 8 MiB, so a
/// reader holds a few pages of text at most whatever the bodies' sizes, and an export, which holds
/// one page at a time, stays within its 64 MiB budget.
pub const HYDRATED_PAGE_TEXT_BYTES: u64 = 8 * 1024 * 1024;

/// One page of hydrated rows: the rows whose bodies together stay within
/// [`HYDRATED_PAGE_TEXT_BYTES`], or one row for streaming. Combined patch and text records
/// stream in archive reads because quoting the text can grow past the page's limit.
#[derive(Debug, Default)]
pub struct HydratedPage {
    /// The rows loaded, in log order.
    pub events: Vec<HydratedSessionEvent>,
    /// A record to take one frame at a time or load separately.
    pub oversized: Option<UnloadedBodyEvent>,
}

/// A record to stream from its stored pieces in order.
#[derive(Debug)]
pub struct UnloadedBodyEvent {
    /// The event, checked as an envelope.
    pub event: EventEnvelope,
    /// Its own body's place, then those of the pieces that join it.
    pub pieces: Vec<StoredBodyPlace>,
    /// The indexed file parts to retain on a complete copy, after the event's own body.
    pub(super) indexed_parts: usize,
}

impl HydratedPage {
    /// The sequence of the page's last row, loaded or not; `None` for an empty page, which ends
    /// the read.
    pub fn last_sequence(&self) -> Option<i64> {
        self.oversized
            .as_ref()
            .map(|unloaded| &unloaded.event)
            .or_else(|| self.events.last().map(|event| &event.event))
            .map(|event| i64::from(event.sequence))
    }
}

impl<DamagedFrom> SessionEventReads<'_, DamagedFrom>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    /// Reads up to a page of matching run rows after the position. The row limit
    /// restricts openings only. The bound also applies to later messages joined to
    /// a row. Indexed parts are stored bytes of the completion itself.
    pub fn read_run_page_hydrated(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        after_position: i64,
        event_types: &[&str],
        before_sequence: Option<i64>,
        limit: Option<i64>,
    ) -> Result<HydratedPage, SessionLogReadError> {
        let read_bound = self.read_bound(session_id, None);
        self.read_hydrated_page(
            &RUN_PAGE_HYDRATED_SQL,
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
                "@after_position": after_position,
                "@event_types": serde_json::to_string(event_types)
                    .expect("a list of strings serializes"),
                "@read_bound": read_bound,
                "@page_bound": before_sequence.unwrap_or(read_bound),
                "@archive": false,
                "@limit": limit.unwrap_or(HYDRATED_PAGE_ROWS).clamp(1, HYDRATED_PAGE_ROWS),
            },
            false,
        )
    }

    /// Reads all event types for a copy through the selected event, or to the head
    /// without a bound. Indexed files stream with the completion that stores them.
    pub fn read_page_hydrated(
        &self,
        session_id: &SessionId,
        after_position: i64,
        through: Option<i64>,
    ) -> Result<HydratedPage, SessionLogReadError> {
        self.session_page(
            session_id,
            after_position,
            HYDRATED_PAGE_ROWS,
            through,
            true,
        )
    }

    /// Reads up to one page after a position, limiting body hydration for sparse readers.
    pub fn read_hydrated_rows(
        &self,
        session_id: &SessionId,
        after_position: i64,
        limit: i64,
    ) -> Result<HydratedPage, SessionLogReadError> {
        self.session_page(session_id, after_position, limit, None, false)
    }

    /// `unloaded`'s row paired with its body loaded whole. Fails as a hydrated page does.
    pub fn load_body(
        &self,
        unloaded: UnloadedBodyEvent,
    ) -> Result<HydratedSessionEvent, SessionLogReadError> {
        if unloaded.indexed_parts == 0 {
            return self.hydrate_pieces(unloaded.event, &unloaded.pieces);
        }
        let mut body = String::new();
        unloaded
            .stream(self.reader, |text| {
                body.push_str(text);
                Ok(())
            })
            .map_err(|error| body_read_error(&unloaded.event, error))?;
        Ok(hydrate_stored_event(StoredEventContentRow {
            content_length: unloaded.content_length(),
            envelope: unloaded.event,
            content_payload: Some(body),
        }))
    }

    fn session_page(
        &self,
        session_id: &SessionId,
        after_position: i64,
        limit: i64,
        through: Option<i64>,
        archive: bool,
    ) -> Result<HydratedPage, SessionLogReadError> {
        let read_bound = self.read_bound(session_id, None);
        self.read_hydrated_page(
            &SESSION_PAGE_HYDRATED_SQL,
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@after_position": after_position,
                "@read_bound": read_bound,
                "@page_bound": through.map_or(read_bound, |end| end.saturating_add(1)),
                "@archive": archive,
                "@limit": limit.clamp(1, HYDRATED_PAGE_ROWS),
            },
            archive,
        )
    }

    /// Runs one of the statements that select a row once per stored body it joins, those places
    /// after its own columns, and checks each row as an envelope. Rows are taken in order while
    /// their bodies' stated lengths stay within [`HYDRATED_PAGE_TEXT_BYTES`]; the statement is
    /// stepped no further than the row that passes it, which comes back unloaded when it is the
    /// first. Only then are the taken rows' bodies loaded and joined.
    fn read_hydrated_page(
        &self,
        sql: &str,
        bindings: impl rusqlite::Params,
        archive: bool,
    ) -> Result<HydratedPage, SessionLogReadError> {
        let mut taken: Vec<(EventEnvelope, Vec<StoredBodyPlace>)> = Vec::new();
        let mut oversized = None;
        {
            let mut statement = self.reader.prepare_cached(sql)?;
            let mut rows = statement.query(bindings)?;
            let mut text_bytes: u64 = 0;
            let mut next = rows.next()?;
            while let Some(first) = next {
                let event = StoredEventRow::from_row(first)?.into_envelope()?;
                let mut patches = PatchMembers::default();
                let mut pieces = Vec::new();
                while let Some(row) = next {
                    if row.get::<_, i64>(2)? != i64::from(event.sequence) {
                        break;
                    }
                    let member = STORED_EVENT_COLUMN_COUNT;
                    if let Some(piece) = StoredBodyPlace::read(row, member + 4)? {
                        patches.observe(&event, row, member, pieces.len())?;
                        pieces.push(piece);
                    }
                    next = rows.next()?;
                }
                let indexed_parts = patches.finish(&event, archive)?;
                let Some(indexed_parts) = indexed_parts else {
                    taken.push((event, Vec::new()));
                    continue;
                };
                let body_bytes: u64 = pieces
                    .iter()
                    .map(|piece| piece.content_length.unwrap_or(0))
                    .sum();
                if indexed_parts > 0 || text_bytes + body_bytes > HYDRATED_PAGE_TEXT_BYTES {
                    if taken.is_empty() {
                        oversized = Some(UnloadedBodyEvent {
                            event,
                            pieces,
                            indexed_parts,
                        });
                    }
                    break;
                }
                text_bytes += body_bytes;
                taken.push((event, pieces));
            }
        }
        let events = taken
            .into_iter()
            .map(|(envelope, pieces)| self.hydrate_pieces(envelope, &pieces))
            .collect::<Result<Vec<_>, SessionLogReadError>>()?;
        Ok(HydratedPage { events, oversized })
    }

    /// `envelope` paired with the text of `pieces`, the stored pieces of its body, decoded and
    /// joined in order, unavailable when there are none. Fails with
    /// [`SessionLogReadError::Malformed`] on a piece that does not decode to the length its
    /// payload states.
    fn hydrate_pieces(
        &self,
        envelope: EventEnvelope,
        pieces: &[StoredBodyPlace],
    ) -> Result<HydratedSessionEvent, SessionLogReadError> {
        let mut content_payload: Option<String> = None;
        for piece in pieces {
            let text = piece
                .decode(self.reader)
                .map_err(|error| body_read_error(&envelope, error))?;
            content_payload.get_or_insert_default().push_str(&text);
        }
        Ok(hydrate_stored_event(StoredEventContentRow {
            envelope,
            content_payload,
            content_length: joined_content_length(pieces),
        }))
    }
}
