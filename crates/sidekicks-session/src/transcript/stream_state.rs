//! What a session stream keeps between frames so each change says what its transcript row needs:
//! for every row still taking pieces, its id, where its next piece starts and, for a reply drawn as
//! markdown, its block cut past its last frozen start, and for every child run the stream met, its
//! running event count and why it failed. A stream that first meets a row or a child partway seeds
//! it with one indexed read. The event closing a row sends its remaining block starts, and a
//! child is let go at its end. A large piece's text is loaded only for a row
//! whose cut reads it. Only a reply's or reasoning's pieces are placed: a tool completion goes out
//! whole.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use serde_json::{Map, Value};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionStreamEndedRow, SessionStreamPiece};
use sidekicks_contracts::transcript::child_run_summary::{
    ChildRunCompleteness, ChildRunIncompleteCause, ChildRunSummary,
};
use sidekicks_contracts::transcript::content::{
    BlockCutFailure, BlockStarts, StoredRowBody, TranscriptRowContent, transcript_row_content_of,
};
use sidekicks_contracts::transcript::run_attribution::transcript_own_run_id_of;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::events::content::codec::{
    StoredBodyColumns, stored_body_columns_sql, stored_body_encoding_sql, stored_body_length_sql,
};
use sidekicks_store::events::session::read::{payload_damage_of, readable_event_sql};
use sidekicks_store::transcript::rejoin::row_ending_sql;

use crate::run::read::{FailureCauseRead, RunStateReader, read_run_failure_cause};
use crate::run::transitions::is_run_terminal_event_type;
use crate::transcript::block_cut::{BlockCutError, BlockParse, StreamingBlockCut, prose_body_of};
use crate::transcript::child_run::read_child_counts;
use crate::transcript::projector::TRANSCRIPT_ROW_BODY_INLINE_MAX_UTF8_BYTES;

// Each page event's place in the rows: the row it continues, whether it is a piece of a run's
// reply or reasoning, which only those types are, and whether it holds a body, with its stored
// body when it can travel inline and the encoding and length its payload states.
static PAGE_PIECES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.sequence, event.joins_sequence,
            event.join_key IS NOT NULL AND event.type IN ('{reply}', '{reasoning}'),
            event.content_payload IS NOT NULL,
            CASE WHEN {length} <= @inline_max THEN event.content_payload END, {encoding}, {length},
            {ends_rows}
       FROM session_events AS event
      WHERE event.session_id = @session_id
        AND event.sequence IN (SELECT value FROM json_each(@sequences))",
        reply = SessionEventType::AgentMessageSent.as_str(),
        reasoning = SessionEventType::AgentThinkingUpdated.as_str(),
        ends_rows = row_ending_sql("event"),
        length = stored_body_length_sql("event"),
        encoding = stored_body_encoding_sql("event"),
    )
});

// The stored bodies of the pieces at the given sequences, which their rows' block cuts read.
static PIECE_TEXTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.sequence, {} FROM session_events AS event
 WHERE event.session_id = @session_id
   AND event.sequence IN (SELECT value FROM json_each(@sequences))",
        stored_body_columns_sql("event"),
    )
});

// The stored bodies of a row's readable pieces before a piece, in order, which seed its block cut.
static ROW_TEXT_BEFORE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {body} FROM session_events AS event
      WHERE event.session_id = @session_id
        AND (event.sequence = @anchor_sequence OR event.joins_sequence = @anchor_sequence)
        AND event.sequence < @sequence AND {readable}
      ORDER BY event.sequence",
        body = stored_body_columns_sql("event"),
        readable = readable_event_sql("event"),
    )
});

// Where a piece first met partway through its row sits: the row's id, which is its first event's
// or, when that one cannot be read, the row's first readable piece's, and the length of the row's
// readable pieces before it.
static ROW_PLACE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT coalesce(
            (SELECT anchor.id FROM session_events AS anchor
              WHERE anchor.session_id = @session_id AND anchor.sequence = @anchor_sequence
                AND {readable_anchor}),
            (SELECT earlier.id FROM session_events AS earlier
              WHERE earlier.session_id = @session_id AND earlier.joins_sequence = @anchor_sequence
                AND {readable_earlier}
              ORDER BY earlier.sequence LIMIT 1)),
          coalesce((SELECT sum({length}) FROM session_events AS event
             WHERE event.session_id = @session_id
               AND (event.sequence = @anchor_sequence OR event.joins_sequence = @anchor_sequence)
               AND event.sequence < @sequence AND {readable_event}), 0)",
        readable_anchor = readable_event_sql("anchor"),
        readable_earlier = readable_event_sql("earlier"),
        readable_event = readable_event_sql("event"),
        length = stored_body_length_sql("event"),
    )
});

