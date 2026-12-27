//! The session's anchors a record compare reads on the daemon's side: each turn's opening by its
//! provider message id and each step by the provider's id of it, oldest first, every turn an
//! accepted rollback superseded left out.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::run::control::{RunRecoveryChoice, RunRecoveryQuestion};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::row::TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE;
use sidekicks_contracts::transcript::turn_attribution::{
    TOOL_CALL_OPENING_EVENT_TYPE, TURN_STARTED_EVENT_TYPE,
};
use sidekicks_provider::driver::record_reading::{
    ConversationAnchor, ProviderStep, RecordAnchor, StepEffect,
};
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
const THINKING_EVENT_TYPE: &str = SessionEventType::AgentThinkingUpdated.as_str();
const UNSEEN_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryStepsUnseen.as_str();
const ADDED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryStepsAdded.as_str();
const REQUESTED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryRequested.as_str();
const RESOLVED_EVENT_TYPE: &str = SessionEventType::AgentRunRecoveryResolved.as_str();

// The events an anchor or a turn's position comes from: the person's messages, the run that took
// each and the ones canceled before delivery, the turn starts and steers that place them, the
// rollbacks that cut them, and the steps.
const ANCHOR_EVENT_TYPES: [&str; 13] = [
    USER_MESSAGE_SENT_EVENT_TYPE,
    QUEUE_ITEM_ADMITTED_EVENT_TYPE,
    QUEUE_ITEM_CANCELED_EVENT_TYPE,
    TURN_STARTED_EVENT_TYPE,
    TURN_STEERED_EVENT_TYPE,
    TRANSCRIPT_ROLLBACK_BOUNDARY_TYPE,
    TOOL_CALL_OPENING_EVENT_TYPE,
    AGENT_MESSAGE_SENT_EVENT_TYPE,
    THINKING_EVENT_TYPE,
    UNSEEN_EVENT_TYPE,
    ADDED_EVENT_TYPE,
    REQUESTED_EVENT_TYPE,
    RESOLVED_EVENT_TYPE,
];

/// What the pending comparison already wrote. While the person decides, compare from
/// the original local record and keep newly imported rows out of that agreement.
#[derive(Default)]
pub struct RecoveryPrefix {
    added_steps: u64,
    terminal_tips: HashMap<RunId, String>,
    terminal_owners: HashMap<RunId, RunId>,
    imported: Vec<(SessionEventType, String)>,
    unseen: HashMap<RunId, Vec<std::ops::Range<i64>>>,
}

impl RecoveryPrefix {
    /// The last accepted terminal boundary on a finished desktop leg.
    pub fn terminal_tip(&self, run: RunId) -> Option<&str> {
        self.terminal_tips.get(&run).map(String::as_str)
    }

    /// Imported turns have their own run ids but share the original conversation's binding.
    pub fn binding_run(&self, run: RunId) -> RunId {
        self.terminal_owners.get(&run).copied().unwrap_or(run)
    }

    /// Consume exactly the recorded number of steps in provider order. One message
    /// can have several rows, or resume under the same id on either side of a tool call.
    pub fn take_imported(&self, steps: &mut Vec<ProviderStep>) -> bool {
        let Ok(count) = usize::try_from(self.added_steps) else {
            return false;
        };
        let Some(saved) = steps.get(..count) else {
            return false;
        };
        let mut rows = self.imported.iter();
        for step in saved {
            if !matches!(
                step.effect,
                StepEffect::ReadOnly | StepEffect::ReadOnlyCommand(_)
            ) {
                return false;
            }
            let mut matched = false;
            for draft in &step.rows {
                let kind = draft.event_type();
                if step_id_key(kind.as_str()).is_none() {
                    continue;
                }
                let Some((stored, id)) = rows.next() else {
                    return false;
                };
                if *stored != kind || *id != step.provider_id {
                    return false;
                }
                matched = true;
            }
            if !matched {
                return false;
            }
        }
        if rows.next().is_some() {
            return false;
        }
        steps.drain(..count);
        true
    }

