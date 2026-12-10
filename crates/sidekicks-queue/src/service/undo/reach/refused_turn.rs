//! A run's newest turn its provider refused as too long for the context window, read from that
//! turn's own start: the person's messages it took, which go back to them, and the reach a cut of
//! the whole turn goes back to before.

use rusqlite::Connection;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{SessionRestoreScope, SessionRestoreTarget};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::checkpoints::store::kept::{last_turn_checkpoint, sent_message_checkpoint};
use sidekicks_session::queue_store::QueueItemRecord;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;

use super::cut_messages::{ReachedRow, read_cut_messages, read_reached_rows};
use super::{
    PressedGroup, ReachRead, UndoReach, cut_error_of, read_later_run_ids, read_provider_turn_id,
    read_reach, read_run_driver,
};
use crate::service::undo::ConversationCutError;

/// A turn its provider refused as too long for the context window, as [`read_refused_turn`] reads
/// it.
pub(crate) struct RefusedTurnReach {
    /// The checkpoint the turn's opening or start wrote.
    pub(crate) checkpoint: Checkpoint,
    /// The queue items of the person's messages the turn took, in prompt order, whatever each
    /// reads now.
    pub(crate) messages: Vec<QueueItemRecord>,
}

/// The newest turn of `run_id`, which its provider refused as too long for the context window:
/// the checkpoint its opening or start wrote, which the run's rollback goes back to before, and the
/// queue items of the person's messages it took, its opening, the messages its start carried and
/// its steers, in prompt order; `None` where the run holds no checkpoint of that turn. Fails with
/// `MessageNotQueued` for a message no queue item holds, or a read's failure.
pub(crate) fn read_refused_turn(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    run_id: RunId,
) -> Result<Option<RefusedTurnReach>, ConversationCutError> {
    let Some(start) =
        last_turn_checkpoint(reader, read_damaged, session_id, run_id).map_err(cut_error_of)?
    else {
        return Ok(None);
    };
    let messages = read_reached_rows(reader, read_damaged, session_id, &start.checkpoint, &[])?
        .into_iter()
        .filter_map(|(_, row)| match row {
            ReachedRow::Item(item) => Some(*item),
            ReachedRow::TurnStart => None,
        })
        .filter(|item| item.child_handle.is_none() && item.body.as_message().is_some())
        .collect();
    Ok(Some(RefusedTurnReach {
        checkpoint: start.checkpoint,
        messages,
    }))
}

/// The reach a cut of `run_id`'s newest turn, refused as too long for the context window, goes
/// back to before, read as an undo's reach is, with the conversation in scope. A turn a queue item
/// opened, a review's and a plan message's included, is cut before that item, from the turn's
/// start or the prompt it reopened, as a retry turn does. A turn no queue item opened is read as
/// an undo to the first queue item it took reads, so that item's landing says whether the
/// provider's cut takes the turn's opening too. `None` where the run holds no start of that turn,
/// or the turn took no queue item to name to the provider. Fails with `MessageNotQueued` for a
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
        let Some(sent) = first
            .map(|first| sent_message_checkpoint(reader, read_damaged, session_id, first))
            .transpose()
            .map_err(cut_error_of)?
            .flatten()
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
    let later_run_ids = read_later_run_ids(reader, session_id, run_id)?;
    let driver = read_run_driver(reader, providers, run_id)?;
    let message_turn_id = read_provider_turn_id(reader, read_damaged, session_id, &checkpoint)?;
    let pressed_group = PressedGroup {
        pressed: checkpoint.clone(),
        pressed_message_id: opening_id,
        group: None,
        turn_opening_id: Some(opening_id),
    };
    let read = read_cut_messages(
        reader,
        read_damaged,
        session_id,
        &checkpoint,
        &later_run_ids,
        &pressed_group,
        true,
    )?;
    Ok(Some(ReachRead {
        reach: UndoReach {
            checkpoint,
            message_id: opening_id,
            pressed_message_id: opening_id,
            opening: read.opening,
            cut_messages: read.cut_messages,
        },
        later_run_ids,
        driver: Some(driver),
        message_turn_id,
        message_turn_opener_id: None,
        pressed_group,
    }))
}
