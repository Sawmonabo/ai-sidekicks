//! What an undo to one of the person's messages reaches: the checkpoint it goes back to, which is
//! the pressed message's own, or, with the conversation in scope for a message whose landing names
//! the group the provider's cut takes it with, the group's first: the first message's own
//! checkpoint, or the one the start of the turn wrote where the group begins at the turn's
//! opening; what stands there; and the person's messages it takes back, read from the daemon's own
//! queue items in send order. A run's newest turn its provider refused as too long for the context
//! window is read the same way, from that turn's own start.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::artifacts::attachment_reference::AttachmentReferenceList;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, PlanMessageKind, QueueItemId};
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreResend, SessionRestoreScope, SessionRestoreTarget,
};
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::rewind::{RewindBoundary, RewindConversationParams};
use sidekicks_session::checkpoints::store::kept::{
    CheckpointReadError, lead_message_checkpoint_before, read_checkpoint, read_later_run_ids,
    read_provider_message_id, read_provider_turn_id, sent_message_checkpoint,
    turn_start_checkpoint,
};
use sidekicks_session::checkpoints::store::{Checkpoint, CheckpointBoundary, StoredCheckpoint};
use sidekicks_session::driver_resolution::resolve_live_run_driver;
use sidekicks_session::queue_store::{QueueItemBody, QueueMessageBody};
use sidekicks_session::run::read::read_run_provider;
use sidekicks_session::run::superseded::SupersededTurnsReadError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{safe_int_column, text_column};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventReads, readable_event_sql, session_read_bound,
};
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};
use tokio::sync::watch;

use self::cut_messages::read_cut_messages;
use super::ConversationCutError;
use crate::error::QueueError;
use crate::service::RunQueue;

pub(super) mod cut_messages;
pub(crate) mod refused_turn;

// The number of the turn of `@run_id` the message `@message_id` last steered into, with where the
// group the provider's cut takes it with begins, as that landing named it: its kind and, for a
// message, that message's queue item; none when it steered no turn.
static STEERED_TURN_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(steer.payload, '$.turnNumber'),
    json_extract(steer.payload, '$.cutGroupStart.kind'),
    json_extract(steer.payload, '$.cutGroupStart.messageId')
  FROM session_events AS steer
  WHERE steer.session_id = @session_id AND steer.run_id = @run_id AND steer.type = '{}'
    AND {}
    AND json_extract(steer.payload, '$.messageId') = @message_id
  ORDER BY steer.sequence DESC
  LIMIT 1",
        SessionEventType::AgentTurnSteered.as_str(),
        readable_event_sql("steer"),
    )
});

// Where the group the pressed message's landing named begins, in the turn it landed in.
#[derive(Clone, Copy)]
enum GroupStart {
    // At whatever opened that turn.
    TurnOpening,
    // At this queue item's message.
    Message(QueueItemId),
}

/// What an undo to one of the person's messages goes back to, read before anything is stopped:
/// the preview and the conversation cut read it alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoReach {
    /// The checkpoint the undo goes back to, conversation and files together: the pressed
    /// message's own, or, with the conversation in scope for a message that landed in a group the
    /// provider's cut takes whole, the group's first message's own, or, for a group that begins
    /// at its turn's opening, the one the start of that turn wrote, or, for a turn that reopened a
    /// prompt an earlier turn sent, as a retry turn does, that prompt's own.
    pub checkpoint: Checkpoint,
    /// The queue item of the message the person pressed; `None` for a cut no press asked, the
    /// retried cut of a turn too long for the context window that took no queued item.
    pub pressed_message_id: Option<QueueItemId>,
    /// What opened the turn the undo goes back to the start of, which the ask names; `None` where
    /// the undo goes back to the pressed message itself.
    pub opening: Option<TurnOpening>,
    /// Each of the person's messages the undo takes back, in send order: those that landed in
    /// `checkpoint`'s run from its run position on, whenever sent, as the rollback cuts them, and
    /// every message taken by later runs. Only the pressed message and its group return to the
    /// draft. Reviews and plan messages never count toward the fold.
    pub cut_messages: Vec<CutMessage>,
}