    /// The range was marked before the prefix. Marking it again would hide that prefix too.
    pub fn marked(&self, run_id: RunId, sequence: i64) -> bool {
        self.unseen
            .get(&run_id)
            .is_some_and(|ranges| ranges.iter().any(|range| range.contains(&sequence)))
    }
}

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
/// each tool call by its id; and each reply or recovered thought by the provider's id. A
/// turn superseded or outside the provider's context, its steps and a message canceled before delivery
/// are left out, so a run that advanced past a rollback reads at its advanced position. The read
/// takes the whole log, from relaunch to relaunch alike, in one snapshot, none past a damaged
/// session's last good point (`read_damaged_from_sequence`, `None` for a session that reads
/// whole). Fails with [`ConversationAnchorsReadError`] when a read fails or a stored event does
/// not match its contract. For a pending provider question, `comparison` identifies
/// the atomic import whose effects must be kept separate from the original anchors.
pub fn read_conversation_anchors(
    reader: &Connection,
    read_damaged_from_sequence: impl Fn(&SessionId) -> Option<i64>,
    session_id: &SessionId,
    comparison: Option<&str>,
) -> Result<(Vec<ConversationAnchor>, RecoveryPrefix), ConversationAnchorsReadError> {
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
    let belongs = |event: &EventEnvelope| {
        comparison.is_some_and(|id| {
            event
                .correlation_id
                .as_ref()
                .is_some_and(|value| value.as_str() == id)
        })
    };
    let mut prefix = RecoveryPrefix::default();
    let mut imports = HashSet::new();
    let mut decisions = HashMap::new();
    let mut terminal_imports = HashMap::new();
    for event in &events {
        let sequence = i64::from(event.sequence);
        let operation = event.correlation_id.as_ref().map(|id| id.as_str());
        match event.event_type.as_str() {
            REQUESTED_EVENT_TYPE => {
                if let SessionEvent::AgentRunRecoveryRequested(request) =
                    strict_event_of(event, sequence)?
                {
                    decisions.remove(&request.run_id);
                    if let RunRecoveryQuestion::TerminalChanged { terminal_tip, .. } =
                        request.question
                    {
                        decisions.insert(request.run_id, terminal_tip.as_str().to_owned());
                    }
                }
            }
            UNSEEN_EVENT_TYPE if belongs(event) => {
                let SessionEvent::AgentRunRecoveryStepsUnseen(marker) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                prefix
                    .unseen
                    .entry(marker.run_id)
                    .or_default()
                    .push(i64::from(marker.from_sequence)..sequence);
            }
            ADDED_EVENT_TYPE => {
                let SessionEvent::AgentRunRecoveryStepsAdded(added) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if let Some(terminal) = added.terminal {
                    if let Some(operation) = operation {
                        terminal_imports.insert(operation, added.run_id);
                    }
                    prefix
                        .terminal_tips
                        .insert(added.run_id, terminal.tip.as_str().to_owned());
                } else if belongs(event) {
                    prefix.added_steps = prefix.added_steps.saturating_add(added.count.get());
                } else if let Some(operation) = operation {
                    imports.insert((added.run_id, operation));
                }
            }
            RESOLVED_EVENT_TYPE => {
                let SessionEvent::AgentRunRecoveryResolved(answer) =
                    strict_event_of(event, sequence)?
                else {
                    return Err(ConversationAnchorsReadError::NotOfItsType { sequence });
                };
                if let Some(tip) = decisions.remove(&answer.run_id)
                    && answer.choice == RunRecoveryChoice::ContinueProvider
                {
                    prefix.terminal_tips.insert(answer.run_id, tip);
                }
                if answer.choice == RunRecoveryChoice::KeepProvider
                    && let Some(operation) = operation
                {
                    imports.insert((answer.run_id, operation));
                }
            }
            _ => {}
        }
    }
    let reads = RunTurnReads::new(reader, &read_damaged_from_sequence);
    let mut attribution = SessionTurnAttribution::new(*session_id);
    let mut anchors = Vec::new();
    let mut openings = TurnOpenings::default();
    let mut seen_provider_message_ids = HashSet::new();
    for event in &events {
        let sequence = i64::from(event.sequence);
        match event.event_type.as_str() {
            UNSEEN_EVENT_TYPE | ADDED_EVENT_TYPE | REQUESTED_EVENT_TYPE | RESOLVED_EVENT_TYPE => {
                continue;
            }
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
        let outside_record = stamp.superseded.is_some()
            || (stamp.unseen.is_some() && !prefix.marked(stamp.run_id, sequence));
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
        let Some(provider_id) =
            step_id_key(event_type).and_then(|key| event.payload.get(key)?.as_str())
        else {
            continue;
        };
        if belongs(event) {
            let kind = SessionEventType::from_wire_name(event_type)
                .ok_or(ConversationAnchorsReadError::NotOfItsType { sequence })?;
            prefix.imported.push((kind, provider_id.to_owned()));
            continue;
        }
        if let Some(operation) = event.correlation_id.as_ref().map(|id| id.as_str())
            && let Some(owner) = terminal_imports.get(operation)
        {
            prefix.terminal_owners.insert(stamp.run_id, *owner);
            imports.insert((stamp.run_id, operation));
        }
        // Only a committed import can account for a thought on its own. Live fragments
        // do not establish that the reply sharing their id has arrived.
        if event_type == THINKING_EVENT_TYPE
            && !event
                .correlation_id
                .as_ref()
                .is_some_and(|id| imports.contains(&(stamp.run_id, id.as_str())))
        {
            continue;
        }
        if matches!(
            event_type,
            AGENT_MESSAGE_SENT_EVENT_TYPE | THINKING_EVENT_TYPE
        ) && !seen_provider_message_ids.insert((stamp.run_id, provider_id.to_owned()))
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
    Ok((anchors, prefix))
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
fn step_id_key(event_type: &str) -> Option<&'static str> {
    match event_type {
        TOOL_CALL_OPENING_EVENT_TYPE => Some(TOOL_CALL_ID_PAYLOAD_KEY),
        AGENT_MESSAGE_SENT_EVENT_TYPE | THINKING_EVENT_TYPE => {
            Some(PROVIDER_MESSAGE_ID_PAYLOAD_KEY)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
