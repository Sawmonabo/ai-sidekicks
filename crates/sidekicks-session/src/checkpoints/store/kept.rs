//! The reads of the checkpoints no later undo cut away: one by the point a request names, a
//! session's list, the one a turn's start wrote, the first of a run's newest turn, the turns that
//! reopened a prompt, the one before a queue item's sent prompt, the lead's last one before a point
//! at a prompt sent through the queue, and those of the runs an undo reaches from a point on.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::{
    SessionEventCursorUnresolvable, decode_event_cursor,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{SessionRestoreTarget, SnapshotId};
use sidekicks_contracts::transcript::turn_attribution::{
    SupersededTurns, TURN_END_EVENT_TYPES, transcript_run_stamp_at,
};
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::cloud::store::can_undo_bring_back;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};

use super::{
    Checkpoint, CheckpointBoundary, ReachedBindings, StoredCheckpoint, stored_checkpoint_of,
};
use crate::run::superseded::{
    StoredRollbackMismatchError, SupersededTurnsReadError, read_run_rollbacks,
    read_superseded_turns,
};

// The provider's id of the turn of `@run_id` numbered `@turn_number` that the message at
// `@message_sequence` opened or steered: the start of that number nearest the message, since a
// prompt's turn starts just after it and a steer's turn last started before it.
static PROVIDER_TURN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(started.payload, '$.providerTurnId')
  FROM session_events AS started
  WHERE started.session_id = @session_id AND started.run_id = @run_id AND started.type = '{}'
    AND {}
    AND json_extract(started.payload, '$.turnNumber') = @turn_number
  ORDER BY abs(started.sequence - @message_sequence)
  LIMIT 1",
        SessionEventType::AgentTurnStarted.as_str(),
        readable_event_sql("started"),
    )
});

/// The physical prompt id in this conversation. A fork can assign a new id,
/// retain the source id or use the queue item's own id unchanged.
pub fn read_provider_message_id(
    reader: &Connection,
    item: QueueItemId,
) -> rusqlite::Result<QueueItemId> {
    reader
        .prepare_cached("SELECT coalesce(provider_message_id, id) FROM queue_items WHERE id = ?1")?
        .query_row([item.to_string()], |row| {
            text_column(row, 0, |text| QueueItemId::new(&text))
        })
}

/// The provider's id of the turn `checkpoint`'s message opened or steered, where its start recorded
/// one.
pub fn read_provider_turn_id(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    checkpoint: &Checkpoint,
) -> rusqlite::Result<Option<ProviderTurnId>> {
    Ok(reader
        .prepare_cached(&PROVIDER_TURN_SQL)
        .and_then(|mut statement| {
            statement
                .query_row(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@run_id": checkpoint.run_id.text().as_str(),
                        "@turn_number": i64::from(checkpoint.turn_number),
                        "@message_sequence": i64::from(checkpoint.message_sequence),
                        "@read_bound": session_read_bound(read_damaged, &session_id, None),
                    },
                    |row| optional_text_column(row, 0, ProviderTurnId::new),
                )
                .optional()
        })?
        .flatten())
}

// The session's lead runs made after `@run_id` that have left `queued`, oldest first: a run id is
// a UUIDv7, so the ids' order is the order the runs were made.
static LATER_LEAD_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run_id FROM runs
  WHERE session_id = @session_id
    AND parent_run_id IS NULL
    AND state <> '{}'
    AND run_id > @run_id
  ORDER BY run_id",
        <&'static str>::from(RunState::Queued)
    )
});

const CHECKPOINT_BY_ID_SQL: &str =
    select_checkpoints!("WHERE checkpoint_id = @checkpointId AND session_id = @sessionId");

// A cloud prompt has no local turn. The local conversation is restored to the preceding
// prompt the lead took, even when cloud delivery wrote no checkpoint.
static CLOUD_MESSAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM session_events AS sent WHERE session_id = @sessionId
       AND sequence = @messageSequence AND type = '{}' AND {}
       AND json_extract(payload, '$.cloudTask') IS NOT NULL)",
        SessionEventType::UserMessageSent.as_str(),
        readable_event_sql("sent")
    )
});

const CHECKPOINT_BY_MESSAGE_SQL: &str =
    select_checkpoints!("WHERE session_id = @sessionId AND message_sequence = @messageSequence");

const CHECKPOINTS_OF_SESSION_SQL: &str =
    select_checkpoints!("WHERE session_id = @sessionId ORDER BY message_sequence");