/// One page event's stored facts the stream reads beside it.
#[derive(Clone, Debug)]
pub struct StreamedPiece {
    /// The sequence of the row's first piece, on a piece that continues a row.
    joins_sequence: Option<i64>,
    /// Whether the event is a piece of a run's reply or reasoning, the only events placed in a row.
    is_piece: bool,
    /// Whether this event closes its run's open rows.
    ends_rows: bool,
    /// Its body's UTF-8 length and its text when it can travel inline; `None` with no body.
    body: Option<(u64, Option<String>)>,
}

impl StreamedPiece {
    /// Whether this event needs a place in a growing row.
    pub fn is_piece(&self) -> bool {
        self.is_piece
    }

    /// The body or its size when too large to send inline, including whole tool results.
    pub fn content_of(&self, payload: &Map<String, Value>) -> Option<TranscriptRowContent> {
        (self.is_piece || self.body.is_some()).then(|| {
            transcript_row_content_of(
                Some(payload),
                self.body.as_ref().map(|(byte_length, text)| StoredRowBody {
                    byte_length: SafeInt::new(*byte_length)
                        .expect("a body's size is a safe integer"),
                    body: text.as_deref().filter(|_| {
                        i64::try_from(*byte_length)
                            .is_ok_and(|length| length <= TRANSCRIPT_ROW_BODY_INLINE_MAX_UTF8_BYTES)
                    }),
                }),
            )
        })
    }

    /// Whether its body's text is not loaded yet.
    pub fn lacks_text(&self) -> bool {
        self.body.as_ref().is_some_and(|(_, text)| text.is_none())
    }

    /// The most bytes the block starts this piece can freeze take: one start at most per line it
    /// ends, its row's first start and the one before it, each four bytes.
    pub fn block_starts_bytes_max(&self) -> usize {
        let text = self.body.as_ref().and_then(|(_, text)| text.as_deref());
        text.map_or(0, |text| {
            let line_ends = text
                .bytes()
                .filter(|&byte| byte == b'\n' || byte == b'\r')
                .count();
            4 * (line_ends + 2)
        })
    }
}

/// Reads the stored facts of the events at `sequences` of `session_id`, on `reader`, by sequence.
/// Fails on a body whose payload states no length or that does not decode to it, and on a payload
/// no JSON function reads, as [`payload_damage_of`] names it.
pub fn read_streamed_pieces(
    reader: &Connection,
    session_id: &SessionId,
    sequences: &[i64],
) -> rusqlite::Result<HashMap<i64, StreamedPiece>> {
    let read = || {
        let mut statement = reader.prepare_cached(&PAGE_PIECES_SQL)?;
        let mut rows = statement.query(named_params! {
            "@session_id": session_id.text().as_str(),
            "@sequences": serde_json::to_string(sequences).expect("a list of integers serializes"),
            "@inline_max": TRANSCRIPT_ROW_BODY_INLINE_MAX_UTF8_BYTES,
        })?;
        let mut pieces = HashMap::new();
        while let Some(row) = rows.next()? {
            let has_body: bool = row.get(3)?;
            let body = has_body
                .then(|| {
                    let body = StoredBodyColumns::read(row, 4)?;
                    Ok::<_, rusqlite::Error>((body.stated_length(4)?, body.decode(4)?))
                })
                .transpose()?;
            pieces.insert(
                row.get(0)?,
                StreamedPiece {
                    joins_sequence: row.get(1)?,
                    is_piece: row.get(2)?,
                    ends_rows: row.get(7)?,
                    body,
                },
            );
        }
        Ok(pieces)
    };
    read().map_err(|error| payload_damage_of(reader, session_id, error))
}

