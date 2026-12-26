//! Messages for helpers running inside their parent's provider process. A hook can carry words
//! but no queue ids, so the driver keeps the ids through the hook's answer.

use super::agent_run::AgentSettings;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::port::agent_tree_lookup::AgentTreeHelper;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, ToolName};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemId};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;

use super::attachments::{AttachmentResolver, compose_message_text, resolve_message_attachments};
use super::contract::error::DriverError;
use super::ports::MessageTakenListener;
use super::run_control::{SteerRank, WaitingMessage};

/// Starts a helper on another provider or gives it a new task.
pub const AGENT_RUN: &str = "agent_run";
/// Sends a message to an open conversation.
pub const AGENT_MESSAGE: &str = "agent_message";
/// Waits for a helper's answer.
pub const AGENT_WAIT: &str = "agent_wait";
/// Interrupts a helper's current task.
pub const AGENT_STOP: &str = "agent_stop";
/// Ends a helper's conversation.
pub const AGENT_CLOSE: &str = "agent_close";
/// Lists open conversations.
pub const AGENT_LIST: &str = "agent_list";

/// Calls one of the tools wired into a workflow step, including its team members.
pub const WORKFLOW_TOOL: &str = "workflow_tool";

/// The verbs through which one provider runs agents on another.
pub const BRIDGE_TOOLS: [&str; 6] = [
    AGENT_RUN,
    AGENT_MESSAGE,
    AGENT_WAIT,
    AGENT_STOP,
    AGENT_CLOSE,
    AGENT_LIST,
];

/// The tools a caller can use on another provider, and the agents its provider lists by name.
#[derive(Default)]
pub struct BridgeListing {
    /// Only an unrestricted agent can take new tools from a page it opens.
    pub allows_page_tools: bool,
    /// Names of the verbs admitted for this conversation.
    pub offered: Vec<&'static str>,
    /// Session tools this connection can list and call.
    pub callbacks: Vec<String>,
    /// One run's own targets and argument schema, absent outside a workflow.
    pub workflow: Option<SessionCallbackTool>,
    /// When the caller picks agents by name, the list to append to the name field.
    pub agents: Option<Arc<str>>,
}

impl BridgeListing {
    /// Lists only a connection's admitted tools, including none if registration failed.
    pub fn from_admission(
        admission: &crate::callback_tools::host::CallbackToolAdmission,
        agents: Option<Arc<str>>,
    ) -> Self {
        use crate::callback_tools::host::CallbackToolAdmission;
        match admission {
            CallbackToolAdmission::Admitted { tools } => Self::for_spawn(tools, None, agents),
            CallbackToolAdmission::Withheld { .. } => Self::default(),
        }
    }

    /// Applies the caller's saved tool list to the tools the daemon offered.
    pub fn for_spawn(
        tools: &[SessionCallbackTool],
        caller: Option<&AgentSettings>,
        agents: Option<Arc<str>>,
    ) -> Self {
        let allowed = |tool: &&SessionCallbackTool| {
            caller.is_none_or(|caller| caller.allows_callback(&tool.name))
        };
        let callbacks: Vec<_> = tools
            .iter()
            .filter(allowed)
            .map(|tool| tool.name.clone())
            .collect();
        let offered = BRIDGE_TOOLS
            .into_iter()
            .filter(|name| callbacks.iter().any(|tool| tool.as_str() == *name))
            .collect();
        let workflow = tools
            .iter()
            .filter(allowed)
            .find(|tool| tool.name == WORKFLOW_TOOL)
            .cloned();
        Self {
            allows_page_tools: !callbacks.is_empty()
                && caller.is_none_or(|agent| agent.tool_allowlist.is_none()),
            offered,
            callbacks,
            workflow,
            agents,
        }
    }
}

/// The TOML role fields used by the native pack and by a declared role.
/// A standalone definition requires both texts. A declaration can supply
/// missing metadata and a fallback name when it references a file.
#[derive(serde::Deserialize)]
pub struct AgentRoleFile<Name, Text, Nicknames = serde::de::IgnoredAny> {
    /// The role's own name takes priority over an external name.
    pub name: Option<Name>,
    /// The only text available for a plan description.
    pub description: Text,
    /// Content for a helper launch, never for a plan.
    pub developer_instructions: Text,
    /// The provider checks names in a declared file. The pack does not project them.
    pub nickname_candidates: Option<Nicknames>,
    /// An optional native model.
    pub model: Option<ProviderToken>,
    /// The model's effort.
    pub model_reasoning_effort: Option<ProviderToken>,
}

/// A saved agent a session can call on another provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackAgent {
    /// The provider-qualified identifier the model uses.
    pub name: String,
    /// The original saved name, before qualification.
    pub display_name: String,
    /// The agent's own description.
    pub description: String,
    /// The definition to resolve at invocation.
    pub definition_id: AgentDefinitionId,
    /// The provider that runs this agent.
    pub provider: ProviderId,
    /// The provider's name as it appears in the model's instructions.
    pub provider_display_name: String,
}