// The checkpoint the start of turn `@turnNumber` of `@runId` wrote, the turn's first: each of the
// turn's steers takes a later position. Read on the checkpoints' turn index.
const TURN_START_CHECKPOINT_SQL: &str = select_checkpoints!(
    "WHERE run_id = @runId AND turn_number = @turnNumber AND session_id = @sessionId
  ORDER BY position LIMIT 1"
);

// The first checkpoint of the newest turn of `@runId`, its newest epoch's last turn at its lowest
// position, read on the run's rows of the session's checkpoint order; none where that turn ended
// completed, or ended before the run's newest refusal as too long for the context window, so an
// earlier turn is never read for a refusal that opened none. The end is probed on the turn ends'
// unique index, whose condition the category and the end types repeat so the probe can use it.
// Any completed end counts, a damaged one too, so a turn that worked is never taken.
static LAST_TURN_CHECKPOINT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT * FROM ({}) AS last
  WHERE NOT EXISTS (SELECT 1 FROM session_events AS ended
    WHERE ended.category = '{category}' AND ended.type IN ({ends}) AND ended.run_id = last.run_id
      AND ended.turn_number = last.turn_number
      AND (ended.type = '{completed}' OR ended.sequence < (SELECT max(refused.sequence)
        FROM session_events AS refused
        WHERE refused.session_id = last.session_id AND refused.run_id = last.run_id
          AND refused.type = '{refused}')))",
        select_checkpoints!(
            "WHERE run_id = @runId AND session_id = @sessionId
  ORDER BY epoch DESC, turn_number DESC, position LIMIT 1"
        ),
        category = EventCategory::RunLifecycle.as_str(),
        ends = sql_list_of(TURN_END_EVENT_TYPES),
        completed = SessionEventType::AgentTurnCompleted.as_str(),
        refused = SessionEventType::AgentRunContextWindowExceeded.as_str(),
    )
});

// The turns of `@runId` whose start reopened the prompt the queue item `@openingId` sent, read on
// the checkpoints' turn index.
const REOPENING_TURNS_SQL: &str = "SELECT DISTINCT turn_number FROM session_checkpoints
  WHERE run_id = @runId AND session_id = @sessionId AND turn_opening_id = @openingId
  ORDER BY turn_number";

// The checkpoint before the `user.message.sent` the queue item `@correlationId` was recorded as,
// found through the correlation index.
static SENT_MESSAGE_CHECKPOINT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND message_sequence = (SELECT sequence FROM session_events
    WHERE correlation_id = @correlationId AND session_id = @sessionId AND type = '{}'
    ORDER BY sequence LIMIT 1)",
        select_checkpoints!("WHERE session_id = @sessionId"),
        SessionEventType::UserMessageSent.as_str()
    )
});

/// Whether a checkpoint aliased `kept` survives every readable rollback in `@sessionId`.
/// Each rollback cuts positions past its target in its own epoch and all earlier epochs.
pub static KEPT_CHECKPOINT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "NOT EXISTS (SELECT 1 FROM (
    SELECT run_id, json_extract(payload, '$.targetPosition') AS point,
      ROW_NUMBER() OVER (PARTITION BY run_id ORDER BY sequence) - 1 AS rewound_epoch
    FROM session_events AS event
    WHERE session_id = @sessionId AND type = '{}' AND {}) AS rollbacks
  WHERE rollbacks.run_id = kept.run_id AND rollbacks.rewound_epoch >= kept.epoch
    AND rollbacks.point < kept.position)",
        SessionEventType::AgentRunRolledBack.as_str(),
        readable_event_sql("event"),
    )
});

