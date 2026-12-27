//! Which run position of its run each event belongs to. Folding a run's events in log order, a turn
//! boundary or a steer moves the run to its next position, and an accepted rollback ends the epoch
//! it rewound and opens the next at its point. Any other event takes the run position of its own
//! execution: the source stamped on a row appended after a cut, else the run position its tool call
//! opened at, else the run position the run stands at. A message the person sent that moved, while
//! it waited, to another run takes that run and the run position it stood at at the newest move
//! the log holds. A run first met partway through the log, or met again after its fold ended at a
//! terminal event, is seeded from its log before that event.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::control::AgentRunRolledBackEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::row::{
    TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE, TranscriptRunStamp, UnseenMarker,
};
use sidekicks_contracts::transcript::run_attribution::transcript_run_id_of;
use sidekicks_contracts::transcript::run_facts::USER_MESSAGE_EVENT_TYPE;
use sidekicks_contracts::transcript::turn_attribution::{
    EpochPosition, MESSAGE_MOVED_EVENT_TYPE, QUEUE_ITEM_ID_PAYLOAD_KEY, RUN_POSITION_EVENT_TYPES,
    RUN_START_POSITION, SupersededTurns, TOOL_CALL_OPENING_EVENT_TYPE, add_superseding_cut,
    stamped_source_of, standing_after_message_taken, standing_after_rollback,
    transcript_run_stamp_at, transcript_tool_call_id_of,
};
use sidekicks_contracts::wire::id::IdError;
use sidekicks_store::database::schema::SESSION_EVENTS_RUN_INDEX;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::{json_object_column, safe_int_column};
use sidekicks_store::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use crate::run::superseded::{
    StoredRollbackMismatchError, SupersededTurnsReadError, parse_stored_rollback,
    read_superseded_turns,
};
use crate::run::transitions::is_run_terminal_event_type;

// The rows that end a tool call's held opening: its result, its error and its move to the
// background.
const TOOL_CALL_CLOSING_EVENT_TYPES: [&str; 3] = [
    SessionEventType::AgentToolCallCompleted.as_str(),
    SessionEventType::AgentToolCallFailed.as_str(),
    SessionEventType::AgentToolCallBackgrounded.as_str(),
];

/// The statements a read of where a run stands prepares: its rollbacks, and its turn starts and
/// steers.
pub const RUN_STANDING_STATEMENT_CAPACITY: usize = 2;

// Each read seeks the run's rows through the event log's run-and-type index, bounded strictly
// before the event being seeded, and reads only rows the log can read. The position read names
// that index for its two types, turn starts and steers, which the planner would otherwise leave
// for an index that walks every row of the range.
static SELECT_ROLLBACKS_BEFORE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence, payload FROM session_events AS event
  WHERE session_id = @session_id AND type = @type AND sequence < @before_sequence
    AND run_id = @run_id AND {}
  ORDER BY sequence",
        readable_event_sql("event")
    )
});

static SELECT_POSITIONS_BETWEEN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT payload FROM session_events AS event INDEXED BY {SESSION_EVENTS_RUN_INDEX}
  WHERE session_id = @session_id AND type IN ({})
    AND sequence > @after_sequence AND sequence < @before_sequence
    AND run_id = @run_id AND {}
  ORDER BY sequence",
        sql_list_of(RUN_POSITION_EVENT_TYPES),
        readable_event_sql("event")
    )
});

// The newest move of the message `@queue_item_id` after `@after_sequence`, on the log's type index:
// its sequence and the run it moved to.
static SELECT_MESSAGE_MOVE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence, run_id FROM session_events AS event
  WHERE session_id = @session_id AND type = '{MESSAGE_MOVED_EVENT_TYPE}'
    AND sequence > @after_sequence AND {}
    AND json_extract(payload, '$.{QUEUE_ITEM_ID_PAYLOAD_KEY}') = @queue_item_id
  ORDER BY sequence DESC
  LIMIT 1",
        readable_event_sql("event")
    )
});

/// A command can outlive a second opening of the same provider id.
#[derive(Clone, Copy)]
pub(crate) enum CallOccurrence {
    /// An ordinary tool update follows the newest opening in the run.
    Latest,
    /// Use the command's committed opening or require an unambiguous call.
    Command(Option<i64>),
}

