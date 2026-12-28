//! The target, lead and controls of a draft, and the session one press creates.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::{
    AgentBindingOverrides, AgentProviderBinding, provider_binding,
};
use crate::agent::definition::{AgentDefinitionId, AgentId, AgentResolvedConfiguration};
use crate::agent::provider_binding::{EffortToggleSelection, SwitchId};
use crate::git::hosting::{ChangeRequestIdentity, ReviewContext};
use crate::method::KeyedRequest;
use crate::place::Place;
use crate::project::ProjectId;
use crate::repo::git_reads::GitObjectId;
use crate::repo::mount::ExecutionMode;
use crate::session::controls::methods::{PermissionLevel, SessionMode};
use crate::session::groups::SessionGroupId;
use crate::session::id::SessionId;
use crate::session::methods::{SessionShape, SessionState};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::{Never, True, literal};

literal! {
    /// The `chat` word of a binding.
    pub enum ChatBindingKind = "chat";
    /// The `project` word of a binding.
    pub enum ProjectBindingKind = "project";
}

/// A chat works in a managed workspace the daemon makes for it in the same step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionChatBinding {
    /// `chat`.
    pub kind: ChatBindingKind,
}

/// The reviewed revision a draft must open. The host verifies the selection on first send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRequestHead {
    /// The request in the attached repository.
    pub request: ChangeRequestIdentity,
    /// The exact commit shown in Review, including a source fork's commit.
    pub head_commit_id: GitObjectId,
    /// The permanent request and account identities from the same reading.
    pub review_context: ReviewContext,
}

/// A project session binds to the project's mount in the same step, working in a worktree of its
/// own (`provisionedWorktree`) or in the project's checkout (`boundRoot`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionProjectBinding {
    /// `project`.
    pub kind: ProjectBindingKind,
    /// The project.
    pub project_id: ProjectId,
    /// Where in it the session works.
    pub execution_mode: ExecutionMode,
    /// Require this head in the existing checkout or start the new worktree from it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRequestHead")]
    pub request_head: Option<Box<SessionRequestHead>>,
}

/// Where a new session works, split on `kind`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SessionBinding {
    /// A managed workspace.
    Chat(SessionChatBinding),
    /// A project's mount.
    Project(SessionProjectBinding),
}

provider_binding! {
    /// The lead as the app chose it: its provider, model and effort, and its output speed where one
    /// was picked. It names no account: the daemon resolves that.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct SessionLead {}
}

/// `session.create` for a project session, which may be filed in a group of its project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionCreateProjectRequest {
    /// The draft's session-only effort command, rechecked against the selected account.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EffortToggleSelection")]
    pub effort_toggle: Option<EffortToggleSelection>,
    /// The key that makes a repeated create one session.
    pub client_idempotency_key: ClientUuid,
    /// The project's mount.
    pub binding: SessionProjectBinding,
    /// The lead, as the app chose it; a session is born with its lead.
    pub lead: SessionLead,
    /// Let the provider choose the model on first opening. The lead's model id is a
    /// preview and cannot be paired with a selected window. Effort is independent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub use_provider_model: Option<True>,
    /// The draft's chosen access, or the provider's starting level when absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub permission_level: Option<PermissionLevel>,
    /// The draft's chosen mode, or the provider's starting mode when absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMode")]
    pub session_mode: Option<SessionMode>,
    /// The group of its project to file the session in.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionGroupId")]
    pub group_id: Option<SessionGroupId>,
}

/// `session.create` for a chat, which sits in no group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionCreateChatRequest {
    /// The draft's session-only effort command, rechecked against the selected account.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EffortToggleSelection")]
    pub effort_toggle: Option<EffortToggleSelection>,
    /// The key that makes a repeated create one session.
    pub client_idempotency_key: ClientUuid,
    /// The managed workspace.
    pub binding: SessionChatBinding,
    /// The lead, as the app chose it; a session is born with its lead.
    pub lead: SessionLead,
    /// Let the provider choose the model on first opening. The lead's model id is a
    /// preview and cannot be paired with a selected window. Effort is independent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub use_provider_model: Option<True>,
    /// The draft's chosen access, or the provider's starting level when absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub permission_level: Option<PermissionLevel>,
    /// The draft's chosen mode, or the provider's starting mode when absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMode")]
    pub session_mode: Option<SessionMode>,
    /// Never present: a chat sits in no group.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub group_id: Option<Never>,
}