// The newest checkpoint of a lead run before `@messageSequence` that stands at a prompt sent
// through the queue, with its queue item. Read newest first on the session's prompt order, so
// it stops at the first it keeps. A reply instead names the exact point of its attributed
// turn, including an opening with no new queued prompt.
static LEAD_MESSAGE_BEFORE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT kept.checkpoint_id, kept.session_id, kept.message_sequence, kept.run_id,
    kept.turn_number, kept.epoch, kept.position, kept.created_at, kept.turn_opening_id,
    json_extract(sent.payload, '$.queueItemId')
  FROM session_checkpoints AS kept
    JOIN runs ON runs.run_id = kept.run_id
    JOIN session_events AS sent
      ON sent.session_id = kept.session_id AND sent.sequence = kept.message_sequence
  WHERE kept.session_id = @sessionId AND kept.message_sequence < @messageSequence
    AND runs.parent_run_id IS NULL AND {readable_sent}
    AND ((@reply IS NULL AND sent.type = '{sent}'
           AND json_extract(sent.payload, '$.queueItemId') IS NOT NULL
           AND json_extract(sent.payload, '$.cloudTask') IS NULL)
      OR (kept.checkpoint_id = @reply AND EXISTS (
          SELECT 1 FROM session_events AS reply
           WHERE reply.session_id = kept.session_id AND reply.sequence = @messageSequence - 1
             AND {readable_reply})))
    AND {kept}
  ORDER BY kept.message_sequence DESC LIMIT 1",
        kept = *KEPT_CHECKPOINT_SQL,
        sent = SessionEventType::UserMessageSent.as_str(),
        readable_sent = readable_event_sql("sent"),
        readable_reply = readable_event_sql("reply"),
    )
});

// The checkpoints `reached_checkpoints!` names, in prompt order.
const CHECKPOINTS_REACHED_FROM_SQL: &str = concat!(
    select_checkpoints!("AS checkpoints\n WHERE "),
    reached_checkpoints!(),
    "\n ORDER BY checkpoints.message_sequence"
);

/// Why a checkpoint could not be read for an undo's target.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointReadError {
    /// The target's message cursor names no place in the session's log.
    #[error(transparent)]
    CursorUnresolvable(#[from] SessionEventCursorUnresolvable),
    /// A later undo cut the conversation back past the checkpoint's turn, so the history it
    /// stands in no longer exists.
    #[error("checkpoint {} lies in history a later undo cut away", .checkpoint_id.as_str())]
    Superseded {
        /// The checkpoint.
        checkpoint_id: SnapshotId,
    },
    /// SQLite failed the read, or a stored column did not read as its type.
    #[error("the checkpoint could not be read")]
    Database(#[from] rusqlite::Error),
    /// A stored rollback of the checkpoint's run does not match its contract.
    #[error(transparent)]
    Rollback(#[from] StoredRollbackMismatchError),
}

impl From<SupersededTurnsReadError> for CheckpointReadError {
    fn from(error: SupersededTurnsReadError) -> Self {
        match error {
            SupersededTurnsReadError::Database(error) => Self::Database(error),
            SupersededTurnsReadError::Rollback(error) => Self::Rollback(error),
        }
    }
}

// When the provider recorded work after the last local turn, the end capture is the only
// checkpoint. The start and the last steer are both needed: one names the saved tree, the other
// is the last run position kept by the rollback.
fn after_turn(
    connection: &Connection,
    read_damaged: impl Fn(&SessionId) -> Option<i64>,
    pressed: &Checkpoint,
) -> Result<Option<StoredCheckpoint>, CheckpointReadError> {
    static END: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT event.sequence FROM session_events AS event
         WHERE event.session_id = @session AND event.run_id = @run AND event.type IN ({})
           AND json_extract(event.payload, '$.turnNumber') = @turn AND {}
         ORDER BY event.sequence DESC LIMIT 1",
            sql_list_of(TURN_END_EVENT_TYPES),
            readable_event_sql("event")
        )
    });
    let session_id = pressed.session_id;
    let later = pressed.later_runs(connection)?;
    let reached = checkpoints_reached_from(connection, &read_damaged, session_id, pressed, &later)?;
    let mut last_position = pressed.turn.position;
    let next = reached
        .into_iter()
        .filter(|next| {
            let point = &next.checkpoint;
            if point.run_id == pressed.run_id && point.turn_number == pressed.turn_number {
                if point.turn.position.0 > last_position.0 {
                    last_position = point.turn.position;
                }
                false
            } else {
                true
            }
        })
        .min_by_key(|next| {
            let point = &next.checkpoint;
            (point.run_id, point.turn_number, point.turn.position.0)
        });
    if next.is_some() {
        return Ok(next);
    }
    let Some(end) = connection
        .prepare_cached(&END)?
        .query_row(
            named_params! {
                "@session": session_id.text().as_str(),
                "@run": pressed.run_id.text().as_str(),
                "@turn": i64::from(pressed.turn_number),
                "@read_bound": session_read_bound(read_damaged, &session_id, None),
            },
            |row| safe_int_column(row, 0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let opening =
        turn_start_checkpoint(connection, session_id, pressed.run_id, pressed.turn_number)?;
    Ok(opening.map(|mut stored| {
        stored.checkpoint.boundary = CheckpointBoundary::AfterTurn { end, last_position };
        stored
    }))
}

// The first provider turn may have no matching local message at all. In that case the run at
// the start of the log anchors the empty conversation, with no local messages for the draft.
fn start(
    connection: &Connection,
    read_damaged: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
) -> Result<Option<StoredCheckpoint>, CheckpointReadError> {
    static FIRST: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT runs.run_id, runs.session_id, 0, runs.run_id, 1, 0, 0, event.occurred_at, NULL
           FROM runs JOIN session_events AS event ON event.run_id = runs.run_id
          WHERE runs.session_id = @session AND runs.parent_run_id IS NULL AND {}
          ORDER BY event.sequence LIMIT 1",
            readable_event_sql("event")
        )
    });
    if let Some(first) = list_checkpoints(connection, &read_damaged, session_id)?
        .into_iter()
        .find(|point| !point.checkpoint.is_bring_back())
    {
        return Ok(Some(first));
    }
    let first = connection
        .prepare_cached(&FIRST)?
        .query_row(
            named_params! {
                "@session": session_id.text().as_str(),
                "@read_bound": session_read_bound(read_damaged, &session_id, None),
            },
            stored_checkpoint_of,
        )
        .optional()?;
    Ok(first.map(|mut stored| {
        stored.checkpoint.boundary = CheckpointBoundary::Start;
        stored
    }))
}