/// What opened the turn an undo to a steer goes back to the start of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOpening {
    /// A queue item opened it: a message of its own, one an earlier turn already sent, as a
    /// retry turn carries, or a review.
    Queued {
        /// The queue item.
        queue_item_id: QueueItemId,
        /// What it carried, which its transcript row shows.
        kind: QueuedOpeningKind,
    },
    /// No queue item opened it: the provider began it itself, as when it answers a question.
    Unqueued,
}

/// What the queue item that opened a turn carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedOpeningKind {
    /// The person's message, with its words, blank on a message of files alone.
    Message(MessageText),
    /// The provider's review of `target`, which the person runs again from its own control.
    Review(SessionReviewTarget),
    /// A plan opening, identified by its public label in the preview.
    PlanMessage(PlanMessageKind),
}

/// One of the person's messages an undo takes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutMessage {
    /// Its queue item.
    pub queue_item_id: QueueItemId,
    /// What it carried, as its queue item holds it.
    pub body: QueueMessageBody,
    /// Whether a resend of an edit of the pressed message carries it: the pressed message, and,
    /// where the pressed message rode a group the provider's cut takes whole, the first of it or
    /// not, the person's message at `checkpoint` and every other member of that group.
    pub is_resent: bool,
}

/// An undo's reach with what the provider's read and the cut take beside it, read once.
pub struct ReachRead {
    /// The reach.
    pub reach: UndoReach,
    /// The session's lead runs after the reach's run, oldest first; the cut takes each whole.
    pub(super) later_run_ids: Vec<RunId>,
    // File-only reaches need neither a provider nor a queue item.
    provider: Option<(Arc<dyn ProviderDriver>, AskedMessage)>,
    /// The pressed message and its group, which the cut reads the reach's messages from again
    /// under the hold.
    pub(super) pressed_group: PressedGroup,
}

impl ReachRead {
    /// The driver and its cut target for a reach that includes the conversation.
    pub(super) fn provider(&self) -> &(Arc<dyn ProviderDriver>, AskedMessage) {
        self.provider
            .as_ref()
            .expect("the conversation's reach has a driver and a target")
    }
}

/// The pressed message and the group the provider's cut takes it with, which the reach's
/// messages are read from.
#[derive(Clone)]
pub(super) struct PressedGroup {
    // The pressed message's checkpoint.
    pressed: Checkpoint,
    // Its queue item; `None` where no message of the person's was pressed.
    pressed_message_id: Option<QueueItemId>,
    // The turn its landing named a group in, and where that group begins.
    group: Option<(SafeInt<1>, GroupStart)>,
    // The queue item that opened the turn the reach goes back to the start of, where one did.
    turn_opening_id: Option<QueueItemId>,
}

/// One of the person's messages the provider's read or cut is asked about.
pub(super) struct AskedMessage {
    /// The side of the message the provider should keep.
    pub(super) boundary: RewindBoundary,
    /// The id the provider holds it under: its queue item's, or the provider's own for a refused
    /// turn that took no queued item.
    pub(super) message_id: String,
    /// The provider's id of the turn it opened or steered, where its start recorded one.
    pub(super) turn_id: Option<ProviderTurnId>,
    /// The queue item that opened the turn it rode in, where it is another.
    pub(super) turn_opener_id: Option<QueueItemId>,
}

// What the log holds at a checkpoint's sequence.
enum CheckpointEvent {
    // A message sent only to the cloud never entered the lead's conversation.
    Cloud,
    // One of the person's messages, with its queue item where it was sent through the queue.
    Sent(Option<QueueItemId>),
    // The start of a turn no new message of the person's opened.
    TurnStart,
}

// What a reach goes back to and the person's messages it takes, read from the pressed message.
struct ReachMessages {
    // The checkpoint the reach goes back to.
    checkpoint: Checkpoint,
    // The pressed message's queue item.
    pressed_message_id: QueueItemId,
    // The person's messages it takes, in send order.
    cut_messages: Vec<CutMessage>,
    // What opened the turn the reach goes back to the start of, where it does.
    opening: Option<TurnOpening>,
    // Whether that opening is a message whose own row the reach stands at.
    is_opened_by_its_row: bool,
    // The pressed message and its group.
    pressed_group: PressedGroup,
    // The start of the turn the group begins at, where it was read.
    group_turn_start: Option<StoredCheckpoint>,
}