/// Start under a saved definition, optionally overriding its provider settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    match request.binding {
        SessionBinding::Chat(_) if request.group_id.is_some() =>
            Err(garde::Error::new("A chat cannot belong to a project group.")),
        SessionBinding::Project(_) if request.scratch.is_some() =>
            Err(garde::Error::new("Try a sidekick in a chat without a project.")),
        SessionBinding::Chat(_) | SessionBinding::Project(_) => Ok(()),
    }
}))]
pub struct SessionCreateDefinitionRequest {
    /// The key that makes a repeated create one session.
    pub client_idempotency_key: ClientUuid,
    /// Where the session works.
    pub binding: SessionBinding,
    /// The saved sidekick to run as the lead.
    pub lead_definition_id: AgentDefinitionId,
    /// Reuse the sidekick's open scratch chat.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub scratch: Option<True>,
    /// Use these choices in place of the corresponding saved settings.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentBindingOverrides")]
    pub lead: Option<AgentBindingOverrides>,
    /// The draft's chosen access.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub permission_level: Option<PermissionLevel>,
    /// The draft's chosen mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMode")]
    pub session_mode: Option<SessionMode>,
    /// The project group in which to file this session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionGroupId")]
    pub group_id: Option<SessionGroupId>,
}

/// What `session.create` takes: where the session works and who leads it. Only a project session
/// is filed in a group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    let (omitted, lead) = match request {
        Self::Project(project) => (project.use_provider_model, &project.lead),
        Self::Chat(chat) => (chat.use_provider_model, &chat.lead),
        Self::Definition(_) => return Ok(()),
    };
    if omitted.is_some() && lead.larger_window.is_some() {
        return Err(garde::Error::new("Choose a model before choosing its larger window."));
    }
    Ok(())
}))]
#[schemars(extend("not" = {
    "type": "object",
    "required": ["useProviderModel", "lead"],
    "properties": { "lead": { "type": "object", "required": ["largerWindow"] } }
}))]
pub enum SessionCreateRequest {
    /// A project session.
    Project(SessionCreateProjectRequest),
    /// A chat.
    Chat(SessionCreateChatRequest),
    /// A saved sidekick leads this session.
    Definition(#[garde(dive)] SessionCreateDefinitionRequest),
}

impl KeyedRequest for SessionCreateRequest {}

/// Why a retained Try it session could not take a fresh definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ScratchSessionFailure {
    /// The retained chat is archived.
    ChatArchived,
    /// The person converted the chat to a project session.
    ProjectAttached,
    /// The requested access or mode differs from the session's.
    ControlsChanged,
    /// The definition now runs elsewhere.
    LocationChanged,
    /// Only an explicit provider switch can move the conversation.
    ProviderMismatch,
    /// The new binding would switch the paying account.
    AccountMismatch,
    /// The selected session or its lead changed during resolution.
    ScratchChanged,
    /// Work or a provider transition could still need the existing process.
    ScratchBusy,
    /// The session's retained history needs repair.
    HistoryDamaged,
}

/// Looks up a draft's unanswered create without starting a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionCreateReadRequest {
    /// The original create key.
    pub client_idempotency_key: ClientUuid,
}

/// The session already made for a draft, if its first write landed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionCreateReadResponse {
    /// The session as it reads now, or null if the key made no session.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SessionCreateResponse>")]
    #[garde(dive)]
    pub session: Option<SessionCreateResponse>,
}

/// The session, its current lead binding and the controls in effect at the time of the reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionCreateResponse {
    /// The session.
    pub session_id: SessionId,
    /// Its shape.
    pub shape: SessionShape,
    /// Its state.
    pub state: SessionState,
    /// Where it runs, written at its creation and never changed; absent on macOS and Linux.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// Whether this answers a key whose session already existed.
    pub is_replay: bool,
    /// Where the session works in its mount.
    pub execution_mode: ExecutionMode,
    /// The session's lead agent.
    pub agent_id: AgentId,
    /// The lead's resolved binding.
    pub lead: AgentProviderBinding,
    /// The event that supplied the lead binding, for a first send still copying files.
    pub lead_sequence: SafeInt<0>,
    /// A move already waiting to replace this binding on the next opening.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SwitchId")]
    pub pending_switch_id: Option<SwitchId>,
    /// The current model is a preview or a provider selection, with no manual replacement.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub use_provider_model: Option<True>,
    /// The applied definition snapshot. Scratch replies include the current lead selection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentResolvedConfiguration")]
    pub resolved_configuration: Option<AgentResolvedConfiguration>,
    /// The session's access at this read. A provisioning session cannot run yet.
    pub permission_level: PermissionLevel,
    /// The session's current Build or Plan mode.
    pub session_mode: SessionMode,
}