/// The checkpoint of `session_id` that `target` names: the one before the message its cursor
/// places, or the snapshot it names. `None` when the session holds no such checkpoint. The undos
/// that superseded it are read from the log as far as `read_damaged_from_sequence` lets it read.
/// Fails with [`CheckpointReadError::CursorUnresolvable`] for a cursor that names no place in the
/// log, [`CheckpointReadError::Superseded`] for a checkpoint a later undo cut away, and as SQLite
/// does or when a stored column or rollback does not read.
pub fn read_checkpoint(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    target: &SessionRestoreTarget,
) -> Result<Option<StoredCheckpoint>, CheckpointReadError> {
    let session = session_id.text();
    let checkpoint = match target {
        SessionRestoreTarget::Message { anchor_cursor }
        | SessionRestoreTarget::AfterTurn { anchor_cursor } => {
            let Ok(sequence) = u64::try_from(decode_event_cursor(anchor_cursor)?) else {
                if matches!(target, SessionRestoreTarget::AfterTurn { .. }) {
                    return start(connection, read_damaged_from_sequence, session_id);
                }
                return Ok(None);
            };
            let sequence =
                SafeInt::<0>::new(sequence).expect("a decoded cursor's position is a safe integer");
            let cloud: bool = connection
                    .prepare_cached(&CLOUD_MESSAGE_SQL)?
                    .query_row(
                        named_params! {
                            "@sessionId": session.as_str(),
                            "@messageSequence": i64::from(sequence),
                            "@read_bound": session_read_bound(&read_damaged_from_sequence, &session_id, None),
                        },
                        |row| row.get(0),
                    )?;
            if cloud {
                lead_message_checkpoint_before(
                    connection,
                    &read_damaged_from_sequence,
                    session_id,
                    sequence,
                )?
                .map(|(stored, _)| stored)
            } else {
                connection
                    .prepare_cached(CHECKPOINT_BY_MESSAGE_SQL)?
                    .query_row(
                        named_params! {
                            "@sessionId": session.as_str(),
                            "@messageSequence": i64::from(sequence),
                        },
                        stored_checkpoint_of,
                    )
                    .optional()?
            }
        }
        SessionRestoreTarget::BringBack { snapshot_id }
            if !can_undo_bring_back(connection, session_id, snapshot_id, None)? =>
        {
            return Ok(None);
        }
        SessionRestoreTarget::Snapshot { snapshot_id }
        | SessionRestoreTarget::BringBack { snapshot_id } => {
            read_kept_checkpoint(connection, session_id, snapshot_id)?
        }
    };
    if let Some(stored) = &checkpoint {
        if stored.checkpoint.is_bring_back()
            != matches!(target, SessionRestoreTarget::BringBack { .. })
        {
            return Ok(None);
        }
        let turns = read_superseded_turns(
            connection,
            &read_damaged_from_sequence,
            &session_id,
            &stored.checkpoint.run_id,
        )?;
        if is_superseded(&turns, &stored.checkpoint) {
            return Err(CheckpointReadError::Superseded {
                checkpoint_id: stored.checkpoint.checkpoint_id.clone(),
            });
        }

        if matches!(target, SessionRestoreTarget::AfterTurn { .. }) {
            return after_turn(connection, read_damaged_from_sequence, &stored.checkpoint);
        }
    }
    Ok(checkpoint)
}

