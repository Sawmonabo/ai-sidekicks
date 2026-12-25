//! The session's anchors a record compare reads on the daemon's side: each turn's opening by its
//! provider message id and each step by the provider's id of it, oldest first, every turn an
//! accepted rollback superseded left out.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::row::TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE;
use sidekicks_contracts::transcript::turn_attribution::{
    TOOL_CALL_OPENING_EVENT_TYPE, TURN_STARTED_EVENT_TYPE,
};
use sidekicks_provider::driver::record_reading::{ConversationAnchor, RecordAnchor};
use sidekicks_store::events::session::insert::{
    PROVIDER_MESSAGE_ID_PAYLOAD_KEY, TOOL_CALL_ID_PAYLOAD_KEY,
};
use sidekicks_store::events::session::read::{
    SessionEventFilter, SessionEventReads, SessionLogReadError,
};

use crate::checkpoints::store::kept::read_provider_message_id;
use crate::service::NO_LIMIT;
use crate::transcript::turn_attribution::{
    RunTurnReads, SessionTurnAttribution, TurnAttributionError,
};

const USER_MESSAGE_SENT_EVENT_TYPE: &str = SessionEventType::UserMessageSent.as_str();
const QUEUE_ITEM_ADMITTED_EVENT_TYPE: &str = SessionEventType::AgentQueueItemAdmitted.as_str();
const QUEUE_ITEM_CANCELED_EVENT_TYPE: &str = SessionEventType::AgentQueueItemCanceled.as_str();
const TURN_STEERED_EVENT_TYPE: &str = SessionEventType::AgentTurnSteered.as_str();
const AGENT_MESSAGE_SENT_EVENT_TYPE: &str = SessionEventType::AgentMessageSent.as_str();

// The events an anchor or a turn's position comes from: the person's messages, the run that took
// each and the ones canceled before delivery, the turn starts and steers that place them, the
// rollbacks that cut them, and the steps.
const ANCHOR_EVENT_TYPES: [&str; 8] = [
    USER_MESSAGE_SENT_EVENT_TYPE,
    QUEUE_ITEM_ADMITTED_EVENT_TYPE,
    QUEUE_ITEM_CANCELED_EVENT_TYPE,
    TURN_STARTED_EVENT_TYPE,
    TURN_STEERED_EVENT_TYPE,
    TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE,
    TOOL_CALL_OPENING_EVENT_TYPE,
    AGENT_MESSAGE_SENT_EVENT_TYPE,
];