/// Loads, on `reader`, the text of each of `pieces` of `session_id` at `sequences` whose text is
/// not loaded yet.
#[expect(
    clippy::implicit_hasher,
    reason = "the pieces are the stream state's own map, which takes the default hasher"
)]
pub fn load_piece_texts(
    reader: &Connection,
    session_id: &SessionId,
    pieces: &mut HashMap<i64, StreamedPiece>,
    sequences: &[i64],
) -> rusqlite::Result<()> {
    if sequences.is_empty() {
        return Ok(());
    }
    let mut read = || {
        let mut statement = reader.prepare_cached(&PIECE_TEXTS_SQL)?;
        let mut rows = statement.query(named_params! {
            "@session_id": session_id.text().as_str(),
            "@sequences": serde_json::to_string(sequences).expect("a list of integers serializes"),
        })?;
        while let Some(row) = rows.next()? {
            let sequence: i64 = row.get(0)?;
            if let Some((_, text)) = pieces
                .get_mut(&sequence)
                .and_then(|piece| piece.body.as_mut())
            {
                *text = StoredBodyColumns::read(row, 1)?.decode(1)?;
            }
        }
        Ok(())
    };
    read().map_err(|error| payload_damage_of(reader, session_id, error))
}

/// A row still taking pieces.
#[derive(Debug)]
struct OpenRow {
    run_id: RunId,
    row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    next_offset: u64,
    /// The row's block cut, on a reply drawn as markdown.
    cut: Option<StreamingBlockCut>,
}

/// A child run's running count of its events.
#[derive(Debug)]
struct ChildTally {
    parent_run_id: RunId,
    state: RunState,
    failure_cause: Option<RunFailureCause>,
    total: u64,
    readable: u64,
    /// Whether its events were counted when the stream met it.
    is_counted: bool,
    /// Whether `failure_cause` was read for the failed state it reads now.
    is_cause_read: bool,
    /// Whether that read found a cause that reads as one, or none stored.
    is_cause_readable: bool,
}

/// The rows and child runs one session stream is following.
#[derive(Debug)]
pub struct TranscriptStreamState {
    /// Open rows, by the sequence of their first piece.
    open_rows: HashMap<i64, OpenRow>,
    /// Every run the stream met, with its tally when it is a child.
    runs: HashMap<RunId, Option<ChildTally>>,
    /// The parse a reply's pieces are cut into blocks by.
    parse: BlockParse,
}

impl TranscriptStreamState {
    /// A stream following nothing yet, which cuts a reply into blocks by `parse`.
    pub fn new(parse: BlockParse) -> Self {
        Self {
            open_rows: HashMap::new(),
            runs: HashMap::new(),
            parse,
        }
    }

    /// Whether the cut of the row `event`, with stored facts `stored`, reads its text: a reply
    /// that may be drawn as markdown and whose row is new, met partway, or open with its cut.
    pub fn reads_text_of(&self, event: &EventEnvelope, stored: &StreamedPiece) -> bool {
        stored.is_piece
            && prose_body_of(event.event_type.0.as_str(), &event.payload).is_some()
            && stored.joins_sequence.is_none_or(|anchor_sequence| {
                self.open_rows
                    .get(&anchor_sequence)
                    .is_none_or(|open_row| open_row.cut.is_some())
            })
    }

    /// Where `event`, a piece of `run_id` with stored facts `stored` carrying `content`, sits in
    /// its row with the block starts it froze, read on `reader` when the stream meets the row
    /// partway; `read_bound` is where the session's reads stop. A cut that fails leaves the piece
    /// its failure, and the row's later pieces no starts. Fails when SQLite refuses the seed read.
    pub fn place_piece(
        &mut self,
        reader: &Connection,
        read_bound: i64,
        event: &EventEnvelope,
        run_id: RunId,
        stored: &StreamedPiece,
        content: TranscriptRowContent,
    ) -> rusqlite::Result<SessionStreamPiece> {
        let sequence = i64::from(event.sequence);
        let anchor_sequence = stored.joins_sequence.unwrap_or(sequence);
        let byte_length = stored.body.as_ref().map_or(0, |(length, _)| *length);
        let text = stored
            .body
            .as_ref()
            .and_then(|(_, text)| text.as_deref())
            .unwrap_or_default();
        let prose = prose_body_of(event.event_type.0.as_str(), &event.payload);
        let mut block_cut_failure = None;
        let mut open_row = match self.open_rows.remove(&anchor_sequence) {
            Some(open_row) => open_row,
            None if stored.joins_sequence.is_none() => OpenRow {
                run_id,
                row_id: event.id.clone(),
                next_offset: 0,
                cut: prose.map(|prose| StreamingBlockCut::new(prose, self.parse)),
            },
            None => {
                let (row_id, offset): (String, i64) = reader
                    .prepare_cached(&ROW_PLACE_SQL)?
                    .query_row(
                        named_params! {
                            "@session_id": event.session_id.text().as_str(),
                            "@anchor_sequence": anchor_sequence,
                            "@sequence": sequence,
                            "@read_bound": read_bound,
                        },
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|error| payload_damage_of(reader, &event.session_id, error))?;
                let received = match prose {
                    Some(_) => read_row_text_before(reader, read_bound, event, anchor_sequence)?,
                    None => String::new(),
                };
                let cut = match prose.filter(|prose| prose.admits(&received)) {
                    None => None,
                    Some(prose) => match StreamingBlockCut::seeded(prose, &received, self.parse) {
                        Ok(cut) => Some(cut),
                        Err(error) => {
                            block_cut_failure = Some(error.logged());
                            None
                        }
                    },
                };
                OpenRow {
                    run_id,
                    row_id: FreeFormText::new(row_id).expect("a stored event id is an event id"),
                    next_offset: u64::try_from(offset).expect("a size is not negative"),
                    cut,
                }
            }
        };
        // A body declaring nothing stops being drawn as markdown once an escape byte arrives.
        if open_row
            .cut
            .as_ref()
            .is_some_and(|cut| !cut.prose().admits(text))
        {
            open_row.cut = None;
        }
        let mut block_starts = None;
        if let Some(cut) = open_row.cut.as_mut() {
            match cut.push(text) {
                Ok(starts) => block_starts = starts,
                Err(error) => {
                    block_cut_failure = Some(error.logged());
                    open_row.cut = None;
                }
            }
        }
        let piece = SessionStreamPiece {
            row_id: open_row.row_id.clone(),
            offset: SafeInt::new(open_row.next_offset).expect("an offset is a safe integer"),
            content,
            block_starts,
            block_cut_failure,
        };
        self.open_rows.insert(
            anchor_sequence,
            OpenRow {
                next_offset: open_row.next_offset + byte_length,
                ..open_row
            },
        );
        Ok(piece)
    }