/// Later lead runs in execution order. Conversation and file restores take each one whole.
pub fn read_later_run_ids(
    reader: &Connection,
    session_id: SessionId,
    run_id: RunId,
) -> rusqlite::Result<Vec<RunId>> {
    reader
        .prepare_cached(&LATER_LEAD_RUNS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@run_id": run_id.text().as_str(),
            },
            |row| text_column(row, 0, |text| RunId::new(&text)),
        )?
        .collect()
}

/// The checkpoint `checkpoint_id` of `session_id` as its row holds it, whether or not a cut took
/// its point; `None` where no such row stands. Fails as SQLite does.
pub fn read_kept_checkpoint(
    connection: &Connection,
    session_id: SessionId,
    checkpoint_id: &SnapshotId,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(CHECKPOINT_BY_ID_SQL)?
        .query_row(
            named_params! {
                "@checkpointId": checkpoint_id.as_str(),
                "@sessionId": session_id.text().as_str(),
            },
            stored_checkpoint_of,
        )
        .optional()
}

/// `session_id`'s checkpoints, oldest prompt first, but those a later undo cut away, read from the
/// log as far as `read_damaged_from_sequence` lets it read. Fails with the rollbacks' read error,
/// which also carries this list's own: [`SupersededTurnsReadError::Database`] when SQLite refuses
/// the checkpoints' read or a run's rollbacks' read, or a stored column does not read, and
/// [`SupersededTurnsReadError::Rollback`] when a stored rollback does not.
pub fn list_checkpoints(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
) -> Result<Vec<StoredCheckpoint>, SupersededTurnsReadError> {
    let checkpoints = connection
        .prepare_cached(CHECKPOINTS_OF_SESSION_SQL)?
        .query_map(
            named_params! { "@sessionId": session_id.text().as_str() },
            stored_checkpoint_of,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    kept_of(
        connection,
        read_damaged_from_sequence,
        session_id,
        checkpoints,
    )
}

/// Visible checkpoints for a fork. A skipped message cannot supply the
/// provider cut, the preview count or a copied checkpoint.
pub(crate) fn fork_checkpoints(
    connection: &Connection,
    damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
) -> Result<Vec<StoredCheckpoint>, SupersededTurnsReadError> {
    let mut points = Vec::new();
    visit_fork_checkpoints::<SupersededTurnsReadError>(
        connection,
        damaged,
        session_id,
        |_| Ok(()),
        |stored| {
            points.push(stored);
            Ok(())
        },
    )?;
    Ok(points)
}

/// Read visible checkpoints in prompt order, allowing the caller to stop before
/// retaining each one. Charge the selection cache even for rows hidden by a
/// rollback. Propagate read, cancellation, budget and visitor errors immediately.
pub(crate) fn visit_fork_checkpoints<E: From<SupersededTurnsReadError>>(
    connection: &Connection,
    damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    mut charge: impl FnMut(usize) -> Result<(), E>,
    mut visit: impl FnMut(StoredCheckpoint) -> Result<(), E>,
) -> Result<(), E> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT * FROM ({CHECKPOINTS_OF_SESSION_SQL}) AS point
          WHERE EXISTS (SELECT 1 FROM session_events AS event
                         WHERE event.session_id = point.session_id
                           AND event.sequence = point.message_sequence AND {})
          ORDER BY point.message_sequence",
            readable_event_sql("event")
        )
    });
    let read_bound = session_read_bound(damaged, &session_id, None);
    let mut query = connection
        .prepare_cached(&SQL)
        .map_err(SupersededTurnsReadError::from)?;
    let mut rows = query
        .query(named_params! {
            "@sessionId": session_id.text().as_str(),
            "@read_bound": read_bound,
        })
        .map_err(SupersededTurnsReadError::from)?;
    let mut kept = kept_filter(connection, session_id, read_bound);
    loop {
        charge(0)?;
        let Some(row) = rows.next().map_err(SupersededTurnsReadError::from)? else {
            return Ok(());
        };
        let stored = stored_checkpoint_of(row).map_err(SupersededTurnsReadError::from)?;
        if kept(&stored.checkpoint, &mut charge)? {
            visit(stored)?;
        }
    }
}

