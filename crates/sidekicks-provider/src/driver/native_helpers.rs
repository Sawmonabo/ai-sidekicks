//! Messages for helpers running inside their parent's provider process. A hook can carry words
//! but no queue ids, so the driver keeps the ids through the hook's answer.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentDefinitionOrigin, AgentId, AgentNativeAccess, AgentNativeRole, ToolName,
};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_DESCRIPTION_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemId, QueuedAgentPick};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use super::agent_tools::AgentToolTarget;
use super::attachments::{AttachmentResolver, compose_message_text, resolve_message_attachments};
use super::callback_tool::BridgeGrant;
use super::contract::error::DriverError;
use super::ports::{MessageReceipt, MessageTakenListener};
use super::run_control::{SteerRank, WaitingMessage};
use crate::outbound_text::OutboundTextOrigin;
use crate::port::agent_tree_lookup::AgentTreeHelper;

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
            CallbackToolAdmission::Admitted { tools } => {
                Self::for_spawn(tools, |_| true, true, || agents)
            }
            CallbackToolAdmission::Withheld { .. } => Self::default(),
        }
    }

    /// Applies the caller's saved tool list to the tools the daemon offered.
    pub fn for_spawn(
        tools: &[SessionCallbackTool],
        allows: impl Fn(&str) -> bool,
        allows_page_tools: bool,
        agents: impl FnOnce() -> Option<Arc<str>>,
    ) -> Self {
        let allowed = |tool: &&SessionCallbackTool| allows(&tool.name);
        let callbacks: Vec<_> = tools
            .iter()
            .filter(allowed)
            .map(|tool| tool.name.clone())
            .collect();
        let workflow = tools
            .iter()
            .filter(allowed)
            .find(|tool| tool.name == WORKFLOW_TOOL)
            .cloned();
        Self {
            allows_page_tools: !callbacks.is_empty() && allows_page_tools,
            agents: callbacks
                .iter()
                .any(|name| name == AGENT_RUN)
                .then(agents)
                .flatten(),
            callbacks,
            workflow,
        }
    }
}

/// Fields a provider applies to a helper in its own process. Never forward arbitrary
/// front matter, in particular a permission mode or an unrecognized grant.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperBehavior {
    /// Skills loaded into this helper alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Whether the helper runs without blocking its parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    /// The provider's worktree setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    /// A helper may lower the parent's compaction threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_window: Option<SafeInt<1>>,
    /// Whether to leave personal and project instructions out of this helper.
    #[serde(skip_serializing_if = "Option::is_none", rename = "omitClaudeMd")]
    pub omit_claude_md: Option<bool>,
    /// The provider uses this only when it selects the definition as the main agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_prompt: Option<String>,
    /// The provider's critical reminder.
    #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "criticalSystemReminder_EXPERIMENTAL"
    )]
    pub critical_reminder: Option<String>,
    /// Observers attached to the helper by its provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    /// The supplement to each observer digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observer_message: Option<String>,
}

/// Nonsecret fields retained through scans, edits and copies of a native agent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeAgentOptions {
    /// Exclusions and limits apply to the source provider only.
    pub access: AgentNativeAccess,
    /// The helper fields, kept separate from shared conversation defaults.
    pub behavior: HelperBehavior,
    /// An explicit inherit bypasses a configured default helper model.
    pub explicit_inherit: bool,
    /// Named server references. The provider resolves them in its own launch context.
    pub servers: Option<Vec<String>>,
    /// Inline commands and credentials are read again from the selected source at launch.
    #[serde(default)]
    pub has_inline_servers: bool,
}

/// One native declaration at handoff. Inline configuration is never logged or persisted.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum HelperServer {
    /// Reference to a configured server.
    Named(String),
    /// Scoped declarations. Only the provider interprets the transport configuration.
    Inline(BTreeMap<String, serde_json::Map<String, serde_json::Value>>),
}

impl std::fmt::Debug for HelperServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HelperServer")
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
    /// The definition revision offered for this invocation.
    pub updated_at: WireInstant,
    /// The source of this definition.
    pub origin: AgentDefinitionOrigin,
    /// The project that owns it, absent for a global definition.
    pub project_id: Option<ProjectId>,
    /// The provider that runs this agent.
    pub provider: ProviderId,
    /// The provider's name as it appears in the model's instructions.
    pub provider_display_name: String,
}