/// Why the conversation's anchors could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ConversationAnchorsReadError {
    /// SQLite refused the read's snapshot.
    #[error("a database read of the conversation's anchors failed")]
    Database(#[from] rusqlite::Error),
    /// The session's log could not be read.
    #[error(transparent)]
    Log(#[from] SessionLogReadError),
    /// An event could not be placed in its run's turns.
    #[error(transparent)]
    TurnAttribution(#[from] TurnAttributionError),
    /// A stored event does not match its contract.
    #[error("the event at sequence {sequence} does not match its contract")]
    StoredEvent {
        /// The event's sequence.
        sequence: i64,
        /// Why it does not read.
        #[source]
        cause: SessionEventReadError,
    },
    /// A stored event read as another type than its own.
    #[error("the event at sequence {sequence} does not read as its own type")]
    NotOfItsType {
        /// The event's sequence.
        sequence: i64,
    },
}

/// The session's anchors in its log, oldest first, each with its run and sequence: each turn's
/// opening by the queued message the person sent, at that message, under the run that took it;
/// each tool call by its id; and each agent message by the provider's id at its first piece. A
/// turn superseded or outside the provider's context, its steps and a message canceled before delivery
/// are left out, so a run that advanced past a rollback reads at its advanced position. The read
/// takes the whole log, from relaunch to relaunch alike, in one snapshot, none past a damaged
/// session's last good point (`read_damaged_from_sequence`, `None` for a session that reads
/// whole). Fails with [`ConversationAnchorsReadError`] when a read fails or a stored event does
/// not match its contract.
pub fn read_conversation_anchors(
    reader: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: &SessionId,
) -> Result<Vec<ConversationAnchor>, ConversationAnchorsReadError> {
    let snapshot = reader.unchecked_transaction()?;
    let events = SessionEventReads::new(reader, &read_damaged_from_sequence).read_after(
        session_id,
        START_OF_LOG_POSITION,
        NO_LIMIT,
        SessionEventFilter {
            event_types: Some(&ANCHOR_EVENT_TYPES),
            ..SessionEventFilter::default()
        },
    )?;
    let reads = RunTurnReads::new(reader, &read_damaged_from_sequence);
    let mut attribution = SessionTurnAttribution::new(*session_id);
    let mut anchors = Vec::new();
    let mut openings = TurnOpenings::default();
    let mut seen_provider_message_ids = HashSet::new();
    for event in &events {
        let sequence = i64::from(event.sequence);
        match event.event_type.as_str() {
            USER_MESSAGE_SENT_EVENT_TYPE => {
                let SessionEvent::UserMessageSent(sent) = strict_event_of(event, sequence)? else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                // A message sent outside the queue opens no turn the provider stamped with its id.
                if let Some(queue_item_id) = sent.queue_item_id {
                    openings
                        .sent_sequence_by_item
                        .insert(queue_item_id, sequence);
                }
                continue;
            }
            QUEUE_ITEM_ADMITTED_EVENT_TYPE => {
                let SessionEvent::AgentQueueItemAdmitted(admitted) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                openings
                    .waiting_by_run_id
                    .entry(admitted.run_id)
                    .or_default()
                    .push_back(admitted.queue_item_id);
                continue;
            }
            QUEUE_ITEM_CANCELED_EVENT_TYPE => {
                let SessionEvent::AgentQueueItemCanceled(canceled) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                openings.cancel(canceled.queue_item_id);
                continue;
            }
            _ => {}
        }
        let Some(attributed) = attribution.attribute(&reads, event)? else {
            continue;
        };
        let stamp = attributed.stamp;
        let outside_record = stamp.superseded.is_some() || stamp.unseen.is_some();
        let event_type = event.event_type.as_str();
        if event_type == TURN_STARTED_EVENT_TYPE || event_type == TURN_STEERED_EVENT_TYPE {
            // A steer names the message it took; a turn start takes its run's oldest waiting one.
            let taken = if event_type == TURN_STEERED_EVENT_TYPE {
                let SessionEvent::AgentTurnSteered(steered) = strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                openings.take_named(stamp.run_id, steered.message_id)
            } else {
                openings.take_oldest(stamp.run_id)
            };
            if let Some(opening) = taken.filter(|_| !outside_record) {
                anchors.push(opening);
            }
            continue;
        }
        if outside_record {
            continue;
        }
        let Some(provider_id) = step_provider_id_of(event_type, &event.payload) else {
            continue;
        };
        // An agent message arrives in pieces that repeat its id; the first piece anchors it.
        if event_type == AGENT_MESSAGE_SENT_EVENT_TYPE
            && !seen_provider_message_ids.insert(provider_id.to_owned())
        {
            continue;
        }
        anchors.push(ConversationAnchor {
            anchor: RecordAnchor::Step(provider_id.to_owned()),
            run_id: stamp.run_id,
            sequence,
        });
    }
    // A message a run took but no turn has started on yet still opens the turn the provider is to
    // run next.
    anchors.extend(openings.into_waiting());
    // Attribute events by queue id first. The provider's record names the
    // physical write, including copied prompts and withdrawn, re-handed items.
    for anchor in &mut anchors {
        if let RecordAnchor::TurnOpening(item) = &mut anchor.anchor {
            *item = read_provider_message_id(reader, *item)
                .optional()?
                .unwrap_or(*item);
        }
    }
    snapshot.commit()?;
    // Openings join when their turn starts, so the list is put back in log order.
    anchors.sort_by_key(|anchor| anchor.sequence);
    Ok(anchors)
}

// The person's queued messages not yet placed in a turn: the sequence each was sent at, and the
// ones each run took, oldest first.
#[derive(Default)]
struct TurnOpenings {
    sent_sequence_by_item: HashMap<QueueItemId, i64>,
    waiting_by_run_id: HashMap<RunId, VecDeque<QueueItemId>>,
}

impl TurnOpenings {
    // The opening of the message a steer of `run_id` names.
    fn take_named(&mut self, run_id: RunId, item: QueueItemId) -> Option<ConversationAnchor> {
        if let Some(waiting) = self.waiting_by_run_id.get_mut(&run_id) {
            waiting.retain(|waiting_item| *waiting_item != item);
        }
        self.opening_of(run_id, item)
    }

    // The opening of the oldest message `run_id` took and no turn has started on.
    fn take_oldest(&mut self, run_id: RunId) -> Option<ConversationAnchor> {
        let item = self.waiting_by_run_id.get_mut(&run_id)?.pop_front()?;
        self.opening_of(run_id, item)
    }

    fn cancel(&mut self, item: QueueItemId) {
        self.sent_sequence_by_item.remove(&item);
        for waiting in self.waiting_by_run_id.values_mut() {
            waiting.retain(|waiting_item| *waiting_item != item);
        }
    }

    fn opening_of(&mut self, run_id: RunId, item: QueueItemId) -> Option<ConversationAnchor> {
        let sequence = self.sent_sequence_by_item.remove(&item)?;
        Some(ConversationAnchor {
            anchor: RecordAnchor::TurnOpening(item),
            run_id,
            sequence,
        })
    }

    fn into_waiting(mut self) -> Vec<ConversationAnchor> {
        let waiting: Vec<(RunId, QueueItemId)> = self
            .waiting_by_run_id
            .iter()
            .flat_map(|(run_id, items)| items.iter().map(|item| (*run_id, *item)))
            .collect();
        waiting
            .into_iter()
            .filter_map(|(run_id, item)| self.opening_of(run_id, item))
            .collect()
    }
}

// The stored event read into its contract.
fn strict_event_of(
    event: &EventEnvelope,
    sequence: i64,
) -> Result<SessionEvent, ConversationAnchorsReadError> {
    SessionEvent::from_envelope(event)
        .map_err(|cause| ConversationAnchorsReadError::StoredEvent { sequence, cause })
}

// The provider's id of the step an event records: a tool call's id on its opening, the message's
// id on an agent message's piece.
fn step_provider_id_of<'payload>(
    event_type: &str,
    payload: &'payload Map<String, Value>,
) -> Option<&'payload str> {
    let key = if event_type == TOOL_CALL_OPENING_EVENT_TYPE {
        TOOL_CALL_ID_PAYLOAD_KEY
    } else if event_type == AGENT_MESSAGE_SENT_EVENT_TYPE {
        PROVIDER_MESSAGE_ID_PAYLOAD_KEY
    } else {
        return None;
    };
    payload.get(key)?.as_str()
}

#[cfg(test)]
mod tests;