impl CutMessage {
    /// The original message with the picks and files it was sent with.
    pub(super) fn original(&self) -> SessionRestoreResend {
        SessionRestoreResend {
            content: self.body.content.clone(),
            mentions: self.body.mentions.clone(),
            file_mentions: self.body.file_mentions.clone(),
            attachments: self.body.attachments.clone(),
            skills: self.body.skill_picks.clone(),
            output_speed_for_turn: self.body.output_speed_for_turn.clone(),
        }
    }
}

impl UndoReach {
    /// The original words, attachments and picks of the pressed message and its group.
    pub(super) fn draft(&self) -> Vec<SessionRestoreResend> {
        self.cut_messages
            .iter()
            .filter(|message| message.is_resent)
            .map(CutMessage::original)
            .collect()
    }

    /// Whether the undo goes back to the pressed message itself; where it does not, the ask names
    /// the turn's [`TurnOpening`].
    pub fn is_pressed_message(&self) -> bool {
        self.opening.is_none()
    }

    /// The person's messages that undo together with the pressed one because they reached the
    /// provider together, in send order, which the dry run names for the ask to count, the pressed
    /// one among them whichever member of its group it is; empty where no other message undoes
    /// with it.
    pub fn undone_together(&self) -> Vec<QueueItemId> {
        let together: Vec<QueueItemId> = self
            .cut_messages
            .iter()
            .filter(|message| message.is_resent)
            .map(|message| message.queue_item_id)
            .collect();
        if together.len() < 2 {
            return Vec::new();
        }
        together
    }

    /// The one message a resend of `edited`, the pressed message's edit, sends as the new turn:
    /// `edited` alone where no other message is resent with the pressed one, else each of the
    /// person's messages of its group the undo takes back, with a prompt the turn reopened, in
    /// send order with the edit in the pressed one's place, so a review or a plan's message that
    /// opened the turn is left out for the person to run again from its own control: their words
    /// joined by a blank line, their files in the same order, each skill picked once in the order
    /// first picked, and the turn speed of the first of them, the opening's where the person sent
    /// it.
    pub fn resend_with(&self, edited: SessionRestoreResend) -> SessionRestoreResend {
        let is_resent_alone = self.cut_messages.iter().all(|message| {
            !message.is_resent || Some(message.queue_item_id) == self.pressed_message_id
        });
        if is_resent_alone {
            return edited;
        }
        let mut words = Vec::new();
        let mut mentions = Vec::new();
        let mut file_mentions = Vec::new();
        let mut attachments = Vec::new();
        let mut skills = Vec::new();
        let mut output_speed_for_turn = None;
        let mut is_first = true;
        for message in self.cut_messages.iter().filter(|message| message.is_resent) {
            let (content, files, picks, speed) =
                if Some(message.queue_item_id) == self.pressed_message_id {
                    mentions.extend_from_slice(&edited.mentions);
                    file_mentions.extend_from_slice(&edited.file_mentions);
                    (
                        &edited.content,
                        edited.attachments.as_ref().map(|files| files.0.as_slice()),
                        edited.skills.as_deref(),
                        edited.output_speed_for_turn.as_ref(),
                    )
                } else {
                    let body = &message.body;
                    mentions.extend_from_slice(&body.mentions);
                    file_mentions.extend_from_slice(&body.file_mentions);
                    (
                        &body.content,
                        body.attachments.as_ref().map(|files| files.0.as_slice()),
                        body.skill_picks.as_deref(),
                        body.output_speed_for_turn.as_ref(),
                    )
                };
            if !is_blank(content.as_str()) {
                words.push(content.as_str());
            }
            attachments.extend(files.unwrap_or_default().iter().copied());
            for pick in picks.unwrap_or_default() {
                if !skills.contains(pick) {
                    skills.push(pick.clone());
                }
            }
            if is_first {
                output_speed_for_turn = speed.cloned();
                is_first = false;
            }
        }
        SessionRestoreResend {
            mentions,
            file_mentions,
            content: MessageText::new(words.join("\n\n"))
                .expect("NUL-free words joined by a blank line stay NUL-free text"),
            attachments: (!attachments.is_empty()).then_some(AttachmentReferenceList(attachments)),
            skills: (!skills.is_empty()).then_some(skills),
            output_speed_for_turn,
        }
    }
}