impl PackAgent {
    /// Match the exact binding the person picked, including the then-current spelling.
    pub fn matches_pick(&self, pick: &QueuedAgentPick) -> bool {
        self.definition_id == pick.definition_id
            && self.updated_at == pick.updated_at
            && self.provider == pick.form.target_provider
            && self.name == pick.form.identifier.as_str()
    }

    /// The public fields of the eligible pack, in qualified-name order. The list is
    /// metadata for the tool's agent argument, never a prompt or a delegation grant.
    pub fn listing(agents: &[Self]) -> Arc<str> {
        const MORE: &str = "\nMore subagents are available.";
        const ROLE_PREVIEW: usize = 256;
        if agents.is_empty() {
            return "No saved subagents on other providers are available.".into();
        }
        let mut listing = String::from(
            "Saved subagents on other providers. Use the reference as the agent argument.",
        );
        let mut remaining = PROVIDER_TOOL_DESCRIPTION_MAX_LEN - listing.len() - MORE.len();
        for agent in agents {
            // Quoting keeps a multi-line role from adding entries or changing references.
            let description = agent.description.lines().next().unwrap_or_default();
            let short = cut_to_code_points(description, ROLE_PREVIEW);
            let row = serde_json::json!({
                "reference": agent.name,
                "provider": agent.provider_display_name,
                "name": agent.display_name,
                "description": short,
            })
            .to_string();
            let Some(left) = remaining.checked_sub(row.chars().count() + 1) else {
                listing.push_str(MORE);
                break;
            };
            remaining = left;
            listing.push('\n');
            listing.push_str(&row);
        }
        listing.into()
    }
}

/// The effective meaning of a bare name in an application tool list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortableTool {
    /// A tool the provider supplies itself.
    Builtin,
    /// One of the callbacks offered on this provider.
    Callback,
    /// A configured external server.
    Server,
}

impl super::ProviderDescriptor {
    /// Resolve a name against this binding's actual callbacks. A server cannot shadow either
    /// a built-in or a callback, even if its declaration has the same name.
    pub fn portable_tool(&self, name: &str, is_callback: bool) -> PortableTool {
        if self.built_in_tools.iter().any(|&(own, _)| own == name) {
            PortableTool::Builtin
        } else if is_callback {
            PortableTool::Callback
        } else {
            PortableTool::Server
        }
    }
}

/// The provider's whole-server selector and any equivalent spelling found in native files.
pub struct NativeServerSelector {
    /// Selector to write for a new choice.
    pub selector: String,
    /// An existing spelling to preserve until the choice is removed.
    pub alternate: Option<String>,
}

/// The provider's file spelling and the permission check for that exact spelling.
#[derive(Clone, Copy)]
pub struct NativeCallbackSelector {
    /// The name to store when the callback is selected in a native file.
    pub qualify: fn(&str) -> String,
    /// Whether the native rules grant this qualified name at dispatch.
    pub allows: fn(&AgentNativeAccess, Option<&[ToolName]>, &str) -> bool,
}

impl NativeCallbackSelector {
    /// Resolve the name only when the native list and exclusions admit the callback.
    pub fn select(
        self,
        access: &AgentNativeAccess,
        rules: Option<&[ToolName]>,
        name: &str,
    ) -> Option<String> {
        let qualified = (self.qualify)(name);
        (self.allows)(access, rules, &qualified).then_some(qualified)
    }
}

/// Checks a target against the same live conversation and registration until admission.
pub type PeerToolCheck = Arc<dyn Fn(&AgentToolTarget) -> bool + Send + Sync>;

/// The original native conversation and its last own run. The sender of a
/// discussion message need not be the parent paying for this helper's work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleHelperTarget {
    /// Session owning both conversations.
    pub session_id: SessionId,
    /// The verified owner for a device steer. Peer messages require a live carrier.
    pub direct_owner: Option<AgentId>,
    /// The provider's own recipient.
    pub subagent_id: SubagentId,
    /// The native parent's current run for device input, or the previous
    /// live carrier for an agent's message.
    pub parent: RunId,
    /// Only this run may be continued.
    pub previous: RunId,
    /// The explicit pin, if any. The driver takes the current payer from the carrier.
    pub account_pin: Option<ProviderAccountId>,
}

/// A single send bound to a provider's current conversation.
pub type IdleHelperSend =
    Box<dyn FnOnce(IdleHelperMessage) -> BoxFuture<'static, Result<(), DriverError>> + Send>;

/// Record the result before the provider retires a refused turn.
pub type IdleHelperReceipt =
    Box<dyn FnOnce(MessageReceipt) -> BoxFuture<'static, Result<(), DriverError>> + Send>;