/// The session event position carried on a paired command's ending.
pub(crate) const COMMAND_OPENING_SEQUENCE: &str = "openingSequence";

static SELECT_TOOL_CALL_OPENING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence, payload FROM session_events AS event
  WHERE session_id = @session_id AND type = @type AND sequence < @before_sequence
    AND run_id = @run_id AND {}
    AND json_extract(payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}') = @tool_call_id
    AND (@opening IS NULL OR sequence = @opening)
  ORDER BY sequence DESC
  LIMIT 2",
        readable_event_sql("event")
    )
});

// A call's opening as its row holds it: its sequence and its payload.
type ToolCallOpening = (i64, serde_json::Map<String, serde_json::Value>);

/// Why an event could not be attributed to its turn.
#[derive(Debug, thiserror::Error)]
pub enum TurnAttributionError {
    /// SQLite refused a read of the run's log, or a stored payload is not a JSON object.
    #[error("a read of a run's turns failed")]
    Database(#[from] rusqlite::Error),
    /// An `agent.run.rolledBack` does not match its contract.
    #[error(transparent)]
    Rollback(#[from] StoredRollbackMismatchError),
    /// The run's superseded turns could not be read.
    #[error(transparent)]
    SupersededTurns(#[from] SupersededTurnsReadError),
    /// An event's payload names its run by text that is not a run id, which only a write outside
    /// the append path can leave.
    #[error("the event at sequence {sequence} names its run by text that is not a run id")]
    PayloadRunId {
        /// The event's sequence.
        sequence: u64,
        /// Why the text is not a run id.
        #[source]
        cause: IdError,
    },
}

/// One event of a run, attributed: the stamp its row carries, which names the run it belongs to,
/// and, on a `agent.run.rolledBack`, the rollback read into its contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunEventAttribution {
    /// The stamp its row carries.
    pub stamp: TranscriptRunStamp,
    /// The rollback, on an `agent.run.rolledBack`.
    pub(crate) rollback: Option<AgentRunRolledBackEvent>,
}

/// One run's place in the fold.
struct RunFold {
    standing: EpochPosition,
    turns: SupersededTurns,
    unseen: Vec<(i64, UnseenMarker)>,
    // The turn each tool call opened in, held until the call's result, error or move to the
    // background takes it or the run ends; a row after that reads the opening from the log, so
    // the map holds only calls still open.
    opened_tool_calls: HashMap<String, EpochPosition>,
}

impl RunFold {
    fn stamp(&self, source: EpochPosition, sequence: i64) -> TranscriptRunStamp {
        let mut stamp = transcript_run_stamp_at(&self.turns, source);
        stamp.unseen = self.unseen.iter().find_map(|(end, marker)| {
            (sequence < *end && i64::from(marker.from_sequence) <= sequence).then_some(*marker)
        });
        stamp
    }
}

static SELECT_UNSEEN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence, json_extract(payload, '$.fromSequence') FROM session_events AS event
         WHERE session_id = @session_id AND run_id = @run_id AND type = @type
         AND {} ORDER BY sequence DESC",
        readable_event_sql("event")
    )
});

/// The log reads that seed a run's fold on the daemon's read-only connection, none reading past a
/// damaged session's last good point or in a range it skipped. Each fails with
/// [`TurnAttributionError`] when SQLite refuses it or a stored rollback does not match its
/// contract.
pub struct RunTurnReads<'reader, DamagedFrom> {
    reader: &'reader Connection,
    read_damaged_from_sequence: DamagedFrom,
}

/// Attributes one session's events to the turns of their runs. Feed it one ascending stretch of
/// the log in sequence order, a window read or a stream's deliveries; each run is seeded from the
/// log on first sight and after its terminal event, and marked against every rollback of it the
/// log holds by then. It holds one fold per run until that run's terminal event.
pub struct SessionTurnAttribution {
    session_id: SessionId,
    fold_by_run_id: HashMap<RunId, RunFold>,
}