impl AskedMessage {
    /// The provider's cut, or its read, of this message on `session_id`'s live binding
    /// `binding_id`, the provider restarting at the message only with a `restart` fence.
    pub(super) fn rewind_params(
        &self,
        session_id: SessionId,
        binding_id: &RuntimeBindingId,
        restart: Option<watch::Receiver<bool>>,
    ) -> RewindConversationParams {
        RewindConversationParams {
            boundary: self.boundary,
            session_id,
            binding_id: binding_id.clone(),
            target_message_id: self.message_id.clone(),
            target_turn_opener_id: self.turn_opener_id.map(|opener_id| opener_id.to_string()),
            target_turn_id: self.turn_id.clone(),
            restart,
        }
    }
}

impl QueuedOpeningKind {
    // What `body` carried as its turn's opening; `None` for a compaction, which carries nothing
    // the ask could name and opens no turn with a message.
    fn of(body: &QueueItemBody) -> Option<Self> {
        match body {
            QueueItemBody::Message(message) => Some(Self::Message(message.content.clone())),
            QueueItemBody::Review { target } => Some(Self::Review(*target)),
            QueueItemBody::PlanMessage { plan_message, .. } => {
                Some(Self::PlanMessage(plan_message.kind))
            }
            QueueItemBody::Compaction {} => None,
        }
    }
}

impl GroupStart {
    // The group start's kind and message as its landing's payload spells them.
    fn stored(&self) -> (&'static str, String) {
        match self {
            Self::TurnOpening => ("turnOpening", String::new()),
            Self::Message(message_id) => ("message", message_id.to_string()),
        }
    }
}

impl RunQueue {
    /// What an undo of `session_id` to `target` at `scope` goes back to, for the ask before the
    /// press, and, read with the conversation in scope, what the provider's read and the cut take.
    /// Fails with [`ConversationCutError`]'s `NoCheckpoint`, `Superseded`, `Rollback` and
    /// `MessageNotQueued`, or a read's failure.
    pub async fn read_undo_reach(
        &self,
        session_id: SessionId,
        target: &SessionRestoreTarget,
        scope: SessionRestoreScope,
    ) -> Result<ReachRead, ConversationCutError> {
        let target = target.clone();
        let providers = Arc::clone(&self.providers);
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                read_working_folder(reader, &session_id).map_err(|error| match error {
                    WorkingFolderReadError::Refused(error) => QueueError::from(error),
                    WorkingFolderReadError::Database(error) => QueueError::from(error),
                })?;
                read_reach(
                    reader,
                    &providers,
                    &*read_damaged_from_sequence,
                    session_id,
                    &target,
                    scope,
                )
            })
            .await
    }

    /// The person's last message sent through the queue before `reach` that the lead's
    /// conversation still holds, which an ask of the provider reads once the reach's own message
    /// reads cut away; `None` where none stands before it. Fails as a read fails.
    pub(super) async fn read_message_before(
        &self,
        session_id: SessionId,
        reach: &ReachRead,
    ) -> Result<Option<AskedMessage>, ConversationCutError> {
        let checkpoint = reach.reach.checkpoint.clone();
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                read_message_before(
                    reader,
                    &*read_damaged_from_sequence,
                    session_id,
                    &checkpoint,
                )
            })
            .await
    }
}