/// Input for a helper that can take a message without going through its lead.
pub struct IdleHelperMessage {
    /// The persisted queue and client input id to confirm on this exact child.
    pub item_id: QueueItemId,
    /// Message with the queue's attribution to the actual sender.
    pub words: String,
    /// Peer tool authority or the device send must still hold at dispatch.
    pub authority: AppendCancellation,
    /// Stop waiting for a late echo when the queue must finish outstanding receipts.
    pub shutdown: CancellationToken,
    /// Claim the opening once the provider has admitted the exact next run.
    pub admit:
        Box<dyn FnOnce(RunId) -> BoxFuture<'static, Result<IdleHelperReceipt, DriverError>> + Send>,
}

/// Provider evidence for the exact conversation before and after a helper cut.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperHistory {
    /// Every turn in the reviewed conversation.
    pub original: Sha256Hex,
    /// Every turn before the first approved removal, including an empty history.
    pub retained: Sha256Hex,
}

/// The owning conversation and the first whole turn outside its agreement.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperRewind {
    /// The session that resumed the helper.
    pub session_id: SessionId,
    /// Its newest run.
    pub run_id: RunId,
    /// The account the conversation was opened on.
    pub account: ProviderAccountId,
    /// The root conversation, never a fallback destination.
    pub root: String,
    /// The provider's helper id.
    pub helper: SubagentId,
    /// Ancestors from immediate parent up to, but excluding, the root.
    pub ancestors: Vec<SubagentId>,
    /// The binding that must still own the conversation at dispatch.
    pub binding_id: RuntimeBindingId,
    /// Exact suffix in order. Empty if the first difference shares a turn
    /// with agreed work or the provider has no native cut.
    pub turns: Vec<ProviderTurnId>,
    /// Absent while requesting a preview. Required to apply or confirm a cut.
    pub history: Option<HelperHistory>,
}

/// A preview or a confirmed native cut. Only the latter can authorize file restoration.
pub enum HelperRewindResult {
    /// The provider accepts this kind of boundary.
    Available(HelperHistory),
    /// The native cut succeeded or the exact retained history was confirmed.
    Applied,
    /// The reason the person cannot undo this helper's work.
    Unavailable(&'static str),
}

/// How a provider reaches a helper after an interruption or the end of its turn.
pub trait NativeHelpers {
    /// Verify the exact helper and turn. Apply only on the person's accepted preview.
    fn rewind_helper(
        &self,
        target: HelperRewind,
        apply: bool,
    ) -> BoxFuture<'_, Result<HelperRewindResult, DriverError>>;

    /// Whether local evidence permits restoring the owning process for a direct
    /// message. The live provider must still verify the exact recipient.
    fn can_reopen_helper(&self, _helper: &AgentTreeHelper) -> bool {
        false
    }

    /// Select locally without waking a conversation or asking the provider.
    /// The returned operation must check the target again before starting.
    fn idle_helper(&self, _target: IdleHelperTarget) -> BoxFuture<'_, Option<IdleHelperSend>> {
        Box::pin(async { None })
    }

    /// Capture the provider fields that apply when this role leads its own
    /// conversation. A portable file cannot enable a role on another driver.
    fn native_role(
        &self,
        _name: String,
        _description: &str,
        _native: &NativeAgentOptions,
        _revision: Option<&str>,
    ) -> Result<Option<AgentNativeRole>, DriverError> {
        Ok(None)
    }

