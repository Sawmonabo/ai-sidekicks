//! A run's newest turn its provider refused as too long for the context window, read from that
//! turn's own start: the person's messages it took, which go back to them, and the reach a cut of
//! the whole turn goes back to before, named to the provider by a queue item of the turn or, for a
//! turn that took none, by the provider's own id of it that its refusal carries.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{SessionRestoreScope, SessionRestoreTarget};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::kept::{last_turn_checkpoint, sent_message_checkpoint};
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};

use super::cut_messages::{ReachedRow, read_cut_messages, read_reached_rows};
use super::{
    AskedMessage, PressedGroup, ReachRead, UndoReach, cut_error_of, read_later_run_ids,
    read_provider_message_id, read_provider_turn_id, read_reach, read_run_driver,
};
use crate::error::QueueError;
use crate::service::undo::ConversationCutError;

// The provider's own id the newest refusal of `@run_id` as too long for the context window
// carries.
static CUT_TARGET_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(refused.payload, '$.cutTargetId')
  FROM session_events AS refused
  WHERE refused.session_id = @session_id AND refused.run_id = @run_id AND refused.type = '{}'
    AND {}
  ORDER BY refused.sequence DESC
  LIMIT 1",
        SessionEventType::AgentRunContextWindowExceeded.as_str(),
        readable_event_sql("refused"),
    )
});

/// The held or failed turn and the person's input to it.
pub(crate) struct LeadTurn {
    /// The checkpoint the turn's opening or start wrote.
    pub(crate) checkpoint: Checkpoint,
    /// The queue items of the person's messages the turn took, in prompt order, whatever each
    /// reads now.
    pub(crate) messages: Vec<QueueItemRecord>,
}