    /// The summary `event`, filed under `run_id`, carries when that run is a child: its count
    /// through this event, read on `reader` when the stream first meets the child, and complete
    /// unless some of its events cannot be read, as of `observed_at`, with the cause of its own
    /// failure: taken from its `agent.run.failed`, or read once from the log at the first of its
    /// events framed while it reads failed; a cause that does not read as one is logged, read as
    /// none and marks the child incomplete, so one bad row never ends the stream. Fails when SQLite
    /// refuses a read.
    pub fn child_run_summary(
        &mut self,
        reader: &Connection,
        read_bound: i64,
        event: &EventEnvelope,
        run_id: RunId,
        observed_at: &WireInstant,
    ) -> rusqlite::Result<Option<ChildRunSummary>> {
        let is_own_event = transcript_own_run_id_of(Some(&event.payload))
            .is_some_and(|own| own == run_id.to_string());
        let tally = if let Some(tally) = self.runs.get_mut(&run_id) {
            if let Some(tally) = tally.as_mut().filter(|_| is_own_event) {
                tally.total += 1;
                tally.readable += 1;
                if let Some(run) = RunStateReader::new(reader).read_run_parentage(&run_id)? {
                    tally.state = run.state;
                    if let Some(parent) = run.parent_run_id.filter(|parent| *parent != run_id) {
                        tally.parent_run_id = parent;
                    }
                }
                if tally.state != RunState::Failed {
                    tally.failure_cause = None;
                    tally.is_cause_read = false;
                    tally.is_cause_readable = true;
                } else if event.event_type.0.as_str() == SessionEventType::AgentRunFailed.as_str() {
                    let cause = failure_cause_of(event, &run_id);
                    tally.is_cause_readable = cause.is_readable;
                    tally.failure_cause = cause.cause;
                    tally.is_cause_read = true;
                } else if !tally.is_cause_read {
                    // A turn's end framed before the run's failure, in the same write.
                    let cause =
                        read_run_failure_cause(reader, &event.session_id, &run_id, read_bound)?;
                    tally.is_cause_readable = cause.is_readable;
                    tally.failure_cause = cause.cause;
                    tally.is_cause_read = true;
                }
            }
            tally
        } else {
            let tally = seed_child_tally(reader, read_bound, event, &run_id)?;
            self.runs.entry(run_id).or_insert(tally)
        };
        let Some(tally) = tally else {
            return Ok(None);
        };
        Ok(Some(ChildRunSummary {
            run_id,
            parent_run_id: tally.parent_run_id,
            state: tally.state,
            failure_cause: tally.failure_cause.clone(),
            event_count: SafeInt::new(tally.readable).expect("an event count is a safe integer"),
            completeness: if tally.is_counted
                && tally.is_cause_readable
                && tally.readable == tally.total
            {
                ChildRunCompleteness::Complete {}
            } else {
                ChildRunCompleteness::Incomplete {
                    cause: ChildRunIncompleteCause::DetailFetchFailed,
                    observed_at: observed_at.clone(),
                }
            },
        }))
    }

