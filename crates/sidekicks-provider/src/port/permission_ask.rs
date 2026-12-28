//! Where a driver hands a provider's permission ask once the run engine admitted it, so the
//! approval pipeline asks the person and answers through the driver's `respond_to_request`.

use std::error::Error;
use std::iter;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::approval::action::{ApprovalAction, ApprovalEditFollowUp};
use sidekicks_contracts::approval::{ApprovalRequestId, RememberedScopeKind};
use sidekicks_contracts::mcp::server::{
    McpApprovalMode, McpServerBindingRef, McpServerName, McpToolName,
};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_policy::ask_rule::{CommandPattern, ProviderAskRule};
use sidekicks_policy::tool_call_approval::{
    McpBindingLifetime, McpToolAnnotations, requires_tool_call_approval,
};

#[cfg(any(test, feature = "test-support"))]
pub mod test_port;

/// Which syntax may interpret this line for an approval. A native PowerShell call
/// cannot be checked or granted as a Bash command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommandSyntax {
    /// The shell line read by the shared command policy.
    Shell,
    /// A provider's native PowerShell tool.
    PowerShell,
}

/// What the held call would do, read by the driver from its provider's own ask: run a command,
/// send input to the running command the ask's tool call names, change files, read one file or
/// folder, search for a pattern, reach a host, or call a tool none of those covers. Its kind
/// without the subject is [`ToolCallActionKind`], spelled as the approval store writes it; the
/// store keeps the whole action as JSON tagged by its `kind`, and the approval row carries it
/// typed as [`ApprovalAction`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProviderAskAction {
    /// Run a command.
    Command {
        /// The syntax for this call and any approved replacement.
        syntax: CommandSyntax,
        /// The command line.
        command: String,
    },
    /// Send input to the running command the ask's tool call names.
    CommandInput {
        /// The input.
        input: String,
    },
    /// Change files.
    FileChange {
        /// The files changed.
        paths: Vec<String>,
    },
    /// Read one file or folder.
    FileRead {
        /// The file or folder.
        path: String,
    },
    /// Search files for a pattern.
    Search {
        /// The pattern searched for.
        pattern: String,
        /// The folder searched, where the provider named one; absent, its working folder.
        path: Option<String>,
    },
    /// Reach a host.
    Network {
        /// The host, which a standing rule names.
        host: String,
        /// The whole address the call reaches, where the provider sends one, which the card shows
        /// so a person never approves a path or query the host alone hides.
        url: Option<String>,
    },
    /// Call a tool none of the others covers.
    Tool {
        /// The tool's name.
        tool_name: String,
    },
}

/// The server and original tool behind a provider's delivered name, with this leg's settings.
/// When an override could apply but the tool cannot be identified, the call must ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolAsk {
    /// The effective declaration in the calling conversation.
    pub binding: Option<McpServerBindingRef>,
    /// The lifetime captured when the leg read its server settings.
    pub lifetime: Option<McpBindingLifetime>,
    /// The server as the provider named it.
    pub server_name: McpServerName,
    /// The tool as its server named it, if the provider supplied it.
    pub tool_name: Option<McpToolName>,
    /// Whether a tool override switched it on or off.
    pub enabled: Option<bool>,
    /// How the person wants this call approved.
    pub approval_mode: Option<McpApprovalMode>,
    /// The original tool's safety annotations.
    pub annotations: McpToolAnnotations,
}

/// How an MCP override affects a call before the provider applies its own restrictions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolDecision {
    /// The provider's normal rules decide the call.
    Provider,
    /// The tool or its server is off.
    Disabled,
    /// The person must approve this call.
    Ask,
    /// The tool setting permits the call without a card.
    Allow,
}

/// What a caller reads when the tool or its server is switched off.
pub const DISABLED_TOOL_REFUSAL: &str = "This tool is switched off.";

impl McpToolAsk {
    /// A resolved binding can only authorize calls made during its original lifetime.
    pub fn is_current(&self) -> bool {
        self.binding.is_none()
            || self
                .lifetime
                .as_ref()
                .is_some_and(McpBindingLifetime::is_current)
    }