impl<'reader, DamagedFrom> RunTurnReads<'reader, DamagedFrom>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    /// The reads on `reader`; `read_damaged_from_sequence` answers the sequence a damaged
    /// session's reads stop before, `None` for a session that reads whole.
    pub fn new(reader: &'reader Connection, read_damaged_from_sequence: DamagedFrom) -> Self {
        Self {
            reader,
            read_damaged_from_sequence,
        }
    }

    /// The epoch and run position the run stands at just before `before_sequence`.
    pub(crate) fn read_standing_before(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        before_sequence: i64,
    ) -> Result<EpochPosition, TurnAttributionError> {
        let read_bound = session_read_bound(&self.read_damaged_from_sequence, session_id, None);
        let mut standing = RUN_START_POSITION;
        let mut last_rollback_sequence = START_OF_LOG_POSITION;
        let mut rollbacks = self.reader.prepare_cached(&SELECT_ROLLBACKS_BEFORE_SQL)?;
        let mut rollback_rows = rollbacks.query(named_params! {
            "@session_id": session_id.text().as_str(),
            "@type": TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE,
            "@run_id": run_id.text().as_str(),
            "@before_sequence": before_sequence,
            "@read_bound": read_bound,
        })?;
        while let Some(row) = rollback_rows.next()? {
            let sequence: i64 = row.get(0)?;
            let payload = json_object_column(row, 1)?;
            let rollback = parse_stored_rollback(&payload, session_id, sequence)?;
            standing = standing_after_rollback(standing, rollback.target_position);
            last_rollback_sequence = sequence;
        }
        // Turn starts and steers before the last rollback do not move the run: the rollback set
        // its position.
        let mut positions = self.reader.prepare_cached(&SELECT_POSITIONS_BETWEEN_SQL)?;
        let mut position_rows = positions.query(named_params! {
            "@session_id": session_id.text().as_str(),
            "@run_id": run_id.text().as_str(),
            "@after_sequence": last_rollback_sequence,
            "@before_sequence": before_sequence,
            "@read_bound": read_bound,
        })?;
        while let Some(row) = position_rows.next()? {
            let payload = json_object_column(row, 0)?;
            standing = standing_after_message_taken(standing, &payload);
        }
        Ok(standing)
    }

    /// The epoch and run position the run's latest call `tool_call_id` opened at before
    /// `before_sequence`, or `None` when no such call opened.
    pub(crate) fn read_tool_call_opening_before(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        tool_call_id: &str,
        before_sequence: i64,
        occurrence: CallOccurrence,
    ) -> Result<Option<EpochPosition>, TurnAttributionError> {
        let Some((opening_sequence, payload)) = self.read_tool_call_opening(
            session_id,
            run_id,
            tool_call_id,
            before_sequence,
            occurrence,
        )?
        else {
            return Ok(None);
        };
        match stamped_source_of(&payload) {
            Some(source) => Ok(Some(source)),
            None => self
                .read_standing_before(session_id, run_id, opening_sequence)
                .map(Some),
        }
    }

    /// The command's opening before the read bound. If the command started without a
    /// committed position, require a unique readable invocation of this call.
    pub fn read_tool_call_opening_sequence(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        tool_call_id: &str,
        before_sequence: i64,
        opening_sequence: Option<i64>,
    ) -> Result<Option<i64>, TurnAttributionError> {
        Ok(self
            .read_tool_call_opening(
                session_id,
                run_id,
                tool_call_id,
                before_sequence,
                CallOccurrence::Command(opening_sequence),
            )?
            .map(|(sequence, _payload)| sequence))
    }

    // The sequence and payload of the run's newest opening of the call `tool_call_id` before
    // `before_sequence`.
    fn read_tool_call_opening(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        tool_call_id: &str,
        before_sequence: i64,
        occurrence: CallOccurrence,
    ) -> Result<Option<ToolCallOpening>, TurnAttributionError> {
        let read_bound = session_read_bound(&self.read_damaged_from_sequence, session_id, None);
        let opening = match occurrence {
            CallOccurrence::Latest => None,
            CallOccurrence::Command(sequence) => sequence,
        };
        let mut statement = self.reader.prepare_cached(&SELECT_TOOL_CALL_OPENING_SQL)?;
        let mut rows = statement.query(named_params! {
            "@opening": opening,
            "@session_id": session_id.text().as_str(),
            "@type": TOOL_CALL_OPENING_EVENT_TYPE,
            "@run_id": run_id.text().as_str(),
            "@tool_call_id": tool_call_id,
            "@before_sequence": before_sequence,
            "@read_bound": read_bound,
        })?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let found = (row.get(0)?, json_object_column(row, 1)?);
        if matches!(occurrence, CallOccurrence::Command(None)) && rows.next()?.is_some() {
            return Ok(None);
        }
        Ok(Some(found))
    }

    /// The newest move after `after_sequence` of the person's message whose queue item is
    /// `queue_item_id` to another run: the move's sequence and that run, or `None` where it never
    /// moved.
    pub(crate) fn read_message_move_after(
        &self,
        session_id: &SessionId,
        queue_item_id: &str,
        after_sequence: i64,
    ) -> Result<Option<(i64, RunId)>, TurnAttributionError> {
        let read_bound = session_read_bound(&self.read_damaged_from_sequence, session_id, None);
        let moved = self
            .reader
            .prepare_cached(&SELECT_MESSAGE_MOVE_SQL)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@queue_item_id": queue_item_id,
                    "@after_sequence": after_sequence,
                    "@read_bound": read_bound,
                },
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        moved
            .map(|(sequence, run_id)| {
                RunId::new(&run_id)
                    .map(|run_id| (sequence, run_id))
                    .map_err(|cause| TurnAttributionError::PayloadRunId {
                        sequence: sequence.unsigned_abs(),
                        cause,
                    })
            })
            .transpose()
    }

    /// A run's fold seeded from its log before `before_sequence`: where it stands, and its turns
    /// every rollback of it the log holds superseded.
    fn read_seed(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        before_sequence: i64,
    ) -> Result<RunFold, TurnAttributionError> {
        let unseen = self.reader.prepare_cached(&SELECT_UNSEEN)?.query_map(
            named_params! {
                "@session_id":session_id.text().as_str(),
                "@run_id":run_id.text().as_str(),
                "@type":SessionEventType::AgentRunRecoveryStepsUnseen.as_str(),
                "@read_bound":session_read_bound(&self.read_damaged_from_sequence,session_id,None),
            }, |row| Ok((row.get(0)?, UnseenMarker {from_sequence:safe_int_column(row,1)?}))
        )?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(RunFold {
            unseen,
            standing: self.read_standing_before(session_id, run_id, before_sequence)?,
            turns: read_superseded_turns(
                self.reader,
                &self.read_damaged_from_sequence,
                session_id,
                run_id,
            )?,
            opened_tool_calls: HashMap::new(),
        })
    }
}