    /// Close the rows that `event` ends according to its stored facts, including reasoning and
    /// rows with no markdown cut. Release the child tally when the run ends.
    pub fn forget_ended(
        &mut self,
        event: &EventEnvelope,
        run_id: RunId,
        stored: Option<&StreamedPiece>,
    ) -> Option<BoundedVec<SessionStreamEndedRow, 1, { usize::MAX }>> {
        let event_type = event.event_type.0.as_str();
        let is_run_end = is_run_terminal_event_type(event_type);
        let mut ended_rows = Vec::new();
        if stored.is_some_and(|piece| piece.ends_rows) {
            let ended: Vec<i64> = self
                .open_rows
                .iter()
                .filter(|(_, open_row)| open_row.run_id == run_id)
                .map(|(anchor_sequence, _)| *anchor_sequence)
                .collect();
            for anchor_sequence in ended {
                let open_row = self
                    .open_rows
                    .remove(&anchor_sequence)
                    .expect("the row was just found open");
                let (block_starts, block_cut_failure) = open_row
                    .cut
                    .as_ref()
                    .map_or_else(Default::default, finished);
                ended_rows.push(SessionStreamEndedRow {
                    row_id: open_row.row_id,
                    block_starts,
                    block_cut_failure,
                });
            }
        }
        if is_run_end {
            self.runs.remove(&run_id);
        }
        BoundedVec::new(ended_rows)
    }
}

// The starts an ended row's cut left unsent, or why its last cut failed.
fn finished(cut: &StreamingBlockCut) -> (Option<BlockStarts>, Option<BlockCutFailure>) {
    match cut.finish() {
        Ok(block_starts) => (block_starts, None),
        Err(error) => (None, Some(BlockCutError::logged(error))),
    }
}

// The child tally of `run_id` through `event`, or `None` for a run with no parent.
fn seed_child_tally(
    reader: &Connection,
    read_bound: i64,
    event: &EventEnvelope,
    run_id: &RunId,
) -> rusqlite::Result<Option<ChildTally>> {
    let parent_run_id = RunStateReader::new(reader)
        .read_run_parentage(run_id)?
        .and_then(|run| run.parent_run_id);
    let Some(parent_run_id) = parent_run_id.filter(|parent| parent != run_id) else {
        return Ok(None);
    };
    let run_key = run_id.to_string();
    let mut counts = read_child_counts(
        reader,
        &event.session_id,
        std::slice::from_ref(&run_key),
        i64::from(event.sequence),
        read_bound,
    )?;
    Ok(counts.remove(&run_key).map(|count| ChildTally {
        parent_run_id,
        is_cause_read: count.is_counted && count.state == RunState::Failed,
        is_cause_readable: count.is_cause_readable,
        state: count.state,
        failure_cause: count.failure_cause,
        total: count.total,
        readable: count.readable,
        is_counted: count.is_counted,
    }))
}

// The cause `event`, `run_id`'s `agent.run.failed`, carries, none for one that carries none.
fn failure_cause_of(event: &EventEnvelope, run_id: &RunId) -> FailureCauseRead {
    FailureCauseRead::of(
        run_id.text().as_str(),
        event
            .payload
            .get("failureCause")
            .map(|cause| serde_json::from_value(cause.clone())),
    )
}

// The text of the row anchored at `anchor_sequence` before `event`, from its readable pieces.
fn read_row_text_before(
    reader: &Connection,
    read_bound: i64,
    event: &EventEnvelope,
    anchor_sequence: i64,
) -> rusqlite::Result<String> {
    let read = || {
        let mut statement = reader.prepare_cached(&ROW_TEXT_BEFORE_SQL)?;
        let mut rows = statement.query(named_params! {
            "@session_id": event.session_id.text().as_str(),
            "@anchor_sequence": anchor_sequence,
            "@sequence": i64::from(event.sequence),
            "@read_bound": read_bound,
        })?;
        let mut text = String::new();
        while let Some(row) = rows.next()? {
            text.push_str(
                &StoredBodyColumns::read(row, 0)?
                    .decode(0)?
                    .unwrap_or_default(),
            );
        }
        Ok(text)
    };
    read().map_err(|error| payload_damage_of(reader, &event.session_id, error))
}

#[cfg(test)]
mod tests;