/// The checkpoint the start of turn `turn_number` of `run_id` wrote in its own write, `None` when
/// the session holds none for it. A turn a steer still lands in stands whole in one epoch, so the
/// caller that reads it for a standing steer's turn needs no check that an undo cut it away.
/// Fails as SQLite does, or when a stored column does not read.
pub fn turn_start_checkpoint(
    connection: &Connection,
    session_id: SessionId,
    run_id: RunId,
    turn_number: SafeInt<1>,
) -> rusqlite::Result<Option<StoredCheckpoint>> {
    connection
        .prepare_cached(TURN_START_CHECKPOINT_SQL)?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@runId": run_id.text().as_str(),
                "@turnNumber": i64::from(turn_number),
            },
            stored_checkpoint_of,
        )
        .optional()
}

/// The first checkpoint of `run_id`'s newest turn, the one its opening or start wrote, `None` where
/// the run holds none, that turn ended completed or before the run's newest refusal as too long
/// for the context window, or a later undo cut it away, read from the log as
/// far as `read_damaged_from_sequence` lets it read. Fails as [`list_checkpoints`] does.
pub fn last_turn_checkpoint(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<StoredCheckpoint>, SupersededTurnsReadError> {
    let checkpoint = connection
        .prepare_cached(&LAST_TURN_CHECKPOINT_SQL)?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@runId": run_id.text().as_str(),
            },
            stored_checkpoint_of,
        )
        .optional()?;
    Ok(kept_of(
        connection,
        read_damaged_from_sequence,
        session_id,
        checkpoint.into_iter().collect(),
    )?
    .pop())
}

/// The turns of `run_id` whose start reopened the prompt the queue item `opening_id` sent, as a
/// retry turn's start does, oldest first. Fails as SQLite does, or when a stored turn number does
/// not read.
pub fn reopening_turn_numbers(
    connection: &Connection,
    session_id: SessionId,
    run_id: RunId,
    opening_id: QueueItemId,
) -> rusqlite::Result<Vec<SafeInt<1>>> {
    connection
        .prepare_cached(REOPENING_TURNS_SQL)?
        .query_map(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@runId": run_id.text().as_str(),
                "@openingId": opening_id.to_string(),
            },
            |row| safe_int_column(row, 0),
        )?
        .collect()
}

/// The checkpoint before the prompt the queue item `queue_item_id` sent in `session_id`, `None`
/// where it sent none, no checkpoint holds it, or a later undo cut it away, read from the log as
/// far as `read_damaged_from_sequence` lets it read. Fails as [`list_checkpoints`] does.
pub fn sent_message_checkpoint(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    queue_item_id: QueueItemId,
) -> Result<Option<StoredCheckpoint>, SupersededTurnsReadError> {
    let checkpoint = connection
        .prepare_cached(&SENT_MESSAGE_CHECKPOINT_SQL)?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@correlationId": queue_item_id.to_string(),
            },
            stored_checkpoint_of,
        )
        .optional()?;
    Ok(kept_of(
        connection,
        read_damaged_from_sequence,
        session_id,
        checkpoint.into_iter().collect(),
    )?
    .pop())
}

/// The newest checkpoint of a lead run before `before_sequence` in `session_id` that stands at a prompt sent
/// through the queue, with its queue item, past those a later undo cut away and the starts of
/// turns no new prompt opened; `None` where none stands before it. One read however many
/// checkpoints earlier undos cut away, the rollbacks read as far as `read_damaged_from_sequence`
/// lets the log read. Fails as SQLite does, or when a stored column does not read.
pub fn lead_message_checkpoint_before(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    before_sequence: SafeInt<0>,
) -> rusqlite::Result<Option<(StoredCheckpoint, QueueItemId)>> {
    Ok(fork_checkpoint_before(
        connection,
        session_id,
        before_sequence,
        session_read_bound(read_damaged_from_sequence, &session_id, None),
        None,
    )?
    .and_then(|(stored, item)| item.map(|item| (stored, item))))
}

