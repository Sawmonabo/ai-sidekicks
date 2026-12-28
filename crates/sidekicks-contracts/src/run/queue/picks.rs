//! Explicit composer selections that accompany the person's words.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::{AgentDefinitionCallForm, AgentDefinitionId};
use crate::agent::provider_binding::SwitchId;
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::place::WslPlace;
use crate::provider::id::ProviderId;
use crate::session::controls::methods::{PermissionLevel, SessionMode};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// The destination a draft confirmed. An omitted control must still match its activation value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FirstSendDestination {
    /// The lead binding event returned by session creation.
    pub lead_sequence: SafeInt<0>,
    /// Only the switch accepted for this draft's own edit may be pending.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SwitchId")]
    pub pending_switch_id: Option<SwitchId>,
    /// The access the person explicitly selected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PermissionLevel")]
    pub permission_level: Option<PermissionLevel>,
    /// The mode the person explicitly selected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionMode")]
    pub session_mode: Option<SessionMode>,
}

/// A choice from the saved agent list. Matching text alone cannot create one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueuedAgentPick {
    /// The definition the person selected.
    pub definition_id: AgentDefinitionId,
    /// The selected revision, invalidated on any edit.
    pub updated_at: WireInstant,
    /// The provider whose composer offered the target.
    pub caller_provider: ProviderId,
    /// The exact binding and spelling at the time of the choice.
    pub form: AgentDefinitionCallForm,
}

/// One skill a send picked: its front-matter name and its folder, as `skill.list` gives them. A
/// provider that takes a skill as its own input item receives the `SKILL.md` path its own skill
/// list gives for that name in that folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueuedSkillPick {
    /// The skill's front-matter name.
    pub name: FreeFormText<FILE_PATH_MAX_LEN>,
    /// The skill's folder.
    pub folder_path: FilesystemPath,
    /// The distribution that owns the selected folder. Shared files have no distribution.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
}