// Reads an undo's reach on `reader`, as `RunQueue::read_undo_reach` says.
fn read_reach(
    reader: &Connection,
    providers: &ProviderRegistry,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    target: &SessionRestoreTarget,
    scope: SessionRestoreScope,
) -> Result<ReachRead, ConversationCutError> {
    let pressed = match read_checkpoint(reader, read_damaged, session_id, target) {
        Ok(Some(stored)) => stored.checkpoint,
        Ok(None) => return Err(ConversationCutError::NoCheckpoint { source: None }),
        Err(CheckpointReadError::CursorUnresolvable(source)) => {
            return Err(ConversationCutError::NoCheckpoint {
                source: Some(source),
            });
        }
        Err(CheckpointReadError::Superseded { .. }) => {
            return Err(ConversationCutError::Superseded);
        }
        Err(CheckpointReadError::Database(error)) => return Err(QueueError::from(error).into()),
        Err(CheckpointReadError::Rollback(error)) => {
            return Err(ConversationCutError::Rollback(error));
        }
    };
    let run_id = pressed.run_id;
    let later_run_ids = pressed.later_runs(reader).map_err(QueueError::from)?;
    if pressed.is_bring_back() && scope != SessionRestoreScope::Files {
        return Err(ConversationCutError::NoCheckpoint { source: None });
    }
    if matches!(
        pressed.boundary,
        CheckpointBoundary::AfterTurn { .. } | CheckpointBoundary::Start
    ) {
        let provider = if scope == SessionRestoreScope::Files {
            None
        } else {
            let (boundary, message_id, turn_id) = if pressed.boundary == CheckpointBoundary::Start {
                (RewindBoundary::Start, String::new(), None)
            } else {
                let event = read_checkpoint_events(reader, read_damaged, session_id, &[&pressed])?
                    .remove(&i64::from(pressed.message_sequence));
                let Some(CheckpointEvent::Sent(Some(id))) = event else {
                    return Err(ConversationCutError::Damaged);
                };
                (
                    RewindBoundary::AfterTurn,
                    read_provider_message_id(reader, id)
                        .map_err(QueueError::from)?
                        .to_string(),
                    read_provider_turn_id(reader, read_damaged, session_id, &pressed)
                        .map_err(QueueError::from)?,
                )
            };
            Some((
                read_run_driver(reader, providers, run_id)?,
                AskedMessage {
                    boundary,
                    message_id,
                    turn_id,
                    turn_opener_id: None,
                },
            ))
        };
        return Ok(ReachRead {
            reach: UndoReach {
                checkpoint: pressed.clone(),
                pressed_message_id: None,
                opening: None,
                cut_messages: Vec::new(),
            },
            later_run_ids,
            provider,
            pressed_group: PressedGroup {
                pressed,
                pressed_message_id: None,
                group: None,
                turn_opening_id: None,
            },
        });
    }
    if scope == SessionRestoreScope::Files {
        let event = read_checkpoint_events(reader, read_damaged, session_id, &[&pressed])?
            .remove(&i64::from(pressed.message_sequence))
            .ok_or(ConversationCutError::Damaged)?;
        let pressed_message_id = match event {
            CheckpointEvent::Sent(id) => id,
            CheckpointEvent::Cloud | CheckpointEvent::TurnStart => None,
        };
        return Ok(ReachRead {
            reach: UndoReach {
                checkpoint: pressed.clone(),
                pressed_message_id,
                opening: None,
                cut_messages: Vec::new(),
            },
            later_run_ids,
            provider: None,
            pressed_group: PressedGroup {
                pressed,
                pressed_message_id,
                group: None,
                turn_opening_id: None,
            },
        });
    }
    let driver = read_run_driver(reader, providers, run_id)?;
    let ReachMessages {
        checkpoint,
        pressed_message_id,
        cut_messages,
        opening,
        is_opened_by_its_row,
        pressed_group,
        group_turn_start,
    } = read_reach_messages(reader, read_damaged, session_id, pressed, &later_run_ids)?;
    // A turn whose start stands at a row of its own is cut before through the pressed message,
    // which the provider's cut takes with that turn's opening.
    let message_id = match &opening {
        Some(TurnOpening::Queued { queue_item_id, .. }) if is_opened_by_its_row => *queue_item_id,
        Some(TurnOpening::Queued { .. } | TurnOpening::Unqueued) | None => pressed_message_id,
    };
    let cut_target = AskedMessage {
        boundary: RewindBoundary::BeforeMessage,
        message_id: read_provider_message_id(reader, message_id)
            .map_err(QueueError::from)?
            .to_string(),
        turn_id: read_provider_turn_id(reader, read_damaged, session_id, &checkpoint)
            .map_err(QueueError::from)?,
        turn_opener_id: read_turn_opener_id(
            reader,
            session_id,
            &checkpoint,
            message_id,
            group_turn_start.as_ref(),
        )?,
    };
    Ok(ReachRead {
        reach: UndoReach {
            checkpoint,
            pressed_message_id: Some(pressed_message_id),
            opening,
            cut_messages,
        },
        later_run_ids,
        provider: Some((driver, cut_target)),
        pressed_group,
    })
}

// The driver of `run_id`'s provider, which the provider's read and the cut go through.
fn read_run_driver(
    reader: &Connection,
    providers: &ProviderRegistry,
    run_id: RunId,
) -> Result<Arc<dyn ProviderDriver>, ConversationCutError> {
    let bound = read_run_provider(reader, &run_id)
        .map_err(QueueError::from)?
        .map(|bound| bound.provider);
    Ok(resolve_live_run_driver(providers, run_id, bound).map_err(QueueError::from)?)
}