    /// Whether the provider identified both the active binding and the tool on it.
    pub fn is_resolved(&self) -> bool {
        self.binding.is_some() && self.tool_name.is_some()
    }

    /// Only a named tool left to the provider can take a new standing rule.
    pub fn can_remember(&self) -> bool {
        self.is_resolved() && self.decision() == McpToolDecision::Provider
    }

    /// Applies the effective binding's settings. An unknown binding or an unresolved override
    /// can never grant approval.
    pub fn decision(&self) -> McpToolDecision {
        if !self.is_current() || self.enabled == Some(false) {
            return McpToolDecision::Disabled;
        }
        match self.approval_mode {
            None if self.binding.is_some() => McpToolDecision::Provider,
            Some(mode)
                if self.is_resolved() && !requires_tool_call_approval(mode, self.annotations) =>
            {
                McpToolDecision::Allow
            }
            None | Some(_) => McpToolDecision::Ask,
        }
    }
}

/// A provider's command offer. Exact session approvals belong to its own approval cache.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CommandRuleOffer {
    /// The session covers only this command. The project covers a proposed prefix of words.
    Exact {
        /// The proposed prefix, shell-quoted so one argument never becomes two.
        project_prefix: Option<String>,
    },
    /// The provider offered the same rules for either scope.
    Suggested {
        /// The native command patterns, including their original wildcard syntax.
        patterns: Vec<CommandPattern>,
    },
}

impl CommandRuleOffer {
    /// The project prefix when it differs in meaning from the session's exact command.
    pub fn project_prefix(&self) -> Option<&str> {
        match self {
            Self::Exact { project_prefix } => project_prefix.as_deref(),
            Self::Suggested { .. } => None,
        }
    }

    /// The patterns to send back unchanged to the provider.
    pub fn patterns(&self) -> &[CommandPattern] {
        match self {
            Self::Suggested { patterns } => patterns,
            Self::Exact { .. } => &[],
        }
    }
}

/// The asking agent's own All projects folder and the authorization for this invocation.
/// Never persisted, including when an ordinary approval has to be recovered.
pub struct AgentNoteGrant {
    /// Direct path in the provider's execution place.
    pub folder: PathBuf,
    /// The same folder through a provider's verified account-home link.
    pub alias: Option<PathBuf>,
    /// The distribution for Linux paths when the daemon runs on Windows.
    pub place: Option<Place>,
    /// Whether the original invocation, payer and memory switch still permit these notes.
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl PartialEq for AgentNoteGrant {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.current, &other.current)
            && self.folder == other.folder
            && self.alias == other.alias
            && self.place == other.place
    }
}

impl Eq for AgentNoteGrant {}

impl std::fmt::Debug for AgentNoteGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentNoteGrant")
            .finish_non_exhaustive()
    }
}

/// One ask a provider holds a tool call on: the tool, its input as the provider sent it, the
/// provider's own request id the answer goes back under, and its prompt where it sent one.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderPermissionAsk {
    /// Set only by the driver for a file tool of an agent with active notes.
    pub agent_notes: Option<Arc<AgentNoteGrant>>,
    /// The session.
    pub session_id: SessionId,
    /// The run that asks.
    pub run_id: RunId,
    /// The provider's own request id.
    pub request_id: String,
    /// The tool the call is to.
    pub tool_name: String,
    /// The tool's own identity and settings when the daemon enforces them.
    pub mcp_tool: Option<McpToolAsk>,
    /// The call's input for recovery, including the digest of a change a provider
    /// names indirectly through a separate item.
    pub input: Value,
    /// What the call would do, which the card shows and a rule names.
    pub action: ProviderAskAction,
    /// The scopes a standing rule on this ask may take, none where the provider keeps no rule for
    /// it (a running command's input) and no `project` where it has no project rule file for its
    /// kind.
    pub rule_scopes: Vec<RememberedScopeKind>,
    /// The provider’s proposal, absent when the command has no standing choice.
    pub command_rule: Option<CommandRuleOffer>,
    /// Whether the provider's own safety check flagged the call and offers no standing allow on
    /// it, so no rule in force answers it.
    pub is_provider_flagged: bool,
    /// Whether one of the provider's own ask rules raised the ask, which an allowance the daemon
    /// makes in the provider's place yields to, as the provider's own does.
    pub is_asked_by_rule: bool,
    /// The held tool call's id, where the provider sent one.
    pub tool_call_id: Option<String>,
    /// The provider's prompt, where it sent one.
    pub prompt: Option<String>,
    /// Set by the driver when a correction must go to a new call.
    pub edit_follow_up: Option<ApprovalEditFollowUp>,
    /// The approved card whose corrected command or path this ask carries out, named by a driver
    /// whose provider takes no corrected input back and asks for the corrected one instead.
    pub correction_of: Option<ApprovalRequestId>,
}

