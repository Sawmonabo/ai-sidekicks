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
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord, QueueMessageBody};

use crate::delivery::state::DeliveryState;

/// A lead item beside the steer payload that carries it.
pub(crate) struct LeadHand {
    /// The item.
    pub(super) item: QueueItemRecord,
    /// The steer's payload.
    pub(super) payload: SteerPayload,
}

impl LeadHand {
    /// The hand of `item` at `rank`: a lead message whose message `is_handed` accepts, or, for
    /// after the turn, a review of the working tree or the branch, which the turn the provider then
    /// starts runs as its own run; `None` for a review of the staged set, which
    /// runs in a process of its own, any other review, a compaction or a plan message.
    pub(crate) fn of(
        item: QueueItemRecord,
        rank: SteerRank,
        is_handed: impl FnOnce(&QueueMessageBody) -> bool,
    ) -> Option<Self> {
        let opening = match &item.body {
            QueueItemBody::Message(message) if is_handed(message) => RunOpeningItem::Message {
                content: message.provider_words().clone(),
                attachments: message.attachment_ids(),
                skills: message.skills.clone().unwrap_or_default(),
            },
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
            LeadHand::of(item, SteerRank::AfterTurn, is_after_turn_message)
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
            hands.extend(LeadHand::of(item, rank, |_| true));
            continue;
        }
        // Never pass an earlier compaction or a message reserved for the next turn.
        if !is_order_kept || state.hand_of(&item.id).is_some() {
            continue;
        }
        if let QueueItemBody::PlanMessage {
            plan_message, text, ..
        } = &item.body
            && plan_message.kind == PlanMessageKind::Build
            && handing.hands_at == moment
            && handing.hands_plan_at == PlanHandMoment::DuringBuild
        {
            let payload = SteerPayload {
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
            .then(|| LeadHand::of(item, SteerRank::AfterTurn, |_| false))
            .flatten();
        match review {
            Some(review) => hands.push(review),
            None => is_order_kept = false,
        }
    }
    hands
}

// Whether a hand can send `message` for after the turn: one answering a question, or setting a
// speed or a workspace that only a turn it opens reads, goes as a turn of its own.
pub(super) fn is_after_turn_message(message: &QueueMessageBody) -> bool {
    message.output_speed_for_turn.is_none()
        && message.workspace_id.is_none()
        && message.answers_question_id.is_none()
}
