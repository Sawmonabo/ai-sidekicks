//! A hand sends a person's message at the rank the provider reads it, a build instruction into
//! a compatible turn, or a review behind the running turn, in the queue's order.

use std::borrow::Borrow;

use sidekicks_contracts::run::queue::PlanMessageKind;
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::message_handing::{
    HandMoment, MessageHanding, NextTurnHandMoment, PlanHandMoment,
};
use sidekicks_provider::driver::run_control::{SteerPayload, SteerRank};
use sidekicks_session::queue_store::plan_message::PlanPrompt;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord, QueueMessageBody};

use crate::delivery::state::DeliveryState;

/// A lead item beside the steer payload that carries it.
pub(crate) struct LeadHand {
    /// The item.
    pub(super) item: QueueItemRecord,
    /// The steer's payload.
    pub(super) payload: SteerPayload,
}

/// Only a run opening carries a turn speed. Even explicit Standard can differ
/// from the level of the active turn.
pub(crate) fn needs_speed_opening(item: &QueueItemRecord) -> bool {
    item.body
        .as_message()
        .is_some_and(|message| message.output_speed_for_turn.is_some())
}

impl LeadHand {
    /// A steer can carry ordinary messages and, after a turn, a review of the working tree or branch.
    /// A question answer or workspace choice needs its own opening for after-turn delivery.
    pub(crate) fn of(item: QueueItemRecord, rank: SteerRank) -> Option<Self> {
        if needs_speed_opening(&item) || item.body.is_quota_continuation() {
            return None;
        }
        let opening = match &item.body {
            QueueItemBody::Message(message)
                if rank != SteerRank::AfterTurn
                    || (message.workspace_id.is_none()
                        && message.answers_question_id.is_none()) =>
            {
                RunOpeningItem::Message {
                    content: message.provider_words(),
                    attachments: message.attachment_ids(),
                    skills: message.skill_picks.clone().unwrap_or_default(),
                }
            }
            QueueItemBody::Review { target }
                if rank == SteerRank::AfterTurn && *target != SessionReviewTarget::Staged =>
            {
                RunOpeningItem::Review { target: *target }
            }
            QueueItemBody::Message(_)
            | QueueItemBody::Review { .. }
            | QueueItemBody::Compaction {}
            | QueueItemBody::PlanMessage { .. } => return None,
        };
        let payload = SteerPayload {
            origin: item.body.as_message().map_or(
                sidekicks_provider::outbound_text::OutboundTextOrigin::HumanText,
                QueueMessageBody::provider_origin,
            ),
            item: opening,
            expected_turn_id: None,
            requires_build: false,
            rank,
        };
        Some(Self { item, payload })
    }
}

impl Borrow<QueueItemRecord> for LeadHand {
    fn borrow(&self) -> &QueueItemRecord {
        &self.item
    }
}

// The hands for after the turn among `lead_waiting`, in the queue's order, each a turn of its own
// for a review: only those ahead of the first item that goes as a turn of its own on no hand, a
// review of the staged set, a plan message, a compaction or a message kept for the next turn,
// since that one runs first.
pub(super) fn after_turn_hands(
    lead_waiting: Vec<QueueItemRecord>,
    state: &DeliveryState,
) -> Vec<LeadHand> {
    lead_waiting
        .into_iter()
        .map_while(|item| {
            if state.next_turn_runs.contains_key(&item.id) {
                return None;
            }
            LeadHand::of(item, SteerRank::AfterTurn)
        })
        .collect()
}

// A build instruction or a review only joins the hand once everything ahead of it has a place.
// A helper can trigger a hand ahead of the lead's tool boundary, so check the actual moment too.
pub(super) fn now_and_reviews_behind_turn(
    lead_waiting: Vec<QueueItemRecord>,
    rank: SteerRank,
    handing: MessageHanding,
    moment: HandMoment,
    state: &DeliveryState,
) -> Vec<LeadHand> {
    let mut is_order_kept = true;
    let mut hands = Vec::new();
    for item in lead_waiting {
        is_order_kept &= !state.next_turn_runs.contains_key(&item.id);
        if item.body.as_message().is_some() {
            // Nothing behind a turn-speed choice can pass it into the current turn.
            let Some(hand) = LeadHand::of(item, rank) else {
                break;
            };
            hands.push(hand);
            continue;
        }
        // Never pass an earlier compaction or a message reserved for the next turn.
        if !is_order_kept || state.hand_of(&item.id).is_some() {
            continue;
        }
        if let QueueItemBody::PlanMessage {
            plan_message,
            text: PlanPrompt::Build(text),
            ..
        } = &item.body
            && plan_message.kind == PlanMessageKind::Build
            && handing.hands_at == moment
            && handing.hands_plan_at == PlanHandMoment::DuringBuild
        {
            let payload = SteerPayload {
                origin: sidekicks_provider::outbound_text::OutboundTextOrigin::HumanText,
                item: RunOpeningItem::Message {
                    content: text.clone().into(),
                    attachments: Vec::new(),
                    skills: Vec::new(),
                },
                expected_turn_id: None,
                requires_build: true,
                rank: SteerRank::NextStep,
            };
            hands.push(LeadHand { item, payload });
            continue;
        }
        let review = (handing.hands_next_turn_at == NextTurnHandMoment::DuringTurn)
            .then(|| LeadHand::of(item, SteerRank::AfterTurn))
            .flatten();
        match review {
            Some(review) => hands.push(review),
            None => is_order_kept = false,
        }
    }
    hands
}