/// An ask the provider withdrew before anyone answered it, by the request id it was taken under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderPermissionAskWithdrawal {
    /// The session.
    pub session_id: SessionId,
    /// The provider's own request id.
    pub request_id: String,
}

/// The rule an answer made, with the folders a project rule is written into, every live working
/// folder of the project, each worktree's own, and the sessions it reaches, the project's, the
/// answering one among them; neither for a session rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAnswerRule {
    /// The rule.
    pub rule: ProviderAskRule,
    /// The folders a project rule is written into.
    pub project_folders: Vec<PathBuf>,
    /// The sessions a project rule reaches, whose providers take it from their next call.
    pub project_sessions: Vec<SessionId>,
}

/// The command or path as the person corrected it, and the card they approved it on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAnswerCorrection {
    /// The corrected command or path.
    pub edited_action: String,
    /// The card it was approved on.
    pub approval_request_id: ApprovalRequestId,
}

/// What the agent reads when the person declined its call and typed no words.
pub const DECLINED_REFUSAL: &str = "The person declined this call.";

/// The approval pipeline's answer to one permission ask, which each driver turns into its
/// provider's own: an allow, with the command or path as the person corrected it, or a refusal,
/// with the decline's typed reason. Either may carry the rule its answer made, and an allow the
/// rule in force that answered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderPermissionAnswer {
    /// An unchanged call may go on. A correction follows the driver's original offer.
    Allow {
        /// Only an automatic note allowance requires the original memory grant at delivery.
        agent_notes: Option<Arc<AgentNoteGrant>>,
        /// The command or path as the person corrected it.
        correction: Option<ProviderAnswerCorrection>,
        /// The rule the answer made.
        made_rule: Option<ProviderAnswerRule>,
        /// The rule in force that answered the ask.
        answered_by_rule: Option<ProviderAskRule>,
    },
    /// The call is refused.
    Refuse {
        /// The decline's reason.
        reason: Option<String>,
        /// The rule the answer made.
        made_rule: Option<ProviderAnswerRule>,
    },
}

/// A provider's checked refusal, safe to send back from a distribution.
#[derive(Debug, Serialize, Deserialize)]
pub struct RuleGrantRejection {
    /// The provider's diagnostic without source excerpts or credential material.
    pub detail: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    /// At least one changed file could not be restored.
    pub rollback_failed: bool,
}

/// The answer reached the provider, but its rule could not be kept.
#[derive(Debug, thiserror::Error)]
pub enum ProviderRuleNotKeptError {
    /// An unconfirmed write or transport failure.
    #[error("the provider could not confirm the rule was saved")]
    Failed(#[source] Box<dyn Error + Send + Sync>),
    /// The provider rejected the written file. Keep the diagnostic out of logs.
    #[error("the provider rejected the rule file")]
    Rejected(RuleGrantRejection),
}

/// The approval pipeline's intake of admitted asks, registered through a `PortRegistration`. The
/// answer comes later, through the driver's `respond_to_request` with a
/// [`ProviderPermissionAnswer`]. Until it is registered, an admitted ask stays pending at the
/// provider: nothing answers it.
pub trait PermissionAskPort: Send + Sync {
    /// The per-run ask attached to this live delivery, if the owner keeps durable cards.
    fn held_ask(&self, _run: RunId, _delivery: &str) -> Option<NonEmptyText> {
        None
    }