/// What a reach from `pressed`, the checkpoint of one of the person's messages, goes back to and
/// the person's messages it takes, including the group and all later runs. Fails with
/// `MessageNotQueued` for a message no queue item holds, or a read's failure.
fn read_reach_messages(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    pressed: Checkpoint,
    later_run_ids: &[RunId],
) -> Result<ReachMessages, ConversationCutError> {
    let run_id = pressed.run_id;
    let pressed_message_id =
        match read_checkpoint_events(reader, read_damaged, session_id, &[&pressed])?
            .remove(&i64::from(pressed.message_sequence))
        {
            Some(CheckpointEvent::Sent(Some(queue_item_id))) => queue_item_id,
            None => return Err(ConversationCutError::Damaged),
            Some(
                CheckpointEvent::Cloud | CheckpointEvent::Sent(None) | CheckpointEvent::TurnStart,
            ) => {
                return Err(ConversationCutError::MessageNotQueued);
            }
        };
    // Where the group the provider's cut takes the pressed message with begins, in the turn it
    // landed in, which the conversation's undo goes back to the start of; the files alone are
    // exact.
    let group = reader
        .prepare_cached(&STEERED_TURN_SQL)
        .and_then(|mut statement| {
            statement
                .query_row(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@run_id": run_id.text().as_str(),
                        "@message_id": pressed_message_id.to_string(),
                        "@read_bound": session_read_bound(read_damaged, &session_id, None),
                    },
                    |row| {
                        let turn_number = safe_int_column::<1>(row, 0)?;
                        let start = match row.get::<_, Option<String>>(1)?.as_deref() {
                            Some("turnOpening") => Some(GroupStart::TurnOpening),
                            Some("message") => {
                                Some(GroupStart::Message(text_column(row, 2, |text| {
                                    QueueItemId::new(&text)
                                })?))
                            }
                            Some(_) | None => None,
                        };
                        Ok(start.map(|start| (turn_number, start)))
                    },
                )
                .optional()
        })
        .map_err(QueueError::from)?
        .flatten();
    // The group's turn start where it was read, which the opener's read below takes in place of
    // reading the same row again.
    let mut group_turn_start = None;
    let reach_start = match &group {
        // A start row naming a prompt an earlier turn of the run already sent, as a retry turn's
        // does, gives way to that prompt's own checkpoint: the provider's cut before the opening
        // drops it from the conversation, so the rollback, the draft and the resend take it back
        // too.
        Some((turn_number, GroupStart::TurnOpening)) => {
            let start = turn_start_checkpoint(reader, session_id, run_id, *turn_number)
                .map_err(QueueError::from)?
                .filter(|start| start.checkpoint.checkpoint_id != pressed.checkpoint_id)
                .ok_or(ConversationCutError::MessageNotQueued)?;
            group_turn_start = Some(start.clone());
            Some(match start.turn_opening_id {
                Some(opening) => sent_message_checkpoint(reader, read_damaged, session_id, opening)
                    .map_err(cut_error_of)?
                    .filter(|sent| sent.checkpoint.run_id == run_id)
                    .unwrap_or(start),
                None => start,
            })
        }
        Some((_, GroupStart::Message(first))) => Some(
            sent_message_checkpoint(reader, read_damaged, session_id, *first)
                .map_err(cut_error_of)?
                .filter(|sent| sent.checkpoint.run_id == run_id)
                .ok_or(ConversationCutError::MessageNotQueued)?,
        ),
        None => None,
    };
    let turn_opening_id = reach_start.as_ref().and_then(|start| start.turn_opening_id);
    let checkpoint = reach_start.map_or_else(|| pressed.clone(), |start| start.checkpoint);
    let pressed_group = PressedGroup {
        pressed,
        pressed_message_id: Some(pressed_message_id),
        group,
        turn_opening_id,
    };
    let read = read_cut_messages(
        reader,
        read_damaged,
        session_id,
        &checkpoint,
        later_run_ids,
        &pressed_group,
    )?;
    Ok(ReachMessages {
        checkpoint,
        pressed_message_id,
        cut_messages: read.cut_messages,
        opening: read.opening,
        is_opened_by_its_row: read.is_opened_by_its_row,
        pressed_group,
        group_turn_start,
    })
}

