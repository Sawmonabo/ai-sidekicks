//! The private prompt on a plan message and the predicate that finds its queue item.

use std::path::Path;
use std::sync::LazyLock;

use rusqlite::{OptionalExtension, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{
    MessageContent, MessageText, PlanMessage, PlanMessageKind, QueueItemState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::domain_error::DomainError;

use super::{COLUMNS, QUEUE_ORDER, QueueItemReader, QueueItemRecord, record_of};
use crate::create::hand_off::SessionHandOff;

/// Queue only the prepared instruction. A restored data folder or a guest mount
/// can move between attempts. Resolve the transcript pointer at delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum PlanPrompt {
    /// Build in the current conversation.
    Build(MessageContent),
    /// Start a fresh conversation with the prepared plan.
    Seed {
        /// The plan as sent to the destination.
        markdown: SeedMarkdown,
    },
}

/// The provider-ready Markdown on a queued seed. A crossing can omit entire lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum SeedMarkdown {
    /// The original plan, apart from the whitespace before the pointer.
    Original(MessageText),
    /// The plan after removing the writer's provider-specific instructions.
    Crossing(MessageText),
}

impl SeedMarkdown {
    /// Add the receiving provider's current path after the prepared text. Reject
    /// invalid transcript paths instead of altering the queued plan on a retry.
    pub fn provider_words(&self, transcript_file: &Path) -> Result<MessageText, TextError> {
        let (Self::Original(plan) | Self::Crossing(plan)) = self;
        let pointer = MessageContent::new(format!(
            "If you need specific details from the planning conversation \
             (like exact code snippets, error messages, or content you generated), read its whole \
             transcript, one plain file at `{}`, with your file tools.",
            transcript_file.display(),
        ))?;
        MessageText::new(format!(
            "Implement the following plan:\n\n{}\n\n{}",
            plan.as_str(),
            pointer.as_str()
        ))
    }
}

/// Refuse a first send or a later opening that would redirect a hand-off's seed.
/// A model or login change on the same provider keeps the prepared Markdown valid.
pub fn require_seed_destination(
    hand_off: Option<&SessionHandOff>,
    seed: &PlanMessage,
    provider: &ProviderId,
) -> Result<(), DomainError> {
    let Some(record) = hand_off.filter(|record| {
        seed.kind == PlanMessageKind::Seed
            && seed.plan_id == record.plan_id
            && seed.source_session_id == Some(record.planning_session_id)
            && seed.seed_artifact_id.is_some()
    }) else {
        return Err(DomainError::new(
            "This session can no longer receive the plan.",
            RefusalCode::SessionChangeRefused,
        ));
    };
    if *provider == record.lead.selected().provider_name {
        return Ok(());
    }
    Err(DomainError::new(
        "Switch back to the provider chosen for this plan and try again.",
        RefusalCode::SessionChangeRefused,
    ))
}

/// SQL true for the `queue_items` row aliased `item` that is the lead's plan message of the plan
/// `plan_id_sql` names and of the kind `kind_sql` names, both SQL expressions; the caller matches
/// the session and the state.
pub fn plan_message_item_sql(item: &str, plan_id_sql: &str, kind_sql: &str) -> String {
    format!(
        "{item}.child_handle IS NULL
    AND json_extract({item}.payload, '$.kind') = 'planMessage'
    AND json_extract({item}.payload, '$.planMessage.planId') = {plan_id_sql}
    AND json_extract({item}.payload, '$.planMessage.kind') = {kind_sql}"
    )
}

// The lead's plan message of one plan and kind that a retry has not superseded; a retry
// supersedes the item it sends again, so at most one such item stands.
static SELECT_PLAN_MESSAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {COLUMNS} FROM queue_items AS item
  WHERE item.session_id = @session_id AND {} AND item.state <> '{}'
  {QUEUE_ORDER} LIMIT 1",
        plan_message_item_sql("item", "@plan_id", "@kind"),
        <&'static str>::from(QueueItemState::Superseded)
    )
});

impl QueueItemReader<'_> {
    /// The session's plan message of `kind` for `plan_id` that no retry superseded, whatever key
    /// it was sent under, or `None`.
    pub fn get_plan_message(
        &self,
        session_id: &SessionId,
        plan_id: &PlanId,
        kind: PlanMessageKind,
    ) -> rusqlite::Result<Option<QueueItemRecord>> {
        self.reader
            .prepare_cached(&SELECT_PLAN_MESSAGE_SQL)?
            .query_row(
                named_params! {
                    "@session_id": session_id.text().as_str(),
                    "@plan_id": plan_id.text().as_str(),
                    "@kind": <&'static str>::from(kind),
                },
                record_of,
            )
            .optional()
    }
}