    /// Records `ask`. An error when it could not be recorded.
    fn take_ask(
        &self,
        ask: ProviderPermissionAsk,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Settles a withdrawn ask's card canceled; an answered one keeps its answer. An error when it
    /// could not be settled.
    fn withdraw_ask(
        &self,
        withdrawal: ProviderPermissionAskWithdrawal,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// Ask for the corrected command or path without granting another call. Quoting as
/// one JSON string preserves newlines and whitespace even on a one-line continuation.
pub fn request_edited_call(edit: &str) -> String {
    let quoted = serde_json::to_string(edit).expect("a string always serializes");
    format!(
        "The person requested a change. Leave the original action canceled. \
         Submit a new call to the same tool under normal permission checks. \
         Use this exact replacement, encoded as a JSON string: {quoted}"
    )
}

impl ProviderAskAction {
    /// Which parser owns this command, including when its approval is reopened.
    pub fn command_syntax(&self) -> Option<CommandSyntax> {
        match self {
            Self::Command { syntax, .. } => Some(*syntax),
            Self::CommandInput { .. }
            | Self::FileChange { .. }
            | Self::FileRead { .. }
            | Self::Search { .. }
            | Self::Network { .. }
            | Self::Tool { .. } => None,
        }
    }

    /// The entire command, independent of the words offered for a rule.
    pub fn command_line(&self) -> Option<&str> {
        match self {
            Self::Command { command, .. } => Some(command),
            Self::CommandInput { .. }
            | Self::FileChange { .. }
            | Self::FileRead { .. }
            | Self::Search { .. }
            | Self::Network { .. }
            | Self::Tool { .. } => None,
        }
    }

    /// What the action acts on, each text whole as the driver read it: the one command line,
    /// input, path read, address reached (its host where no address was sent) or tool name, each
    /// path a file change touches, or a search's pattern and then the folder it names.
    pub fn targets(&self) -> Vec<&str> {
        match self {
            Self::Command { command, .. } => vec![command.as_str()],
            Self::CommandInput { input } => vec![input.as_str()],
            Self::FileChange { paths } => paths.iter().map(String::as_str).collect(),
            Self::FileRead { path } => vec![path.as_str()],
            Self::Search { pattern, path } => iter::once(pattern)
                .chain(path)
                .map(String::as_str)
                .collect(),
            Self::Network { host, url } => vec![url.as_deref().unwrap_or(host)],
            Self::Tool { tool_name } => vec![tool_name.as_str()],
        }
    }

    /// The command or path a person may correct before approving the action, and which an ask
    /// carrying out a correction must name exactly: a command, a read's path, a search's folder,
    /// or a change's one path; `None` for any other action, which takes no correction.
    pub fn corrected_subject(&self) -> Option<&str> {
        match self {
            Self::Command { command, .. } => Some(command),
            Self::FileRead { path } => Some(path),
            Self::Search { path, .. } => path.as_deref(),
            Self::FileChange { paths } => match paths.as_slice() {
                [only] => Some(only),
                [] | [_, _, ..] => None,
            },
            Self::CommandInput { .. } | Self::Network { .. } | Self::Tool { .. } => None,
        }
    }
}

impl From<&ProviderAskAction> for ToolCallActionKind {
    /// The kind of action the call would take.
    fn from(action: &ProviderAskAction) -> Self {
        match action {
            ProviderAskAction::Command { .. } => Self::Command,
            ProviderAskAction::CommandInput { .. } => Self::CommandInput,
            ProviderAskAction::FileChange { .. } => Self::FileChange,
            ProviderAskAction::FileRead { .. } => Self::FileRead,
            ProviderAskAction::Search { .. } => Self::Search,
            ProviderAskAction::Network { .. } => Self::Network,
            ProviderAskAction::Tool { .. } => Self::Tool,
        }
    }
}

impl From<&ProviderAskAction> for ApprovalAction {
    /// The kind of action `action` would take and what it would take it on, each text whole.
    fn from(action: &ProviderAskAction) -> Self {
        Self {
            kind: ToolCallActionKind::from(action),
            targets: action.targets().into_iter().map(str::to_owned).collect(),
            tool_word: if let ProviderAskAction::Tool { tool_name } = action {
                crate::tool_call_action::tool_word(tool_name)
            } else {
                None
            },
            tool_server: None,
        }
    }
}