    /// Distinguish picker choices even where the provider classifies their effects alike.
    fn built_in_tool_label(&self, _name: &'static str, effect: &'static str) -> &'static str {
        effect
    }

    /// Describe the provider's file spelling without implying any live permission.
    fn native_server_selector(
        &self,
        _binding: &McpServerBindingRef,
    ) -> Option<NativeServerSelector> {
        None
    }

    /// A driver that reads its own file's selectors takes responsibility for interpreting
    /// those names. Application lists still require a catalog entry.
    fn native_callback_selector(&self) -> Option<NativeCallbackSelector> {
        None
    }

    /// Capture the addressed conversation's current registrations. Without evidence
    /// of the destination, a caller cannot delegate access to an external server.
    fn peer_tool_check(&self, _session: SessionId, _agent: AgentId) -> Option<PeerToolCheck> {
        None
    }

    /// Keep a rule for this server. Without a rule, qualify a whole server
    /// that the destination's own native role names explicitly.
    fn native_server_rule(
        &self,
        _binding: &McpServerBindingRef,
        _role: Option<&AgentNativeRole>,
        _rule: Option<&str>,
    ) -> Option<String> {
        None
    }

    /// Whether native memory preserves all of this helper's tool restrictions.
    fn uses_native_helper_memory(
        &self,
        _tools: Option<&[ToolName]>,
        _excluded: Option<&[sidekicks_contracts::wire::text::NonEmptyText]>,
    ) -> bool {
        false
    }

    /// Whether the provider still holds this run for a message that will release it.
    fn has_held_helper(&self, run_id: RunId) -> bool;

    /// Whether this running or held helper accepts this author through its own input route.
    fn can_steer_helper(&self, run_id: RunId, origin: OutboundTextOrigin) -> bool;

    /// The owning conversation's instruction for a finished helper, if supported.
    fn helper_followup(
        &self,
        _subagent_id: &SubagentId,
        _content: &MessageContent,
    ) -> Option<MessageContent> {
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
impl NativeHelpers for super::contract::MockProviderDriver {
    fn rewind_helper(
        &self,
        _target: HelperRewind,
        _apply: bool,
    ) -> BoxFuture<'_, Result<HelperRewindResult, DriverError>> {
        unreachable!("the mock driver has no native helper history")
    }

    fn has_held_helper(&self, _run_id: RunId) -> bool {
        false
    }

    fn can_steer_helper(&self, _run_id: RunId, _origin: OutboundTextOrigin) -> bool {
        false
    }
}

/// A side question cannot wake a helper the person stopped, even where the lead could.
pub fn side_question_denial(helper: &AgentTreeHelper) -> Option<String> {
    (helper.own_run_state == RunState::Interrupted
        || helper.own_run_stop_trigger == Some(StopTrigger::StopAll))
    .then(|| "The person stopped this agent. Do not restart it from a side question.".to_owned())
}

/// A helper hook has no echo id. Keep the original queue hand through the write.
pub struct HelperHand {
    /// Only scoped messages need a recipient and tool check.
    pub grant: Option<BridgeGrant>,
    /// Claim this hand for a hook and check it again before the first byte.
    pub claim: Box<dyn FnMut() -> bool + Send + Sync>,
    /// The outcome of this hand alone, even if another hand now holds its id.
    pub settle: Box<dyn FnOnce(MessageReceipt) + Send + Sync>,
}

/// One message awaiting a hook answer. A driver's own narration has no queue item.
pub struct HelperMessage {
    id: Option<QueueItemId>,
    words: String,
    check: Option<HelperCheck>,
}

struct HelperCheck {
    recipient: Box<dyn Fn(&BridgeGrant) -> bool + Send + Sync>,
    hand: HelperHand,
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
                skill.folder_path.as_str()
            )
            .expect("writing a string is infallible");
        }
        Ok(Self {
            id: Some(message.id),
            words,
            check: None,
        })
    }

    /// The driver's own words for the helper.
    pub fn narration(words: String) -> Self {
        Self {
            id: None,
            words,
            check: None,
        }
    }

    /// Bind the queue hand and the recipient approved for it.
    pub fn bind_hand(
        &mut self,
        hand: HelperHand,
        recipient: impl Fn(&BridgeGrant) -> bool + Send + Sync + 'static,
    ) {
        self.check = Some(HelperCheck {
            recipient: Box::new(recipient),
            hand,
        });
    }
}

impl std::fmt::Debug for HelperMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HelperMessage")
            .field("id", &self.id)
            .finish_non_exhaustive()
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

    /// Claim each original hand before releasing the waiting list.
    pub fn claim(&mut self) {
        self.messages.retain_mut(|message| {
            message
                .check
                .as_mut()
                .is_none_or(|check| (check.hand.claim)())
        });
    }

    /// Resolve only messages left after individual refusals.
    pub fn settle(&mut self, receipt: MessageReceipt) {
        for message in &mut self.messages {
            if let Some(check) = message.check.take() {
                (check.hand.settle)(receipt);
            }
        }
    }

    /// Refuse stale grants individually. A changed batch needs a new answer before writing.
    pub fn remove_stale(&mut self) -> bool {
        let before = self.messages.len();
        self.messages.retain_mut(|message| {
            if let Some(check) = message.check.take_if(|check| {
                !(check.hand.claim)()
                    || check
                        .hand
                        .grant
                        .as_ref()
                        .is_some_and(|grant| !(check.recipient)(grant))
            }) {
                (check.hand.settle)(MessageReceipt::Refused);
                return false;
            }
            true
        });
        self.messages.len() != before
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
