//! Creation runs on the chosen computer. The first message travels separately
//! through the ordinary delivery path once that computer names its recipient.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PeerTarget;
use crate::agent::definition::binding::ProviderToken;
use crate::project::ProjectName;
use crate::provider::id::ProviderId;
use crate::run::queue::QueueItemId;
use crate::session::controls::methods::PermissionLevel;
use crate::session::directory::SessionLead;
use crate::session::id::SessionId;
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::wire::text::FreeFormText;
use crate::worktree::lifecycle::WorktreeId;

/// Proof of the selected checkout, without sending a local path.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerOpening {
    /// The stored level at creation, including any stricter level of a copied session.
    pub level: PermissionLevel,
    /// Digest of the owner's working folder selection. Absent outside Git.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub checkout: Option<String>,
    /// A selected branch. A detached checkout has no branch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub branch: Option<String>,
    /// The fresh tree if a native fork selected one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WorktreeId")]
    pub fork_tree: Option<WorktreeId>,
}

/// The owner's normal creation inputs. No prompt, file paths or onward destination.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartSettings {
    /// The provider to inherit on a new thread.
    pub caller_provider: ProviderId,
    /// A selected model and its options. A pending provider choice is never inherited.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionLead")]
    pub inherited: Option<SessionLead>,
    /// Explicit session name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// The receiving computer resolves this name against its own active projects.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectName")]
    pub project: Option<ProjectName>,
    /// A branch name or the request to make a new one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub branch: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Short branch suggestion, derived on the caller without forwarding the prompt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub branch_seed: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// An explicit checkout name within the receiving project.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub worktree: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// A group in that same project.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub group: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// An explicit provider id or display name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub provider: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Explicit model override.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub model: Option<ProviderToken>,
    /// Explicit effort override.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub effort: Option<ProviderToken>,
}

/// A single approved start, scoped to the authenticated calling computer.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerStartRequest {
    /// The session that approved the tool.
    pub source: SessionId,
    /// The original provider operation, also used for its first message.
    pub message_id: QueueItemId,
    /// A fork can only tighten this level.
    pub level: PermissionLevel,
    /// A conversation resolved on this computer. A native copy stays on its owner.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PeerTarget")]
    pub from: Option<PeerTarget>,
    /// Names and defaults, checked by the destination's normal creation service.
    pub settings: StartSettings,
}

/// A confirmed recipient or a refusal. Neither result claims a message was delivered.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionPeerStartResponse {
    /// The actual session after creation, naming and checkout.
    Created {
        /// Immutable recipient for first delivery.
        target: PeerTarget,
        /// Session display name.
        name: String,
        /// Title qualified for any duplicate on the owner using the caller's scoped id.
        label: String,
        /// Chosen provider name.
        provider: String,
        /// Selected model or a labelled preview.
        model: String,
        /// Project display name or Chat.
        project: String,
        /// The source name when the copy took its stricter level.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "String")]
        copied_from: Option<String>,
        /// The checkout to verify again on delivery.
        opening: Box<PeerOpening>,
    },
    /// The destination could not make a session ready for the prompt.
    Refused {
        /// Session already created when its checkout or another preparation failed.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionId")]
        created: Option<SessionId>,
        /// The committed title, when the owner could still read the creation.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "String")]
        name: Option<String>,
        /// The owner's explanation.
        words: String,
    },
}
