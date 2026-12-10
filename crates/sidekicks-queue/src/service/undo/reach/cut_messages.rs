//! The rows a reach takes, read from the daemon's own queue items in prompt order, and of them the
//! person's messages an undo takes back, with what opened the turn it goes back to the start of.

use std::collections::HashSet;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::kept::{
    checkpoints_reached_from, reopening_turn_numbers, turn_start_checkpoint,
};
use sidekicks_session::queue_store::{
    QueueItemBody, QueueItemReader, QueueItemRecord, RecordedQueueItemState,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};

use super::{
    CheckpointEvent, CutMessage, GroupStart, PressedGroup, QueuedOpeningKind, TurnOpening,
    cut_error_of, read_checkpoint_events,
};
use crate::error::QueueError;
use crate::service::undo::ConversationCutError;

// The queue items of the messages that landed in turn `@turn_number` of `@run_id` naming the group
// start of kind `@kind` at the queue item `@group_message_id` (empty for the turn's opening).
static GROUP_MEMBERS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(steer.payload, '$.messageId')
  FROM session_events AS steer
  WHERE steer.session_id = @session_id AND steer.run_id = @run_id AND steer.type = '{}'
    AND {}
    AND json_extract(steer.payload, '$.turnNumber') = @turn_number
    AND json_extract(steer.payload, '$.cutGroupStart.kind') = @kind
    AND ifnull(json_extract(steer.payload, '$.cutGroupStart.messageId'), '') = @group_message_id",
        SessionEventType::AgentTurnSteered.as_str(),
        readable_event_sql("steer"),
    )
});

/// What stands at a checkpoint a reach takes.
pub(crate) enum ReachedRow {
    /// The start of a turn no new message of the person's opened.
    TurnStart,
    /// The queue item of the message sent there, boxed, since it is most of the row's size.
    Item(Box<QueueItemRecord>),
}

/// What the read of an undo's messages found.
pub(in crate::service::undo) struct CutMessagesRead {
    /// What opened the turn the reach goes back to the start of, where it does.
    pub(super) opening: Option<TurnOpening>,
    /// Whether that opening is a message whose own row the reach stands at.
    pub(super) is_opened_by_its_row: bool,
    /// The person's messages the undo takes back, in send order.
    pub(in crate::service::undo) cut_messages: Vec<CutMessage>,
}

