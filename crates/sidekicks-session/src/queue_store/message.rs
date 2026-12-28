//! The message a queue item carries and how the provider receives it.

use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::run::queue::{MessageContent, MessageText};
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::outbound_text::OutboundTextOrigin;

use super::QueueMessageBody;

impl QueueMessageBody {
    /// A text-only opening or steer with no session changes.
    pub fn words(content: MessageContent) -> Self {
        Self {
            content: content.into(),
            mentions: Vec::new(),
            file_mentions: Vec::new(),
            agent_picks: Vec::new(),
            followup: None,
            bridge_task: None,
            agent_message: None,
            quota: None,
            attachments: None,
            skill_picks: None,
            answers_question_id: None,
            picked_labels: None,
            output_speed_for_turn: None,
            workspace_id: None,
        }
    }

    /// The ids of the message's files in staging order, none when it carries none.
    pub fn attachment_ids(&self) -> Vec<ArtifactId> {
        self.attachments
            .as_ref()
            .map_or_default(|attachments| attachments.0.clone())
    }

    /// A new run stores the grant with its task. A steer carries it on the route.
    pub fn bridge_grant(&self) -> Option<&BridgeGrant> {
        self.bridge_task
            .as_ref()
            .and_then(|task| task.grant.as_deref())
            .or_else(|| self.agent_message.as_ref()?.grant.as_deref())
    }

    /// Keep agent messages and app continuations distinct from the person's own input.
    pub fn provider_origin(&self) -> OutboundTextOrigin {
        if self.agent_message.is_some() || self.quota.is_some() {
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
