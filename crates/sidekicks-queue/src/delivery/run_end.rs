//! The waiting messages' part of a run's end write: how each message the person's stop of the
//! service or an interrupt's return to the draft takes back ends, how every waiting message of a
//! run ends not delivered, the returned messages put back into the session's draft whole, and how
//! a message the provider refused goes back to the person as a failed send.

use std::error::Error;

use serde_json::Value;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::hand_back::{
    AgentQueueItemHandedBackPayload, AgentQueueItemHandedBackState, QueueItemHandBackReason,
};
use sidekicks_contracts::run::queue::refusals::SessionMessageTooLargeDetails;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_session::draft_store::returned_messages_statement;
use sidekicks_session::queue_store::hand_back::hand_back_admitted_statement;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemOutcome, QueueItemRecord};
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use crate::delivery::is_lead_message;
use crate::error::QueueError;
use crate::recorder::outcome_draft_of;

/// The outcome of a waiting item whose delivery failed for `cause`, with `error` where one was
/// raised.
pub(crate) fn failed_delivery(
    cause: QueueItemDeliveryFailureCause,
    error: Option<&(dyn Error + 'static)>,
) -> QueueItemOutcome {
    QueueItemOutcome::NotDelivered {
        reason: failed_delivery_reason(cause, error),
    }
}

/// The reason a waiting item whose delivery failed for `cause` reads not delivered: the cause, and
/// the provider's own words where `error`'s chain carries them.
pub(crate) fn failed_delivery_reason(
    cause: QueueItemDeliveryFailureCause,
    error: Option<&(dyn Error + 'static)>,
) -> QueueItemNotDeliveredReason {
    let provider_failure_detail = error.and_then(read_provider_failure_words).cloned();
    QueueItemNotDeliveredReason::Failed {
        cause,
        provider_failure_detail,
    }
}

/// How `item`, waiting, ends once its delivery failed for `cause` with `error`: a person's
/// message the provider refused as longer than it takes in one message (`session.message.tooLarge`)
/// is handed back with the provider's own limit and its length; anything else is not delivered.
pub(crate) fn failed_delivery_outcome(
    item: &QueueItemRecord,
    error: &(dyn Error + 'static),
    cause: QueueItemDeliveryFailureCause,
) -> QueueItemOutcome {
    if item.person_message().is_some()
        && let Some(length) = std::iter::successors(Some(error), |&current| current.source())
            .find_map(too_large_length)
    {
        return QueueItemOutcome::HandedBack {
            reason: QueueItemHandBackReason::MessageTooLarge { length },
        };
    }
    failed_delivery(cause, Some(error))
}

/// The moves of `items`, messages their run took that the provider refused, to handed back for
/// `reason`, each with its event, for one write. Fails when an item's event cannot be drafted.
pub(crate) fn hand_back_companions(
    items: &[QueueItemRecord],
    reason: &QueueItemHandBackReason,
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let mut companions = RunWriteCompanions::default();
    for item in items.iter().filter(|item| item.person_message().is_some()) {
        let event = handed_back_event(item, reason.clone());
        companions
            .preceding_events
            .push(SessionEventDraft::of_session(item.session_id, &event)?);
        companions
            .statements
            .push(hand_back_admitted_statement(&item.id, reason, now));
    }
    Ok(companions)
}

/// The `agent.queueItem.handedBack` event of `item`, which the provider refused for `reason`.
pub(crate) fn handed_back_event(
    item: &QueueItemRecord,
    reason: QueueItemHandBackReason,
) -> SessionEvent {
    SessionEvent::AgentQueueItemHandedBack(AgentQueueItemHandedBackPayload {
        session_id: item.session_id,
        queue_item_id: item.id,
        state: AgentQueueItemHandedBackState::Value,
        run_id: item.body.transcript_run_id(item.target_run_id),
        child_handle: item.child_handle.clone(),
        handed_back_reason: reason,
    })
}

/// The ends of `items`, the messages waiting for a run an interrupt returns to the draft, in
/// queue order, for one write: a lead message is canceled and goes back into the draft whole, a
/// compaction is canceled, the person having asked for everything to stop, and every other item
/// ends not delivered, kept whole. Fails when an item's event cannot be drafted.
pub fn stop_message_ends(
    items: &[QueueItemRecord],
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let outcome_of = |item: &QueueItemRecord| match item.body {
        QueueItemBody::Compaction {} => QueueItemOutcome::Canceled,
        QueueItemBody::Message(_)
        | QueueItemBody::Review { .. }
        | QueueItemBody::PlanMessage { .. } => returned_message_outcome(item),
    };
    ends_at_stop(items, outcome_of, now)
}

/// A stop admits confirmed messages and returns only messages the provider did
/// not take. Unreadable receipts require an explicit decision. Fails if an item's
/// event cannot be drafted.
pub fn stop_message_ends_with_receipts(
    items: &[QueueItemRecord],
    run_id: RunId,
    receipts: &sidekicks_session::run::engine::settle::WaitingReceipts,
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let outcome_of = |item: &QueueItemRecord| {
        if receipts.taken.contains(&item.id) {
            QueueItemOutcome::Admitted { run_id }
        } else if receipts.unreadable.contains(&item.id) {
            failed_delivery(
                QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                None,
            )
        } else {
            returned_message_outcome(item)
        }
    };
    ends_at_stop(items, outcome_of, now)
}

/// Settle a hand-off seed whose opening was in flight when its run was lost.
/// Only the provider's exact receipt authorizes admission. Otherwise retry is explicit.
pub fn seed_opening_ends(
    seeds: &[QueueItemRecord],
    run_id: RunId,
    taken: &[QueueItemId],
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let admitted = QueueItemOutcome::Admitted { run_id };
    let unknown = failed_delivery(
        QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
        None,
    );
    let outcomes = seeds.iter().map(|seed| {
        let outcome = if taken.contains(&seed.id) {
            &admitted
        } else {
            &unknown
        };
        (seed, outcome)
    });
    outcome_companions(outcomes, &WireInstant::now())
}

/// The ends of `items`, every one not delivered, its delivery failed, for the write that ends
/// their run or for a write of their own. Fails when an item's event cannot be drafted.
pub(crate) fn not_delivered_ends(
    items: &[QueueItemRecord],
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let failed = failed_delivery(
        QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
        None,
    );
    outcome_companions(items.iter().map(|item| (item, &failed)), now)
}

/// The row move of each item of `outcomes` to the outcome beside it, with its event, for one
/// write, each event ahead of the run's own. Fails when an item's event cannot be drafted.
pub(crate) fn outcome_companions<'a>(
    outcomes: impl IntoIterator<Item = (&'a QueueItemRecord, &'a QueueItemOutcome)>,
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    let mut companions = RunWriteCompanions::default();
    for (item, outcome) in outcomes {
        let (draft, statement) = outcome_draft_of(item, outcome, now)?;
        companions.statements.push(statement);
        companions.preceding_events.push(draft);
    }
    Ok(companions)
}

// The ends of `items` for one write, each to the outcome `outcome_of` answers, with those canceled
// put back into the draft.
fn ends_at_stop(
    items: &[QueueItemRecord],
    outcome_of: impl Fn(&QueueItemRecord) -> QueueItemOutcome,
    now: &WireInstant,
) -> Result<RunWriteCompanions, SessionEventDraftError> {
    // A run's own opening ends with the rest, since the Stop ends the run it opens.
    let outcomes: Vec<QueueItemOutcome> = items.iter().map(outcome_of).collect();
    let returned: Vec<&QueueItemRecord> = items
        .iter()
        .zip(&outcomes)
        .filter(|(_, outcome)| **outcome == QueueItemOutcome::Canceled)
        .map(|(item, _)| item)
        .collect();
    let mut companions = outcome_companions(items.iter().zip(&outcomes), now)?;
    if let Some(session_id) = returned.first().map(|item| item.session_id) {
        let messages: Vec<_> = returned
            .iter()
            .filter_map(|item| item.body.as_message())
            .collect();
        companions
            .statements
            .extend(returned_messages_statement(&session_id, &messages, now));
    }
    Ok(companions)
}

// How a returned `item` ends: a lead message is canceled, going back into the draft whole; a
// helper's message, a review, a compaction or a plan message ends not delivered, since no composer
// holds it.
fn returned_message_outcome(item: &QueueItemRecord) -> QueueItemOutcome {
    match &item.body {
        QueueItemBody::Message(_) if is_lead_message(item) && item.person_message().is_some() => {
            QueueItemOutcome::Canceled
        }
        QueueItemBody::Message(_)
        | QueueItemBody::Review { .. }
        | QueueItemBody::Compaction {}
        | QueueItemBody::PlanMessage { .. } => {
            failed_delivery(QueueItemDeliveryFailureCause::RunStopped, None)
        }
    }
}

// The refusal `cause` is: as a driver raised it, as the queue carries a driver's failure, or on
// its own; `None` for any other. Each wrapper passes its source on past the refusal, so it is read
// here.
fn refusal_of<'cause>(cause: &'cause (dyn Error + 'static)) -> Option<&'cause DomainError> {
    match cause.downcast_ref::<QueueError>() {
        Some(QueueError::Driver(DriverError::Refused(refusal))) => Some(&**refusal),
        Some(QueueError::Refused(refusal)) => Some(refusal),
        Some(_) => None,
        None => match cause.downcast_ref::<DriverError>() {
            Some(DriverError::Refused(refusal)) => Some(&**refusal),
            Some(_) => None,
            None => cause.downcast_ref::<DomainError>(),
        },
    }
}

// The provider's limit and the message's length a `session.message.tooLarge` refusal carries,
// where `cause` is that refusal; `None` for any other.
fn too_large_length(cause: &(dyn Error + 'static)) -> Option<SessionMessageTooLargeDetails> {
    let refusal = refusal_of(cause)?;
    if refusal.code != RefusalCode::SessionMessageTooLarge {
        return None;
    }
    let detail = Value::Object(refusal.detail.as_deref().cloned().unwrap_or_default());
    match serde_json::from_value(detail) {
        Ok(length) => Some(length),
        Err(error) => {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "a too-large refusal carried no limit and length, so its message reads not \
                 delivered"
            );
            None
        }
    }
}
