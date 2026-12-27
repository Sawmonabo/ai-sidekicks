//! Explicit composer selections that accompany the person's words.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::{AgentDefinitionCallForm, AgentDefinitionId};
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::place::WslPlace;
use crate::provider::id::ProviderId;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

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