/// The person's messages an undo to `checkpoint` takes back, from `checkpoint`'s run position on
/// and the whole of each of `later_run_ids`, read from the daemon's own queue items, with what
/// opened the turn the undo goes back to the start of, as `pressed_group` names them: read with
/// the reach, and again under the cut's hold, so a member of the pressed message's group that
/// landed since goes with the group's words. `has_conversation` says the conversation is in
/// scope. Fails with `MessageNotQueued` for a message no queue item holds, or a read's failure.
pub(in crate::service::undo) fn read_cut_messages(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    checkpoint: &Checkpoint,
    later_run_ids: &[RunId],
    pressed_group: &PressedGroup,
    has_conversation: bool,
) -> Result<CutMessagesRead, ConversationCutError> {
    let PressedGroup {
        pressed,
        pressed_message_id,
        group,
        turn_opening_id,
    } = pressed_group;
    let pressed_message_id = *pressed_message_id;
    let run_id = pressed.run_id;
    let group_members = |turn_number: SafeInt<1>, start: &GroupStart| {
        let (kind, group_message_id) = start.stored();
        reader
            .prepare_cached(&GROUP_MEMBERS_SQL)
            .and_then(|mut statement| {
                statement
                    .query_map(
                        named_params! {
                            "@session_id": session_id.text().as_str(),
                            "@run_id": run_id.text().as_str(),
                            "@turn_number": i64::from(turn_number),
                            "@kind": kind,
                            "@group_message_id": group_message_id,
                            "@read_bound": session_read_bound(read_damaged, &session_id, None),
                        },
                        |row| text_column(row, 0, |text| QueueItemId::new(&text)),
                    )?
                    .collect::<rusqlite::Result<HashSet<_>>>()
            })
            .map_err(QueueError::from)
    };
    // The other members of the pressed message's group, which the resend carries with it: those
    // of the group its landing names where the undo goes back before it, else, with the
    // conversation in scope, those that name the pressed message as their group's first, or,
    // where it opened its turn, those that name that turn's opening, with those that name the
    // opening of each later turn that reopened it, as a retry turn does. With no message pressed,
    // nothing goes with one.
    let grouped: HashSet<QueueItemId> = match (group, pressed_message_id) {
        (Some((turn_number, start)), _) if checkpoint.checkpoint_id != pressed.checkpoint_id => {
            group_members(*turn_number, start)?
        }
        (None, Some(pressed_message_id)) if has_conversation => {
            let led = group_members(
                pressed.turn_number,
                &GroupStart::Message(pressed_message_id),
            )?;
            let opens_turn = led.is_empty()
                && turn_start_checkpoint(reader, session_id, run_id, pressed.turn_number)
                    .map_err(QueueError::from)?
                    .is_some_and(|start| start.checkpoint.checkpoint_id == pressed.checkpoint_id);
            let mut grouped = if opens_turn {
                group_members(pressed.turn_number, &GroupStart::TurnOpening)?
            } else {
                led
            };
            for turn_number in
                reopening_turn_numbers(reader, session_id, run_id, pressed_message_id)
                    .map_err(QueueError::from)?
            {
                grouped.extend(group_members(turn_number, &GroupStart::TurnOpening)?);
            }
            grouped
        }
        (Some(_) | None, _) => HashSet::new(),
    };
    let is_turn_reach = checkpoint.checkpoint_id != pressed.checkpoint_id;
    let is_resent = |cut: &Checkpoint, queue_item_id: QueueItemId| {
        if is_turn_reach || !grouped.is_empty() {
            cut.checkpoint_id == checkpoint.checkpoint_id
                || (cut.run_id == run_id && grouped.contains(&queue_item_id))
        } else {
            cut.checkpoint_id == pressed.checkpoint_id
        }
    };
    let items = QueueItemReader::new(reader);
    let mut opening = None;
    let mut is_opened_by_its_row = false;
    let mut cut_messages = Vec::new();
    // The pressed message's run is read by run position, as its rollback cuts it, so a message
    // sent before the reach's that landed after it comes back too, and one sent after it that
    // landed in a turn before it, as a priority steer into the turn before, stays in the
    // conversation the cut leaves and out of the draft.
    let rows = read_reached_rows(reader, read_damaged, session_id, checkpoint, later_run_ids)?;
    for (cut, row) in rows {
        let is_reach = is_turn_reach && cut.checkpoint_id == checkpoint.checkpoint_id;
        let item = match row {
            ReachedRow::Item(item) => *item,
            ReachedRow::TurnStart => {
                if is_reach {
                    opening = match *turn_opening_id {
                        Some(queue_item_id) => QueuedOpeningKind::of(
                            &items
                                .get(&queue_item_id)
                                .map_err(QueueError::from)?
                                .ok_or(ConversationCutError::MessageNotQueued)?
                                .body,
                        )
                        .map(|kind| TurnOpening::Queued {
                            queue_item_id,
                            kind,
                        }),
                        None => Some(TurnOpening::Unqueued),
                    };
                }
                continue;
            }
        };
        let queue_item_id = item.id;
        let body = item.body;
        if is_reach && let Some(kind) = QueuedOpeningKind::of(&body) {
            is_opened_by_its_row = true;
            opening = Some(TurnOpening::Queued {
                queue_item_id,
                kind,
            });
        }
        // A review or a plan's message is the daemon's, not the person's words, and a message the
        // provider refused went back to the person already.
        if let QueueItemBody::Message(body) = body
            && !matches!(item.state, RecordedQueueItemState::HandedBack { .. })
        {
            cut_messages.push(CutMessage {
                queue_item_id,
                body,
                is_resent: is_resent(&cut, queue_item_id),
            });
        }
    }
    Ok(CutMessagesRead {
        opening,
        is_opened_by_its_row,
        cut_messages,
    })
}

/// Each checkpoint a reach from `checkpoint` takes, from its run position on and through the whole
/// of each of `later_run_ids`, in prompt order but those a later undo cut away, with what stands
/// at it. Fails with `MessageNotQueued` for a message no queue item holds, or a read's failure.
pub(crate) fn read_reached_rows(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    checkpoint: &Checkpoint,
    later_run_ids: &[RunId],
) -> Result<Vec<(Checkpoint, ReachedRow)>, ConversationCutError> {
    let reached =
        checkpoints_reached_from(reader, read_damaged, session_id, checkpoint, later_run_ids)
            .map_err(cut_error_of)?;
    let at_sequence = read_checkpoint_events(
        reader,
        read_damaged,
        session_id,
        &reached
            .iter()
            .map(|stored| &stored.checkpoint)
            .collect::<Vec<_>>(),
    )?;
    let items = QueueItemReader::new(reader);
    let mut rows = Vec::with_capacity(reached.len());
    for stored in reached {
        let row = match at_sequence.get(&i64::from(stored.checkpoint.message_sequence)) {
            Some(CheckpointEvent::Sent(Some(queue_item_id))) => ReachedRow::Item(Box::new(
                items
                    .get(queue_item_id)
                    .map_err(QueueError::from)?
                    .ok_or(ConversationCutError::MessageNotQueued)?,
            )),
            Some(CheckpointEvent::TurnStart) => ReachedRow::TurnStart,
            Some(CheckpointEvent::Sent(None)) | None => {
                return Err(ConversationCutError::MessageNotQueued);
            }
        };
        rows.push((stored.checkpoint, row));
    }
    Ok(rows)
}