/// How a provider reaches a helper after an interruption or the end of its turn.
pub trait NativeHelpers {
    /// Whether native memory preserves all of this helper's tool restrictions.
    fn uses_native_helper_memory(&self, _tools: Option<&[ToolName]>) -> bool {
        false
    }

    /// Whether the provider still holds this run for a message that will release it.
    fn has_held_helper(&self, run_id: RunId) -> bool;

    /// Whether even a running helper needs its lead to send the message.
    fn needs_helper_followup(&self, _run_id: RunId) -> bool {
        false
    }

    /// Asks the lead to send the person's words to the same helper on its next turn.
    fn helper_followup(
        &self,
        subagent_id: &SubagentId,
        provider_path: Option<&str>,
        content: &MessageContent,
    ) -> MessageContent;
}

#[cfg(any(test, feature = "test-support"))]
impl NativeHelpers for super::contract::MockProviderDriver {
    fn has_held_helper(&self, _run_id: RunId) -> bool {
        false
    }

    fn helper_followup(
        &self,
        _subagent_id: &SubagentId,
        _provider_path: Option<&str>,
        content: &MessageContent,
    ) -> MessageContent {
        content.clone()
    }
}

/// The lead must forward the person's words unchanged, using the provider's own addressing.
pub fn compose_helper_followup(instruction: &str, content: &MessageContent) -> MessageContent {
    MessageContent::new(format!(
        "{instruction} Send this message verbatim:\n\n{}",
        content.as_str()
    ))
    .expect("an instruction and a checked message are nonempty text")
}

/// A side question cannot wake a helper the person stopped, even where the lead could.
pub fn side_question_denial(helper: &AgentTreeHelper) -> Option<String> {
    (helper.own_run_state == RunState::Interrupted
        || helper.own_run_stop_trigger == Some(StopTrigger::StopAll))
    .then(|| "The person stopped this agent. Do not restart it from a side question.".to_owned())
}

/// One message awaiting a hook answer. A driver's own narration has no queue item.
#[derive(Debug)]
pub struct HelperMessage {
    id: Option<QueueItemId>,
    words: String,
}

impl HelperMessage {
    /// Resolves files before a hook takes the message. A failed read leaves the message unsent.
    pub async fn resolve(
        resolver: &dyn AttachmentResolver,
        session_id: &SessionId,
        message: WaitingMessage,
    ) -> Result<Self, DriverError> {
        let files = resolve_message_attachments(resolver, session_id, &message.attachments)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        let mut words = compose_message_text(message.content.as_str(), &files);
        for skill in message.skills {
            write!(
                words,
                "\n\nSkill {} at {}",
                skill.name.as_str(),
                skill.path.as_str()
            )
            .expect("writing a string is infallible");
        }
        Ok(Self {
            id: Some(message.id),
            words,
        })
    }

    /// The driver's own words for the helper.
    pub fn narration(words: String) -> Self {
        Self { id: None, words }
    }
}

/// The words awaiting one helper's next hook, in delivery order.
#[derive(Debug)]
pub struct HelperMessages {
    /// The session to settle the messages in.
    pub session_id: SessionId,
    /// The helper's own run, so a later turn never takes an earlier turn's messages.
    pub run_id: RunId,
    messages: Vec<HelperMessage>,
}

impl HelperMessages {
    /// Starts a collection for one run of the helper.
    pub fn new(session_id: SessionId, run_id: RunId) -> Self {
        Self {
            session_id,
            run_id,
            messages: Vec::new(),
        }
    }

    /// Keeps a message once, moving it ahead of the others for Send now.
    pub fn push(&mut self, message: HelperMessage, rank: SteerRank) {
        if let Some(id) = &message.id {
            self.withdraw(id);
        }
        if rank == SteerRank::Priority {
            self.messages.insert(0, message);
        } else {
            self.messages.push(message);
        }
    }

    /// Takes a message back if no hook has claimed it yet.
    pub fn withdraw(&mut self, id: &QueueItemId) -> bool {
        let Some(index) = self
            .messages
            .iter()
            .position(|message| message.id.as_ref() == Some(id))
        else {
            return false;
        };
        self.messages.remove(index);
        true
    }

    /// The words to put in the hook answer, or none when every item was withdrawn.
    pub fn words(&self) -> Option<String> {
        (!self.messages.is_empty()).then(|| {
            self.messages
                .iter()
                .map(|message| message.words.as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
    }

    /// Settles the queue items once the provider's hook took their words.
    pub fn report_taken(&self, listener: &dyn MessageTakenListener) {
        for id in self
            .messages
            .iter()
            .filter_map(|message| message.id.as_ref())
        {
            listener.message_taken(self.session_id, &id.to_string(), self.run_id);
        }
    }
}