/// The newest unfinished or failed turn of `run_id`:
/// the checkpoint its opening or start wrote, which the run's rollback goes back to before, and the
/// queue items of the person's messages it took, its opening, the messages its start carried and
/// its steers, in prompt order; `None` where the run holds no checkpoint of that turn. Fails with
/// `MessageNotQueued` for a message no queue item holds, or a read's failure.
pub(crate) fn read_lead_turn(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<LeadTurn>, ConversationCutError> {
    let Some(start) =
        last_turn_checkpoint(reader, read_damaged, session_id, run_id).map_err(cut_error_of)?
    else {
        return Ok(None);
    };
    let mut messages: Vec<_> =
        read_reached_rows(reader, read_damaged, session_id, &start.checkpoint, &[])?
            .into_iter()
            .filter_map(|(_, row)| match row {
                ReachedRow::Item(item) => Some(*item),
                ReachedRow::TurnStart => None,
            })
            .filter(|item| item.child_handle.is_none() && item.person_message().is_some())
            .collect();
    // A fork retry reopens its prompt without a second user.message.sent row.
    if let Some(opening) = start.turn_opening_id
        && !messages.iter().any(|item| item.id == opening)
    {
        let item = QueueItemReader::new(reader)
            .get(&opening)
            .map_err(QueueError::from)?
            .ok_or(ConversationCutError::MessageNotQueued)?;
        if item.target_run_id != Some(run_id) || item.session_id != session_id {
            return Err(ConversationCutError::Damaged);
        }
        if item.child_handle.is_none() && item.person_message().is_some() {
            messages.insert(0, item);
        }
    }
    Ok(Some(LeadTurn {
        checkpoint: start.checkpoint,
        messages,
    }))
}

/// The reach a cut of `run_id`'s newest turn, refused as too long for the context window, goes
/// back to before, read as an undo's reach is, with the conversation in scope. A turn a queue item
/// opened, a review's and a plan message's included, is cut before that item, from the turn's
/// start or the prompt it reopened, as a retry turn does. A turn no queue item opened is read as
/// an undo to the first queue item it took reads, so that item's landing says whether the
/// provider's cut takes the turn's opening too; one that took none is cut from its start before
/// the provider's own id of it that its refusal carries. `None` where the run holds no start of
/// that turn, or the turn names nothing to the provider. Fails with `MessageNotQueued` for a
/// message no queue item holds, or a read's failure.
pub(crate) fn read_refused_turn_cut(
    reader: &Connection,
    providers: &ProviderRegistry,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<ReachRead>, ConversationCutError> {
    let Some(start) =
        last_turn_checkpoint(reader, read_damaged, session_id, run_id).map_err(cut_error_of)?
    else {
        return Ok(None);
    };
    let Some(opening_id) = start.turn_opening_id else {
        let first = read_reached_rows(reader, read_damaged, session_id, &start.checkpoint, &[])?
            .into_iter()
            .find_map(|(cut, row)| match row {
                ReachedRow::Item(item) if cut.run_id == run_id => Some(item.id),
                ReachedRow::Item(_) | ReachedRow::TurnStart => None,
            });
        let Some(first) = first else {
            let Some(cut_target_id) = read_cut_target_id(reader, read_damaged, session_id, run_id)?
            else {
                return Ok(None);
            };
            let pressed_group = PressedGroup {
                pressed: start.checkpoint.clone(),
                pressed_message_id: None,
                group: None,
                turn_opening_id: None,
            };
            return read_turn_reach(
                reader,
                providers,
                read_damaged,
                session_id,
                start.checkpoint,
                pressed_group,
                cut_target_id,
            )
            .map(Some);
        };
        let Some(sent) = sent_message_checkpoint(reader, read_damaged, session_id, first)
            .map_err(cut_error_of)?
        else {
            return Ok(None);
        };
        let target = SessionRestoreTarget::Snapshot {
            snapshot_id: sent.checkpoint.checkpoint_id,
        };
        return read_reach(
            reader,
            providers,
            read_damaged,
            session_id,
            &target,
            SessionRestoreScope::Conversation,
        )
        .map(Some);
    };
    // A start naming a prompt an earlier turn of the run already sent gives way to that prompt's
    // own checkpoint, as an undo to the turn's opening does; a review sent no prompt of its own.
    let checkpoint = sent_message_checkpoint(reader, read_damaged, session_id, opening_id)
        .map_err(cut_error_of)?
        .filter(|sent| sent.checkpoint.run_id == run_id)
        .map_or_else(|| start.checkpoint.clone(), |sent| sent.checkpoint);
    let pressed_group = PressedGroup {
        pressed: checkpoint.clone(),
        pressed_message_id: Some(opening_id),
        group: None,
        turn_opening_id: Some(opening_id),
    };
    read_turn_reach(
        reader,
        providers,
        read_damaged,
        session_id,
        checkpoint,
        pressed_group,
        read_provider_message_id(reader, opening_id)
            .map_err(QueueError::from)?
            .to_string(),
    )
    .map(Some)
}

// The reach a cut of a whole refused turn goes back to before `checkpoint`, the provider asked to
// cut before `message_id`, the id it holds the turn's first message under, with every later lead
// run taken whole.
fn read_turn_reach(
    reader: &Connection,
    providers: &ProviderRegistry,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    checkpoint: Checkpoint,
    pressed_group: PressedGroup,
    message_id: String,
) -> Result<ReachRead, ConversationCutError> {
    let run_id = checkpoint.run_id;
    let later_run_ids = read_later_run_ids(reader, session_id, run_id).map_err(QueueError::from)?;
    let driver = read_run_driver(reader, providers, run_id)?;
    let read = read_cut_messages(
        reader,
        read_damaged,
        session_id,
        &checkpoint,
        &later_run_ids,
        &pressed_group,
    )?;
    let cut_target = AskedMessage {
        boundary: super::RewindBoundary::BeforeMessage,
        message_id,
        turn_id: read_provider_turn_id(reader, read_damaged, session_id, &checkpoint)
            .map_err(QueueError::from)?,
        turn_opener_id: None,
    };
    Ok(ReachRead {
        reach: UndoReach {
            checkpoint,
            pressed_message_id: pressed_group.pressed_message_id,
            opening: read.opening,
            cut_messages: read.cut_messages,
        },
        later_run_ids,
        provider: Some((driver, cut_target)),
        pressed_group,
    })
}

// The provider's own id its newest refusal of `run_id` as too long for the context window carries,
// which a cut of a turn that took no queued item goes back to before; `None` where it named none.
fn read_cut_target_id(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<String>, ConversationCutError> {
    Ok(reader
        .prepare_cached(&CUT_TARGET_SQL)
        .and_then(|mut statement| {
            statement
                .query_row(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@run_id": run_id.text().as_str(),
                        "@read_bound": session_read_bound(read_damaged, &session_id, None),
                    },
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
        })
        .map_err(QueueError::from)?
        .flatten())
}