impl SessionTurnAttribution {
    /// An attribution of `session_id`'s events holding no fold yet.
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            fold_by_run_id: HashMap::new(),
        }
    }

    /// The attribution of an event of a run, or `None` for an event naming none, seeding the run
    /// through `reads` when it holds no fold of it. Fails with [`TurnAttributionError`] when a seed
    /// read fails, an `agent.run.rolledBack` does not match its contract or the payload's run id is
    /// not one.
    pub fn attribute<DamagedFrom>(
        &mut self,
        reads: &RunTurnReads<'_, DamagedFrom>,
        event: &EventEnvelope,
    ) -> Result<Option<RunEventAttribution>, TurnAttributionError>
    where
        DamagedFrom: Fn(&SessionId) -> Option<i64>,
    {
        let event_type = event.event_type.as_str();
        let sequence = i64::from(event.sequence);
        if event_type == TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE {
            return self.attribute_rollback(reads, event).map(Some);
        }
        let Some(payload_run_id) = transcript_run_id_of(Some(&event.payload)) else {
            return Ok(None);
        };
        if let Some(moved) = self.attribute_moved_message(reads, event)? {
            return Ok(Some(moved));
        }
        let run_id =
            RunId::new(payload_run_id).map_err(|cause| TurnAttributionError::PayloadRunId {
                sequence: event.sequence.get(),
                cause,
            })?;
        let mut fold = self.take_fold(reads, &run_id, sequence)?;
        let stamp = if RUN_POSITION_EVENT_TYPES.contains(&event_type) {
            fold.standing = standing_after_message_taken(fold.standing, &event.payload);
            fold.stamp(fold.standing, sequence)
        } else {
            let tool_call_id = transcript_tool_call_id_of(Some(event.category), &event.payload);
            match tool_call_id {
                Some(tool_call_id) if event_type == TOOL_CALL_OPENING_EVENT_TYPE => {
                    let opening = stamped_source_of(&event.payload).unwrap_or(fold.standing);
                    fold.opened_tool_calls
                        .insert(tool_call_id.to_owned(), opening);
                    fold.stamp(opening, sequence)
                }
                Some(_) | None => {
                    let source = self.source_of(reads, event, &run_id, &mut fold, tool_call_id)?;
                    fold.stamp(source, sequence)
                }
            }
        };
        // A terminal event is stamped from the fold and frees it; a later event, after a resume,
        // reseeds the run from the log.
        if !is_run_terminal_event_type(event_type) {
            self.fold_by_run_id.insert(run_id, fold);
        }
        Ok(Some(RunEventAttribution {
            stamp,
            rollback: None,
        }))
    }

    // A sent message's row whose message the log shows moved since to another run: that run, and
    // the stamp it takes where it stood at the newest move, as the move's own row is stamped.
    // `None` for any other row, and for a message that never moved, which its own run stamps.
    fn attribute_moved_message<DamagedFrom>(
        &self,
        reads: &RunTurnReads<'_, DamagedFrom>,
        event: &EventEnvelope,
    ) -> Result<Option<RunEventAttribution>, TurnAttributionError>
    where
        DamagedFrom: Fn(&SessionId) -> Option<i64>,
    {
        if event.event_type.as_str() != USER_MESSAGE_EVENT_TYPE {
            return Ok(None);
        }
        let Some(queue_item_id) = event
            .payload
            .get(QUEUE_ITEM_ID_PAYLOAD_KEY)
            .and_then(|id| id.as_str())
        else {
            return Ok(None);
        };
        let Some((move_sequence, run_id)) = reads.read_message_move_after(
            &self.session_id,
            queue_item_id,
            i64::from(event.sequence),
        )?
        else {
            return Ok(None);
        };
        let moved = reads.read_seed(&self.session_id, &run_id, move_sequence)?;
        Ok(Some(RunEventAttribution {
            stamp: moved.stamp(moved.standing, i64::from(event.sequence)),
            rollback: None,
        }))
    }

    fn attribute_rollback<DamagedFrom>(
        &mut self,
        reads: &RunTurnReads<'_, DamagedFrom>,
        event: &EventEnvelope,
    ) -> Result<RunEventAttribution, TurnAttributionError>
    where
        DamagedFrom: Fn(&SessionId) -> Option<i64>,
    {
        let sequence = i64::from(event.sequence);
        let rollback = parse_stored_rollback(&event.payload, &self.session_id, sequence)?;
        let mut fold = self.take_fold(reads, &rollback.run_id, sequence)?;
        let rewound_epoch = fold.standing.epoch;
        // A rollback the seeding read already counted holds its cut.
        if usize::try_from(rewound_epoch.0.get()).is_ok_and(|epoch| epoch == fold.turns.cuts.len())
        {
            fold.turns = add_superseding_cut(&fold.turns, rollback.target_position);
        }
        let boundary = EpochPosition {
            epoch: rewound_epoch,
            position: rollback.target_position,
        };
        fold.standing = standing_after_rollback(fold.standing, rollback.target_position);
        let stamp = fold.stamp(boundary, sequence);
        self.fold_by_run_id.insert(rollback.run_id, fold);
        Ok(RunEventAttribution {
            stamp,
            rollback: Some(rollback),
        })
    }

    // The turn a row of the run belongs to. The call's result, its error or the provider's move of
    // it to the background releases the held opening. A command ending uses the original
    // position in the log, leaving a later use of the same call id in the fold.
    fn source_of<DamagedFrom>(
        &self,
        reads: &RunTurnReads<'_, DamagedFrom>,
        event: &EventEnvelope,
        run_id: &RunId,
        fold: &mut RunFold,
        tool_call_id: Option<&str>,
    ) -> Result<EpochPosition, TurnAttributionError>
    where
        DamagedFrom: Fn(&SessionId) -> Option<i64>,
    {
        let stamped_source = stamped_source_of(&event.payload);
        let Some(tool_call_id) = tool_call_id else {
            return Ok(stamped_source.unwrap_or(fold.standing));
        };
        let occurrence =
            if event.event_type.as_str() == SessionEventType::AgentCommandEnded.as_str() {
                CallOccurrence::Command(
                    event
                        .payload
                        .get(COMMAND_OPENING_SEQUENCE)
                        .and_then(|value| value.as_i64()),
                )
            } else {
                CallOccurrence::Latest
            };
        let held = if matches!(occurrence, CallOccurrence::Command(_)) {
            None
        } else if TOOL_CALL_CLOSING_EVENT_TYPES.contains(&event.event_type.as_str()) {
            fold.opened_tool_calls.remove(tool_call_id)
        } else {
            fold.opened_tool_calls.get(tool_call_id).copied()
        };
        if let Some(source) = stamped_source.or(held) {
            return Ok(source);
        }
        Ok(reads
            .read_tool_call_opening_before(
                &self.session_id,
                run_id,
                tool_call_id,
                i64::from(event.sequence),
                occurrence,
            )?
            .unwrap_or(fold.standing))
    }

    // The run's held fold, taken out of the map, or one seeded from the log before `sequence`.
    fn take_fold<DamagedFrom>(
        &mut self,
        reads: &RunTurnReads<'_, DamagedFrom>,
        run_id: &RunId,
        sequence: i64,
    ) -> Result<RunFold, TurnAttributionError>
    where
        DamagedFrom: Fn(&SessionId) -> Option<i64>,
    {
        match self.fold_by_run_id.remove(run_id) {
            Some(held) => Ok(held),
            None => reads.read_seed(&self.session_id, run_id, sequence),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_store::events::session::read::{SessionEventFilter, SessionEventReads};
    use sidekicks_store::events::test_log::SessionTestLog;

    use super::{RunTurnReads, SessionTurnAttribution};
    use crate::questions::schema::schema_parts;

    // Run A opens `call-1` in turn 2 and the provider moves it to the background; A stands at turn
    // 5 when the case's rollback, if any, lands, and the call's unstamped close comes after. The
    // close takes the turn the call opened in, read from the log, and is superseded with it.
    // Killed by a close stamped where the run stands once the background row ended the held
    // opening: turn 5 (`no_rollback`), turn 1 of the cut's epoch, not superseded (`cut_below`),
    // and turn 3 of it (`cut_above`).
    #[rstest]
    #[case::no_rollback(None, None)]
    #[case::cut_below(Some(1), Some(1))]
    #[case::cut_above(Some(3), None)]
    fn a_background_calls_close_sits_at_its_opening_and_is_superseded_with_it(
        #[case] target_position: Option<u64>,
        #[case] superseded_at: Option<u64>,
    ) {
        let log = SessionTestLog::new(schema_parts());
        let session_id = log.session_id;
        let run_id = log.run_id;
        let turn_started = |turn_number: u64| {
            log.write(
                json!({
                    "type": "agent.turn.started",
                    "payload": {
                        "sessionId": session_id,
                        "runId": run_id,
                        "runVersion": 1,
                        "turnNumber": turn_number,
                    },
                }),
                None,
            );
        };
        let tool_row = |event_type: &str, body: &str| {
            log.write(
                json!({
                    "type": event_type,
                    "payload": {
                        "sessionId": session_id,
                        "runId": run_id,
                        "toolName": "Bash",
                        "toolCallId": "call-1",
                    },
                }),
                Some(body),
            );
        };
        turn_started(1);
        turn_started(2);
        tool_row("agent.toolCall.invoked", "sleep 600");
        log.write(
            json!({
                "type": "agent.toolCall.backgrounded",
                "payload": {
                    "sessionId": session_id,
                    "runId": run_id,
                    "toolName": "Bash",
                    "toolCallId": "call-1",
                    "taskId": "task-1",
                    "survivesRestart": false,
                },
            }),
            Some("Moved to the background as task-1"),
        );
        for turn_number in 3..=5 {
            turn_started(turn_number);
        }
        if let Some(target_position) = target_position {
            log.write(
                json!({
                    "type": "agent.run.rolledBack",
                    "payload": {
                        "sessionId": session_id,
                        "runId": run_id,
                        "runVersion": 2,
                        "targetPosition": target_position,
                    },
                }),
                None,
            );
        }
        tool_row("agent.toolCall.completed", "done");

        let reader = log.database.reader();
        let no_damage = |_: &SessionId| None;
        let events = SessionEventReads::new(&reader, no_damage)
            .read_after(&session_id, -1, -1, SessionEventFilter::default())
            .expect("the run's events read");
        let reads = RunTurnReads::new(&reader, no_damage);
        let mut attribution = SessionTurnAttribution::new(session_id);
        let stamps: Vec<_> = events
            .iter()
            .map(|event| {
                attribution
                    .attribute(&reads, event)
                    .expect("each event is attributed")
                    .expect("each event is the run's")
                    .stamp
            })
            .collect();
        let close = stamps.last().expect("the close is attributed");

        assert_eq!(
            (
                close.epoch.0.get(),
                close.position.0.get(),
                close
                    .superseded
                    .map(|marker| marker.target_position.0.get()),
            ),
            (0, 2, superseded_at)
        );
    }

    // A message sent toward run A while A stood at turn 2 moves, waiting, to run B, which stands
    // at turn 1, and opens B's turn 2. A rollback of A to turn 0 leaves its row; one of B to turn
    // 0 supersedes it. Killed by the row stamped with the run its payload names: A at turn 2, cut
    // at 0 by A's rollback and untouched by B's.
    #[rstest]
    #[case::rollback_of_the_run_sent_toward(false, None)]
    #[case::rollback_of_the_run_that_took_it(true, Some(0))]
    fn a_moved_message_goes_with_the_run_that_took_it(
        #[case] is_rollback_of_the_run_that_took_it: bool,
        #[case] superseded_at: Option<u64>,
    ) {
        let log = SessionTestLog::new(schema_parts());
        let session_id = log.session_id;
        let sent_toward = log.run_id;
        let took_it = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let turn_started = |run_id: RunId, turn_number: u64| {
            log.write(
                json!({
                    "type": "agent.turn.started",
                    "payload": {
                        "sessionId": session_id,
                        "runId": run_id,
                        "runVersion": 1,
                        "turnNumber": turn_number,
                    },
                }),
                None,
            );
        };
        turn_started(sent_toward, 1);
        turn_started(sent_toward, 2);
        turn_started(took_it, 1);
        let queue_item_id = mint_uuid_v7().to_string();
        log.write(
            json!({
                "type": "user.message.sent",
                "payload": {
                    "sessionId": session_id,
                    "queueItemId": queue_item_id,
                    "runId": sent_toward,
                    "actor": "device-1",
                    "message": "carry on",
                    "firstWords": "carry on",
                },
            }),
            None,
        );
        log.write(
            json!({
                "type": "user.message.moved",
                "payload": {
                    "sessionId": session_id,
                    "queueItemId": queue_item_id,
                    "runId": took_it,
                },
            }),
            None,
        );
        turn_started(took_it, 2);
        log.write(
            json!({
                "type": "agent.run.rolledBack",
                "payload": {
                    "sessionId": session_id,
                    "runId": if is_rollback_of_the_run_that_took_it { took_it } else { sent_toward },
                    "runVersion": 2,
                    "targetPosition": 0,
                },
            }),
            None,
        );

        let reader = log.database.reader();
        let no_damage = |_: &SessionId| None;
        let events = SessionEventReads::new(&reader, no_damage)
            .read_after(&session_id, -1, -1, SessionEventFilter::default())
            .expect("the session's events read");
        let reads = RunTurnReads::new(&reader, no_damage);
        let mut attribution = SessionTurnAttribution::new(session_id);
        let mut sent = None;
        for event in &events {
            let attributed = attribution
                .attribute(&reads, event)
                .expect("each event is attributed");
            if event.event_type.as_str() == "user.message.sent" {
                sent = attributed;
            }
        }
        let sent = sent.expect("the sent message belongs to a run");

        assert_eq!(
            (
                sent.stamp.run_id,
                sent.stamp.epoch.0.get(),
                sent.stamp.position.0.get(),
                sent.stamp
                    .superseded
                    .map(|marker| marker.target_position.0.get()),
            ),
            (took_it, 0, 1, superseded_at)
        );
    }
}
