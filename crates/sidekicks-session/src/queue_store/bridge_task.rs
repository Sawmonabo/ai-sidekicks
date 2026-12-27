//! The choices a calling agent attached to one run's opening.

use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId, QueueItemState, QueuedAgentPick};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::native_helpers::PackAgent;
use sidekicks_provider::outbound_text::OutboundTextOrigin;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::stored_column::text_column;

use super::{QUEUE_ORDER, QueueItemReader, QueueMessageBody};
use crate::run::read::read_run_provider;

// Only the first input to this root run can select a destination. Its child's
// immutable opening spends that selection, even after the handle has closed.
static SELECT_AGENT_PICK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, json_extract(payload, '$.agentPicks') FROM (
           SELECT id, payload, device_id, state FROM queue_items
            WHERE session_id = ?1 AND target_run_id = ?2 AND child_handle IS NULL
              AND state IN ({states})
            {QUEUE_ORDER} LIMIT 1
         ) WHERE device_id IS NOT NULL AND state = '{admitted}'
           AND json_type(payload, '$.agentPicks') = 'array'
           AND EXISTS (SELECT 1 FROM runs WHERE session_id = ?1 AND run_id = ?2
                         AND parent_run_id IS NULL)
           AND NOT EXISTS (
             SELECT 1 FROM session_events WHERE session_id = ?1 AND type = '{queued}'
               AND json_extract(payload, '$.parentRunId') = ?2
               AND json_extract(payload,
                   '$.resolvedAgent.resolvedConfiguration.resolvedFromDefinitionId') = ?3
               AND json_extract(payload, '$.resolvedAgent.binding.providerName') = ?4
           )",
        states = sql_list_of(
            [QueueItemState::Queued, QueueItemState::Admitted].map(<&'static str>::from)
        ),
        admitted = <&'static str>::from(QueueItemState::Admitted),
        queued = SessionEventType::AgentRunQueued.as_str(),
    )
});

static SELECT_BRIDGE_TASK: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(payload, '$.bridgeTask') FROM queue_items
         WHERE session_id = ?1 AND target_run_id = ?2 AND state IN ({})
           AND json_type(payload, '$.bridgeTask') IS NOT NULL
         {QUEUE_ORDER} LIMIT 1",
        sql_list_of([QueueItemState::Queued, QueueItemState::Admitted].map(<&'static str>::from))
    )
});

/// The calling agent's choices for one task. The opening keeps them across a daemon restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BridgeTask {
    /// Model for this task alone.
    pub model: Option<ProviderToken>,
    /// Reasoning effort for this task alone.
    pub effort: Option<ProviderToken>,
    /// The provider's schema for the final answer.
    pub output_schema: Option<serde_json::Map<String, serde_json::Value>>,
    /// The tool registrations approved for this opening and any restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant: Option<Box<BridgeGrant>>,
    /// A previous task on the same conversation which must finish first.
    pub after_run_id: Option<RunId>,
}

impl BridgeTask {
    /// Applies just this run's explicit choices, leaving provider defaults intact.
    pub fn apply_to(&self, binding: &mut AgentProviderBinding) {
        if let Some(model) = &self.model {
            binding.model_id.clone_from(model);
        }
        if let Some(effort) = &self.effort {
            binding.effort = Some(effort.clone());
        }
    }
}

/// The identities checked at admission, independent of the recipient's parent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentMessageRoute {
    /// The turn making this call.
    pub sender_run_id: RunId,
    /// Its conversation, also the address for an explicit reply.
    pub sender: ChildHandle,
    /// The selected conversation, including a helper's individual handle.
    pub recipient: ChildHandle,
    /// The tool registrations approved when this steer was queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant: Option<Box<BridgeGrant>>,
}

impl AgentMessageRoute {
    /// A retry returns the original receipt without refreshing its grant.
    pub fn same_address(&self, other: &Self) -> bool {
        self.sender_run_id == other.sender_run_id
            && self.sender == other.sender
            && self.recipient == other.recipient
    }
}

impl QueueMessageBody {
    /// A new run stores the grant with its task. A steer carries it on the route.
    pub fn bridge_grant(&self) -> Option<&BridgeGrant> {
        self.bridge_task
            .as_ref()
            .and_then(|task| task.grant.as_deref())
            .or_else(|| self.agent_message.as_ref()?.grant.as_deref())
    }

    /// An agent's words arrive in a daemon-composed envelope, never a person's input.
    pub fn provider_origin(&self) -> OutboundTextOrigin {
        if self.agent_message.is_some() {
            OutboundTextOrigin::SystemNarration
        } else {
            OutboundTextOrigin::HumanText
        }
    }

    /// The words the provider takes, including a follow-up's routing instruction.
    pub fn provider_words(&self) -> MessageText {
        if let Some(route) = &self.agent_message {
            return MessageText::new(format!(
                "Message from an agent (agent_message recipient for replies: {}).\n\n{}",
                route.sender.as_str(),
                self.content.as_str(),
            ))
            .expect("a daemon handle and message are NUL-free");
        }
        self.followup
            .as_ref()
            .map_or(&self.content, |followup| &followup.instruction)
            .clone()
    }
}

impl QueueItemReader<'_> {
    /// A person's unused choice, rechecked under the queue's session lock
    /// before a child is admitted. No child can use the parent's opening.
    pub fn available_agent_pick(
        &self,
        session: SessionId,
        caller: RunId,
        agent: &PackAgent,
    ) -> rusqlite::Result<Option<QueueItemId>> {
        let selection = self
            .reader
            .prepare_cached(&SELECT_AGENT_PICK)?
            .query_row(
                [
                    session.to_string(),
                    caller.to_string(),
                    agent.definition_id.to_string(),
                    agent.provider.to_string(),
                ],
                |row| {
                    Ok((
                        text_column(row, 0, |text| QueueItemId::new(&text))?,
                        text_column(row, 1, |text| {
                            serde_json::from_str::<Vec<QueuedAgentPick>>(&text)
                        })?,
                    ))
                },
            )
            .optional()?;
        let Some((opening, picks)) = selection else {
            return Ok(None);
        };
        let Some(owner) = read_run_provider(self.reader, &caller)? else {
            return Ok(None);
        };
        Ok(picks
            .iter()
            .any(|pick| pick.caller_provider == owner.provider && agent.matches_pick(pick))
            .then_some(opening))
    }

    /// Reads this run's task even after the provider took its opening. Fails on a damaged row.
    pub fn bridge_task(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> rusqlite::Result<Option<BridgeTask>> {
        self.reader
            .prepare_cached(&SELECT_BRIDGE_TASK)?
            .query_row(
                [session_id.text().as_str(), run_id.text().as_str()],
                |row| text_column(row, 0, |text| serde_json::from_str(&text)),
            )
            .optional()
    }
}
