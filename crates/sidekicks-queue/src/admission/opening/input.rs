//! Build a driver opening from its queued item or a daemon prompt.

use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_session::queue_store::plan_message::PlanPrompt;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemRecord, QueueMessageBody};

use super::{DriverOpening, OpeningItem};

impl DriverOpening {
    /// Give the prompt its own delivery identity, never the first waiting item's.
    pub(in crate::admission) fn for_initial_prompt(content: MessageText) -> Self {
        Self {
            item: OpeningItem::InitialPrompt(content),
            ..Self::for_brief()
        }
    }

    /// A brief sent alone has the daemon's own message id and no words from the person.
    pub(in crate::admission) fn for_brief() -> Self {
        Self {
            quota: false,
            followup: None,
            grant: None,
            id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id"),
            origin: OutboundTextOrigin::HumanText,
            item: OpeningItem::Ready(RunOpeningItem::Message {
                content: MessageText::new(String::new()).expect("an empty message has no NUL"),
                attachments: Vec::new(),
                skills: Vec::new(),
            }),
            output_speed_for_turn: None,
            workspace_id: None,
        }
    }

    /// `opening` as the driver is handed it; `None` for a compaction, which runs before any turn
    /// opens.
    pub(in crate::admission) fn of(opening: &QueueItemRecord) -> Option<Self> {
        let item = match &opening.body {
            QueueItemBody::Message(message) => return Some(Self::of_message(opening.id, message)),
            QueueItemBody::Review { target } => {
                OpeningItem::Ready(RunOpeningItem::Review { target: *target })
            }
            QueueItemBody::Compaction {} => return None,
            QueueItemBody::PlanMessage {
                text: PlanPrompt::Build(words),
                ..
            } if !opening.body.is_hand_off_seed() => OpeningItem::Ready(RunOpeningItem::Message {
                attachments: Vec::new(),
                skills: Vec::new(),
                content: words.clone().into(),
            }),
            QueueItemBody::PlanMessage {
                plan_message, text, ..
            } => OpeningItem::Seed(plan_message.clone(), text.clone()),
        };
        Some(Self {
            id: opening.id,
            quota: false,
            followup: None,
            grant: None,
            origin: OutboundTextOrigin::HumanText,
            item,
            output_speed_for_turn: None,
            workspace_id: None,
        })
    }

    /// The person's message `message`, the item `id`, as the driver is handed it: its words with
    /// its files and skill picks, and the turn's own output speed and repository, which ride a
    /// message only.
    pub(in crate::admission) fn of_message(id: QueueItemId, message: &QueueMessageBody) -> Self {
        Self {
            id,
            quota: message.quota.is_some(),
            followup: message.followup.clone(),
            origin: message.provider_origin(),
            grant: message.bridge_grant().cloned().map(Box::new),
            item: OpeningItem::Ready(RunOpeningItem::Message {
                attachments: message.attachment_ids(),
                skills: message.skill_picks.clone().unwrap_or_default(),
                content: message.provider_words(),
            }),
            output_speed_for_turn: message.output_speed_for_turn.clone(),
            workspace_id: message.workspace_id,
        }
    }
}