/// The lead's last local prompt, or the exact visible point for a reply.
pub(crate) fn fork_checkpoint_before(
    connection: &Connection,
    session_id: SessionId,
    before_sequence: SafeInt<0>,
    bound: i64,
    reply: Option<&SnapshotId>,
) -> rusqlite::Result<Option<(StoredCheckpoint, Option<QueueItemId>)>> {
    connection
        .prepare_cached(&LEAD_MESSAGE_BEFORE_SQL)?
        .query_row(
            named_params! {
                "@sessionId": session_id.text().as_str(),
                "@messageSequence": i64::from(before_sequence),
                "@read_bound": bound,
                "@reply": reply.map(SnapshotId::as_str),
            },
            |row| {
                Ok((
                    stored_checkpoint_of(row)?,
                    optional_text_column(row, 9, |text| QueueItemId::new(&text))?,
                ))
            },
        )
        .optional()
}

/// Require the same visible checkpoint at publication, even after an
/// undo or the acceptance of a waiting message.
pub(crate) fn fork_checkpoint_guard(
    pressed: &Checkpoint,
    before: SafeInt<0>,
    bound: i64,
    reply: bool,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM ({}) WHERE checkpoint_id = @checkpoint",
            *LEAD_MESSAGE_BEFORE_SQL
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", pressed.session_id.text().as_str()),
            ("@messageSequence".into(), i64::from(before).into()),
            ("@read_bound".into(), bound.into()),
            text_binding("@checkpoint", pressed.checkpoint_id.as_str()),
            nullable_text_binding("@reply", reply.then_some(pressed.checkpoint_id.as_str())),
        ]),
        expected_row_count: Some(1),
    }
}

/// The checkpoints an undo to `reach` in `session_id` takes, oldest prompt first, but those a
/// later undo cut away: those of `reach`'s run from its run position on, whenever their prompts
/// were sent, and those of the later lead runs `later_run_ids`, each whole, as the rollback and
/// [`versions_after`](super::versions_after) take them; one read of the rows, then one of each
/// listed run's rollbacks. Fails as [`list_checkpoints`] does.
pub fn checkpoints_reached_from(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    reach: &Checkpoint,
    later_run_ids: &[RunId],
) -> Result<Vec<StoredCheckpoint>, SupersededTurnsReadError> {
    if reach.is_helper() {
        return Ok(Vec::new());
    }
    let bindings = ReachedBindings::new(session_id, reach, later_run_ids);
    let checkpoints = connection
        .prepare_cached(CHECKPOINTS_REACHED_FROM_SQL)?
        .query_map(bindings.params().as_slice(), stored_checkpoint_of)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    kept_of(
        connection,
        read_damaged_from_sequence,
        session_id,
        checkpoints,
    )
}

// The checkpoints among `checkpoints` no later undo cut away, in their order, each run's
// rollbacks read once.
fn kept_of(
    connection: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: SessionId,
    checkpoints: Vec<StoredCheckpoint>,
) -> Result<Vec<StoredCheckpoint>, SupersededTurnsReadError> {
    let read_bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    let mut visible = kept_filter(connection, session_id, read_bound);
    let mut charge = |_| Ok::<_, SupersededTurnsReadError>(());
    let mut kept = Vec::with_capacity(checkpoints.len());
    for stored in checkpoints {
        if visible(&stored.checkpoint, &mut charge)? {
            kept.push(stored);
        }
    }
    Ok(kept)
}

fn kept_filter<E, Charge>(
    connection: &Connection,
    session_id: SessionId,
    read_bound: i64,
) -> impl FnMut(&Checkpoint, &mut Charge) -> Result<bool, E>
where
    E: From<SupersededTurnsReadError>,
    Charge: FnMut(usize) -> Result<(), E>,
{
    let mut turns_by_run: HashMap<RunId, SupersededTurns> = HashMap::new();
    move |checkpoint, charge| {
        let run_id = checkpoint.run_id;
        let turns = match turns_by_run.entry(run_id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                charge(size_of::<(RunId, SupersededTurns)>())?;
                let (turns, _) =
                    read_run_rollbacks(connection, &session_id, &run_id, read_bound, charge)?;
                entry.insert(turns)
            }
        };
        Ok(!is_superseded(turns, checkpoint))
    }
}

// Whether a rollback of the checkpoint's run cut its turn away.
fn is_superseded(turns: &SupersededTurns, checkpoint: &Checkpoint) -> bool {
    transcript_run_stamp_at(turns, checkpoint.turn)
        .superseded
        .is_some()
}
