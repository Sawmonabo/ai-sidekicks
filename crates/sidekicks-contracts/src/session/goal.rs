//! A goal inside a session: the condition one agent works toward until it is met, cleared or
//! stopped unmet. The transcript draws changes from the provider's events and explicit reads
//! from its replies. There is no separate goal store.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::AgentId;
use crate::method::methods;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::run::queue::FirstSendDestination;
use crate::session::controls::methods::SessionAcknowledgment;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::Never;
use crate::wire::text::FreeFormText;

/// A goal's condition, as the person wrote it. `text` has no length cap of the app's own; it is
/// not blank and free of NUL, checked as written and never trimmed. Clearing is its own operation,
/// so an update with empty text is refused rather than read as a clear.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionGoal {
    /// The condition.
    pub text: FreeFormText<{ usize::MAX }>,
}

/// Where a goal stands. `complete` and `impossible` are final; a goal's last status is what its row
/// draws. `impossible` comes only from a provider whose judge can rule a goal out, carrying the
/// judge's reason. Clearing is the event `session.goal.cleared`, never a status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionGoalStatus {
    /// The agent works toward it.
    Active,
    /// Work on it is paused.
    Paused,
    /// Work on it is blocked.
    Blocked,
    /// A usage limit stopped work on it.
    UsageLimited,
    /// A budget stopped work on it.
    BudgetLimited,
    /// It is met.
    Complete,
    /// The judge found it cannot be met.
    Impossible,
}

/// A provider's editable objective and the selection to recheck before saving it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionGoalEdit {
    /// The full condition, including the contents of a native goal file.
    pub goal: SessionGoal,
    /// Identifies the original conversation and goal without exposing provider handles.
    pub revision: Sha256Hex,
}

/// Resolves a manual goal argument or saves a literal edit on the addressed provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionGoalUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
    /// The provider selected before this command waited for earlier sends.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub expected_provider_id: Option<ProviderId>,
    /// The independent conversation and payer selected at the press.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub binding_revision: Option<Sha256Hex>,
    /// A draft's first command requires its original lead and controls.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FirstSendDestination")]
    pub first_send: Option<FirstSendDestination>,
    /// The goal.
    pub goal: SessionGoal,
    /// Present only on save from the native editor. The condition is then literal.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub edit_revision: Option<Sha256Hex>,
}

/// The provider's response to opening or saving an existing objective.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SessionGoalEditResult {
    /// No change has been made.
    Draft {
        /// The objective and its original selection.
        draft: SessionGoalEdit,
        /// A read failure leaves the literal reference available to edit.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<{ usize::MAX }>")]
        summary: Option<FreeFormText<{ usize::MAX }>>,
    },
    /// The provider confirmed the change.
    Saved {
        /// Its reported status, usage and budget.
        summary: FreeFormText<{ usize::MAX }>,
        /// Only opening the editor supplies the draft.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        draft: Option<Never>,
    },
}

/// Acknowledges an applied change, or supplies the result of an explicit edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionGoalUpdateResponse {
    /// The addressed session.
    pub session_id: SessionId,
    /// Only for a native editor command or its save.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionGoalEditResult")]
    pub edit: Option<SessionGoalEditResult>,
}

/// Removes one agent's goal. With no goal set it succeeds, as a provider's own clear does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionGoalClearRequest {
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
}

/// An explicit goal command that never supplies a new objective.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionGoalControl {
    /// Show the provider's reply in this agent's transcript.
    Read,
    /// Pause pursuit without pausing the agent.
    Pause,
    /// Resume pursuit with the same objective and budget.
    Resume,
}

/// Reads or changes the status of one agent's native goal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionGoalControlRequest {
    /// The session.
    pub session_id: SessionId,
    /// The addressed agent.
    pub agent_id: AgentId,
    /// The provider selected before this command waited for earlier sends.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub expected_provider_id: Option<ProviderId>,
    /// The independent conversation and payer selected at the press.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub binding_revision: Option<Sha256Hex>,
    /// A draft's first command requires its original lead and controls.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FirstSendDestination")]
    pub first_send: Option<FirstSendDestination>,
    /// The requested operation.
    pub control: SessionGoalControl,
}

/// The `session.goal.updated` payload: the goal and where it now stands. `reason` is the provider's
/// judge's reason, present exactly when the status is `impossible`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend(
    "if" = { "properties": { "status": { "const": "impossible" } }, "required": ["status"] },
    "then" = { "properties": { "reason": true }, "required": ["reason"] },
    "else" = { "not": { "required": ["reason"] } },
))]
pub struct SessionGoalUpdatedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
    /// The goal.
    pub goal: SessionGoal,
    /// True for an active update that followed an uncompleted goal of the same agent.
    pub replaced: bool,
    /// Where it now stands.
    pub status: SessionGoalStatus,
    /// The judge's reason, present exactly when the status is `impossible`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    #[garde(custom(|reason: &Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>, (): &()| {
        if reason.is_some() == (self.status == SessionGoalStatus::Impossible) {
            Ok(())
        } else {
            Err(garde::Error::new("a goal carries a reason exactly when its status is impossible"))
        }
    }))]
    pub reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// The `session.goal.cleared` payload: whose goal was removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionGoalClearedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The agent.
    pub agent_id: AgentId,
}

methods! {
    /// The goal methods' wire contract: name, procedure type and types.
    pub const SESSION_GOAL_METHOD_DESCRIPTORS = [
        /// Sets, replaces or edits one agent's goal.
        SessionGoalUpdate = mutation "session.goal.update" {
            mutating: true,
            params: SessionGoalUpdateRequest,
            result: SessionGoalUpdateResponse,
            refusals: [
                SessionNotFound,
                AgentNotFound,
                ProviderCapabilityUnsupported,
                SessionGoalNotApplied,
            ],
        },
        /// Removes one agent's goal.
        SessionGoalClear = mutation "session.goal.clear" {
            mutating: true,
            params: SessionGoalClearRequest,
            result: SessionAcknowledgment,
            refusals: [
                SessionNotFound,
                AgentNotFound,
                ProviderCapabilityUnsupported,
                SessionGoalNotApplied,
            ],
        },
        /// Reads, pauses or resumes a goal. A read posts the result to the transcript.
        SessionGoalCommand = mutation "session.goal.control" {
            mutating: true,
            params: SessionGoalControlRequest,
            result: SessionAcknowledgment,
            refusals: [
                SessionNotFound,
                AgentNotFound,
                ProviderCapabilityUnsupported,
                SessionGoalNotApplied,
            ],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/goal",
    doc: "An agent's native goal, its commands and the events recording each change.",
    definitions: &[
        Definition::read::<SessionGoal>(),
        Definition::read::<SessionGoalStatus>(),
        Definition::read::<SessionGoalEdit>(),
        Definition::read::<SessionGoalEditResult>(),
        Definition::read::<SessionGoalUpdateRequest>(),
        Definition::read::<SessionGoalUpdateResponse>(),
        Definition::read::<SessionGoalClearRequest>(),
        Definition::read::<SessionGoalControl>(),
        Definition::read::<SessionGoalControlRequest>(),
        Definition::read::<SessionGoalUpdatedPayload>(),
        Definition::read::<SessionGoalClearedPayload>(),
    ],
    constants: &[],
    method_tables: &[&SESSION_GOAL_METHOD_DESCRIPTORS],
};