// What the log holds at each of `checkpoints`' sequences, by sequence: one of the person's
// messages or the start of a turn.
fn read_checkpoint_events(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    checkpoints: &[&Checkpoint],
) -> Result<HashMap<i64, CheckpointEvent>, ConversationCutError> {
    let sequences: Vec<i64> = checkpoints
        .iter()
        .map(|checkpoint| i64::from(checkpoint.message_sequence))
        .collect();
    let applications: HashMap<_, _> = checkpoints
        .iter()
        .filter(|point| point.is_bring_back())
        .map(|point| (i64::from(point.message_sequence), &point.checkpoint_id))
        .collect();
    let mut at_sequence = HashMap::with_capacity(sequences.len());
    for envelope in SessionEventReads::new(reader, read_damaged)
        .read_at_sequences(&session_id, &sequences)
        .map_err(QueueError::from)?
    {
        let sequence = i64::from(envelope.sequence);
        let event = SessionEvent::from_envelope(&envelope).map_err(QueueError::from)?;
        if let Some(snapshot_id) = applications.get(&sequence) {
            if let SessionEvent::CloudTaskCheckpointed(payload) = event
                && payload.snapshot_id == **snapshot_id
            {
                at_sequence.insert(sequence, CheckpointEvent::Cloud);
            }
        } else if let SessionEvent::AgentTurnStarted(_) = event {
            at_sequence.insert(sequence, CheckpointEvent::TurnStart);
        } else if let SessionEvent::UserMessageSent(payload) = event {
            at_sequence.insert(
                sequence,
                if payload.cloud_task.is_some() {
                    CheckpointEvent::Cloud
                } else {
                    CheckpointEvent::Sent(payload.queue_item_id)
                },
            );
        }
    }
    Ok(at_sequence)
}

// The queue item that opened the turn `checkpoint`'s message `message_id` opened or steered, as
// that turn's start recorded it, where it is another message; a start row the caller already read
// is taken where it is that turn's.
fn read_turn_opener_id(
    reader: &Connection,
    session_id: SessionId,
    checkpoint: &Checkpoint,
    message_id: QueueItemId,
    read_start: Option<&StoredCheckpoint>,
) -> Result<Option<QueueItemId>, ConversationCutError> {
    let opening_id = match read_start.filter(|start| {
        start.checkpoint.run_id == checkpoint.run_id
            && start.checkpoint.turn_number == checkpoint.turn_number
    }) {
        Some(start) => start.turn_opening_id,
        None => turn_start_checkpoint(
            reader,
            session_id,
            checkpoint.run_id,
            checkpoint.turn_number,
        )
        .map_err(QueueError::from)?
        .and_then(|start| start.turn_opening_id),
    };
    Ok(opening_id
        .filter(|opener_id| *opener_id != message_id)
        .map(|opener| read_provider_message_id(reader, opener))
        .transpose()
        .map_err(QueueError::from)?)
}

// The person's last message sent through the queue before `reach` that the lead's conversation
// still holds, a cut away one or a turn's start passed over, with the provider's id of the turn it
// opened or steered and the message that opened that turn; `None` where none stands before it.
fn read_message_before(
    reader: &Connection,
    read_damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    reach: &Checkpoint,
) -> Result<Option<AskedMessage>, ConversationCutError> {
    let Some((before, message_id)) =
        lead_message_checkpoint_before(reader, read_damaged, session_id, reach.message_sequence)
            .map_err(QueueError::from)?
    else {
        return Ok(None);
    };
    let before = before.checkpoint;
    Ok(Some(AskedMessage {
        boundary: RewindBoundary::BeforeMessage,
        message_id: read_provider_message_id(reader, message_id)
            .map_err(QueueError::from)?
            .to_string(),
        turn_id: read_provider_turn_id(reader, read_damaged, session_id, &before)
            .map_err(QueueError::from)?,
        turn_opener_id: read_turn_opener_id(reader, session_id, &before, message_id, None)?,
    }))
}

/// The cut's refusal for a failed read of the reach's checkpoints.
pub(super) fn cut_error_of(error: SupersededTurnsReadError) -> ConversationCutError {
    match error {
        SupersededTurnsReadError::Database(error) => QueueError::from(error).into(),
        SupersededTurnsReadError::Rollback(error) => ConversationCutError::Rollback(error),
    }
}
