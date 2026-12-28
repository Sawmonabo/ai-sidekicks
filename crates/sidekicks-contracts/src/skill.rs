//! Skills: the list of every skill folder, file reads and saves, the name a typed skill would be
//! called by, availability per provider, the scan a widening runs, and the refusals of those
//! methods. A skill is its whole folder. The daemon parses every `SKILL.md` itself because a
//! provider can load a broken one without a word, so a provider's own skill listing is evidence of
//! what it loaded, never a second registry. Skills are node-local configuration: no method here
//! appends an event.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::agent::definition::{
    AgentDefinitionOrigin, AgentDefinitionScope, ProjectProviderVisibility, ProviderLoadErrors,
    add_plugin_origin_rule, add_project_scope_rule, add_provider_origin_rule,
    entry_names_its_origin_and_project, project_matches_scope,
};
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::{KeyedRequest, methods};
use crate::method_descriptor::EmptyPayload;
use crate::place::WslPlace;
use crate::project::ProjectId;
use crate::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{BoundedText, FreeFormText, NonBlankText, NonEmptyText};
use crate::wire::{NullableSchema, True, nullable};

ts_constants! {
    /// Every reason a path can be refused.
    SKILL_PATH_REFUSED_REASONS = SkillPathRefusedReason::VARIANTS;
    /// Every reason a write can be refused.
    SKILL_WRITE_REFUSED_REASONS = SkillWriteRefusedReason::VARIANTS;
}

/// The longest account of what a tool does instead on the provider a skill is widened onto.
const SKILL_SCAN_TOOL_INSTEAD_MAX_LEN: usize = 1024;

branded_uuid_id! {
    /// A skill's daemon-minted id: the handle every method takes. Never its folder path, which is
    /// display data only, and never its name, which two origins can share.
    SkillId
}

/// A typed folder name. Each provider's driver limits the folded name when enabled.
pub type NewSkillName = FreeFormText<FILE_PATH_MAX_LEN>;

/// A provider adds its sigil and sometimes a namespace to the skill's name.
pub type SkillCallForm = FreeFormText<{ usize::MAX }>;

/// One switch the person changes in a preview or save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillProviderAvailability {
    /// The provider.
    pub provider: ProviderId,
    /// Whether the skill is on it.
    pub available: bool,
}

impl ListKey for SkillProviderAvailability {
    type Key = ProviderId;
    const KEY_MEMBER: Option<&'static str> = Some("provider");

    fn list_key(&self) -> ProviderId {
        self.provider.clone()
    }

    // It carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// Only the switches a person sets. Unchanged providers keep their existing choice or default.
pub type SkillAvailability = UniqueList<SkillProviderAvailability, 0, { usize::MAX }>;

/// A provider's effective setting and whether it came from a switch on this folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillProviderStatus {
    /// The provider.
    pub provider: ProviderId,
    /// Whether the skill is on it.
    pub available: bool,
    /// The person set this switch, even if it now matches the origin default.
    pub explicit: bool,
}

impl ListKey for SkillProviderStatus {
    type Key = ProviderId;
    const KEY_MEMBER: Option<&'static str> = Some("provider");

    fn list_key(&self) -> ProviderId {
        self.provider.clone()
    }

    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// Which providers a skill reaches, one entry per installed provider, empty while none is
/// installed. Defaulted by origin: a skill authored here is on every installed provider, one found
/// in a provider's own folder is on that provider alone, and a plugin's is on the provider the
/// plugin was installed for.
pub type SkillAvailabilityView = UniqueList<SkillProviderStatus, 0, { usize::MAX }>;

/// What a person types to call a skill on one provider, in that provider's own form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillProviderCallForm {
    /// The provider.
    pub provider: ProviderId,
    /// What a person types there.
    pub call_form: SkillCallForm,
    /// Extra words identifying the folder when several skills have the same spelling.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub hint: Option<NonEmptyText>,
}

impl ListKey for SkillProviderCallForm {
    type Key = ProviderId;
    const KEY_MEMBER: Option<&'static str> = Some("provider");

    fn list_key(&self) -> ProviderId {
        self.provider.clone()
    }

    // It carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// What a person types to call the skill, one entry per provider it reaches, in that provider's own
/// form: a provider's own folder keeps its bare name there, a skill made in the app arrives as
/// `sidekicks:<name>`, a skill crossing to another provider under its origin's plugin name, and a
/// plugin's skill under the plugin's name everywhere. The daemon derives it; the composer inserts
/// it.
pub type SkillCallForms = UniqueList<SkillProviderCallForm, 0, { usize::MAX }>;

/// One file in a skill folder, `SKILL.md` included. `size` is in bytes; `readable` is false for a
/// binary file, which the editor does not open but the folder still lists, because the folder
/// travels whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillFile {
    /// Its path in the folder.
    pub path: FilesystemPath,
    /// Its size in bytes.
    pub size: SafeInt<0>,
    /// Whether the editor can open it.
    pub readable: bool,
}

/// One skill as the list serves it. A provider's own skill names its provider, a plugin's skill,
/// which is read-only, names its plugin, and no other does either; a project skill names its
/// project and no other does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|entry: &Self, (): &()| entry_names_its_origin_and_project(
    entry.origin,
    entry.origin_provider.as_ref(),
    entry.plugin_name.as_ref(),
    entry.scope,
    entry.project_id.as_ref(),
)))]
#[schemars(
    transform = add_provider_origin_rule,
    transform = add_plugin_origin_rule,
    transform = add_project_scope_rule
)]
pub struct SkillListEntry {
    /// The folder version to supply with a save, including changes made outside the app.
    pub folder_revision: NonEmptyText,
    /// The skill.
    pub skill_id: SkillId,
    /// The front matter's name, or the folder's where it has none.
    pub name: FreeFormText<FILE_PATH_MAX_LEN>,
    /// `null` when `SKILL.md` carries none, or the record is orphaned.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<String>")]
    pub description: Option<String>,
    /// A glyph key kept in our record on every origin; `null` draws the default mark.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<NonEmptyText>")]
    pub icon: Option<NonEmptyText>,
    /// Which files it came from.
    pub origin: AgentDefinitionOrigin,
    /// The provider, on a provider's own skill.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub origin_provider: Option<ProviderId>,
    /// The plugin, on a plugin's skill.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>")]
    pub plugin_name: Option<FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>>,
    /// Every project, or one.
    pub scope: AgentDefinitionScope,
    /// The project, on a project skill.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectId")]
    pub project_id: Option<ProjectId>,
    /// The folder, or for an orphaned record the last path it was known at.
    pub folder_path: FilesystemPath,
    /// The WSL 2 distribution the folder is in, its path in Linux form; absent elsewhere.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
    /// Every file in the folder; empty for an orphaned record.
    pub files: Vec<SkillFile>,
    /// Which providers it reaches.
    #[garde(dive)]
    pub availability: SkillAvailabilityView,
    /// What a person types to call it.
    #[garde(dive)]
    pub call_forms: SkillCallForms,
    /// The folder was renamed or deleted outside the app; the record keeps its availability and
    /// icon until it is reattached or discarded.
    pub orphaned: bool,
    /// The providers whose own configuration switches it off.
    pub disabled_in_provider: Vec<ProviderId>,
    /// Project exceptions to the global folder's account settings, in project and provider order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_visibility: Vec<ProjectProviderVisibility>,
    /// Each provider whose load of the folder fails, with the reason; empty when every provider
    /// loads it.
    #[garde(dive)]
    pub load_errors: ProviderLoadErrors,
}

/// Every skill folder across the four origins, orphaned records included. A file the daemon
/// cannot read is listed, never a reason to refuse the read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillListResponse {
    /// Every skill.
    #[garde(dive)]
    pub skills: Vec<SkillListEntry>,
}

/// One skill as it stands after `skill.create`, `skill.update` or `skill.record.reattach`, under
/// its final folder name, so a client never merges its own patch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillEntryResponse {
    /// The skill.
    #[garde(dive)]
    pub skill: SkillListEntry,
}

/// `skill.file.read`: one file's body, loaded when the file opens in the editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillFileReadRequest {
    /// The skill.
    pub skill_id: SkillId,
    /// The file.
    pub path: FilesystemPath,
    /// How many UTF-8 bytes the editor can show.
    pub max_bytes: SafeInt<1>,
}

/// One UTF-8 prefix of the file, excluding the front matter of `SKILL.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillFileReadResponse {
    /// The full text's byte count.
    pub size: SafeInt<0>,
    /// Bytes in this prefix, smaller than the full size only for a partial read.
    pub shown_bytes: SafeInt<0>,
    /// The text.
    pub content: String,
}

/// A file written with this body: new to the folder, or changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SkillFileWrite {
    /// The file.
    pub path: FilesystemPath,
    /// Its body.
    pub content: String,
}

/// A file moved from `renamedFrom` to `path`. It keeps its body unless `content` carries a new
/// one, so a file that cannot be read can still be renamed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SkillFileRename {
    /// Where it moves to.
    pub path: FilesystemPath,
    /// Where it was.
    pub renamed_from: FilesystemPath,
    /// Its new body.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub content: Option<String>,
}

/// One change a save makes to a file other than `SKILL.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SkillFileChange {
    /// A file written.
    Write(SkillFileWrite),
    /// A file moved.
    Rename(SkillFileRename),
}

/// `skill.create`: a new skill, written whole in one save under the scope's
/// `.ai-sidekicks/skills/`. The folder name folds to ASCII letters, digits and hyphens and a
/// collision adds a suffix. Scope defaults to global and every provider starts on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    project_matches_scope(request.scope, request.project_id.as_ref())
}))]
#[schemars(transform = add_project_scope_rule)]
pub struct SkillCreateRequest {
    /// Its name.
    pub name: NewSkillName,
    /// A provider can refuse to load a skill without a description.
    pub description: NonBlankText,
    /// The body of `SKILL.md`.
    pub body: String,
    /// Its icon, or `null` for the default mark.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "NullableSchema<NonEmptyText>")]
    pub icon: Option<Option<NonEmptyText>>,
    /// The switches changed from the new folder's defaults.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SkillAvailability")]
    #[garde(dive)]
    pub availability_changes: Option<SkillAvailability>,
    /// The other files.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<SkillFileWrite>")]
    pub files: Option<Vec<SkillFileWrite>>,
    /// Every project, or one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentDefinitionScope")]
    pub scope: Option<AgentDefinitionScope>,
    /// The project, on a project scope.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectId")]
    pub project_id: Option<ProjectId>,
    /// The key that makes a repeated create one skill, answering what the first saved.
    pub client_idempotency_key: ClientUuid,
}

impl KeyedRequest for SkillCreateRequest {}

/// `skill.update`: the folder saved whole, applied together or not at all, and the same result
/// when saved twice. `description` and `body` rewrite `SKILL.md` and keep its other front-matter
/// keys; `files` and `removedPaths` never name `SKILL.md`; `icon` goes to our record. `name`
/// renames a folder of ours; a provider's own folder is edited in place and gains nothing of ours.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillUpdateRequest {
    /// The skill.
    pub skill_id: SkillId,
    /// Its new name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NewSkillName")]
    pub name: Option<NewSkillName>,
    /// Its description.
    pub description: String,
    /// The body of `SKILL.md`, omitted to keep its bytes on disk.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub body: Option<String>,
    /// The folder version the editor opened.
    pub expected_revision: NonEmptyText,
    /// Only the switches changed in this edit. Other providers keep their current settings.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SkillAvailability")]
    #[garde(dive)]
    pub availability_changes: Option<SkillAvailability>,
    /// The changed files.
    pub files: Vec<SkillFileChange>,
    /// The removed files.
    pub removed_paths: Vec<FilesystemPath>,
    /// Its icon, or `null` for the default mark.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<NonEmptyText>")]
    pub icon: Option<NonEmptyText>,
}

/// `skill.callForm.read` previews the name and provider switches before a save.
/// An existing folder keeps its origin and cannot collide with itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|request: &Self, (): &()| {
    project_matches_scope(request.scope, request.project_id.as_ref())
}))]
#[schemars(transform = add_project_scope_rule)]
pub struct SkillCallFormReadRequest {
    /// The typed name.
    pub name: NewSkillName,
    /// Preview only the switches changed in the editor.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SkillAvailability")]
    #[garde(dive)]
    pub availability_changes: Option<SkillAvailability>,
    /// Every project, or one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentDefinitionScope")]
    pub scope: Option<AgentDefinitionScope>,
    /// The project, on a project scope.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectId")]
    pub project_id: Option<ProjectId>,
    /// The folder being edited.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SkillId")]
    pub skill_id: Option<SkillId>,
}

/// A provider whose name limit a skill's name passes, and that limit in characters: the details a
/// `skill.nameTooLong` refusal carries for the first provider the skill is on, and a scan's finding
/// for the provider it is widened onto.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillNameTooLongDetails {
    /// The provider.
    pub provider: ProviderId,
    /// The most characters that provider takes in a skill's name.
    pub limit: SafeInt<1>,
}

/// The other folder of ours a name would share its packed name with, one global and one project.
/// Both still pack and nothing is refused; `callForms` is what the other folder is called by once
/// the typed one is saved, the project one taking the `-2` suffix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillCallFormCollision {
    /// The other folder's skill.
    pub skill_id: SkillId,
    /// Its scope.
    pub scope: AgentDefinitionScope,
    /// Its folder.
    pub folder_path: FilesystemPath,
    /// The WSL 2 distribution the folder is in, its path in Linux form; absent elsewhere.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
    /// What it is called by once the typed one is saved.
    #[garde(dive)]
    pub call_forms: SkillCallForms,
}

/// What the typed name would be called by on each provider once saved, derived by the same code
/// that builds the session pack, and the folder it collides with, or `null` when none does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillCallFormReadResponse {
    /// The folded name as it would be saved.
    pub name: FreeFormText<FILE_PATH_MAX_LEN>,
    /// Its destination on this machine.
    pub folder_path: FilesystemPath,
    /// The distribution holding the folder, where it belongs to one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
    /// What it would be called by.
    #[garde(dive)]
    pub call_forms: SkillCallForms,
    /// The folder it collides with, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<SkillCallFormCollision>")]
    #[garde(dive)]
    pub collision: Option<SkillCallFormCollision>,
}

/// `skill.availability.update`: sets one provider on or off, with no lock: a provider's own skill
/// can be switched off its home provider, and a skill can be off everywhere.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillAvailabilityUpdateRequest {
    /// The skill.
    pub skill_id: SkillId,
    /// The provider.
    pub provider: ProviderId,
    /// Whether it is on.
    pub available: bool,
}

/// The availability the record now holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillAvailabilityUpdateResponse {
    /// The availability.
    #[garde(dive)]
    pub availability: SkillAvailabilityView,
}

/// `skill.scan`: preview the saved folder with any unsaved edits applied in memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillScanRequest {
    /// The skill.
    pub skill_id: SkillId,
    /// The provider it is widened onto.
    pub provider: ProviderId,
    /// The listed revision the edits apply to.
    pub expected_revision: NonEmptyText,
    /// The supporting files changed, added or renamed in the editor.
    pub files: Vec<SkillFileChange>,
    /// The listed files omitted from this draft.
    pub removed_paths: Vec<FilesystemPath>,
    /// A changed description, otherwise keep the saved front matter.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub description: Option<String>,
    /// The edited body of `SKILL.md`, otherwise read it from disk.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub body: Option<String>,
}

/// One tool of another provider that a file names: its name as words in sentence case, never its
/// wire spelling, and what will happen instead on the provider the skill is widened onto, in words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillScanTool {
    /// The tool, in words.
    pub name: FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>,
    /// What happens instead.
    pub what_happens_instead: FreeFormText<SKILL_SCAN_TOOL_INSTEAD_MAX_LEN>,
}

/// One thing the scan found, by kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SkillScanFinding {
    /// One file that names another provider's tools or its call sigil. The file is named, never
    /// the line, because a line offset goes stale when the file is edited outside the app.
    File {
        /// The file.
        path: FilesystemPath,
        /// The tools it names.
        tools: Vec<SkillScanTool>,
        /// Whether it names another provider's call sigil.
        call_sigil: bool,
    },
    /// The skill's name is longer than the provider it is widened onto takes, so that provider
    /// will not load it until it is shorter; the widening still stands.
    NameTooLong(SkillNameTooLongDetails),
}

/// What the scan found: each file it found another provider's tools or call sigil in, and the
/// skill's name where it is too long for the target provider; empty when it found neither. A read
/// that stores nothing: the warning it feeds is derived from the availability setting and never
/// kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillScanResponse {
    /// The findings.
    pub findings: Vec<SkillScanFinding>,
}

/// `skill.record.reattach`: reattaches an orphaned record (its availability and icon) to a folder,
/// accepted only while the record is orphaned. The renderer sends the folder chooser's token and
/// main forwards the path in its place, so `folderPath` is the path the daemon reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillRecordReattachRequest {
    /// The skill.
    pub skill_id: SkillId,
    /// The folder, the path main's relay put in place of the chooser's token.
    pub folder_path: FilesystemPath,
}

/// `skill.record.discard`: drops an orphaned record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillRecordDiscardRequest {
    /// The skill.
    pub skill_id: SkillId,
}

/// A discard's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SkillRecordDiscardResponse {
    /// Always true.
    pub discarded: True,
}

/// Why `skill.pathRefused` refused. A save's path would land outside the folder, the folder
/// already holds it, or it names `SKILL.md`, which a folder always has exactly one of and which is
/// never replaced, renamed or removed. A send's picked skill matches no row of `skill.list` by name
/// and folder, so the provider is never handed a file the daemon does not list.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SkillPathRefusedReason {
    /// Folding the name or cleaning the path left it empty.
    EmptyName,
    /// It would land outside the folder.
    EscapesFolder,
    /// The folder already holds it.
    DuplicatePath,
    /// It names `SKILL.md`.
    NamesEntryFile,
    /// The picked folder, file or skill is absent from the current list.
    NotListed,
}

/// The `skill.pathRefused` refusal's details: the refused path and why, so the skill editor
/// answers in the row it was typed into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillPathRefusedDetails {
    /// The path.
    pub path: BoundedText<0, FILE_PATH_MAX_LEN>,
    /// Why.
    pub reason: SkillPathRefusedReason,
}

/// Why `skill.writeRefused` refused: every method that writes refuses a plugin's skill, which is
/// read-only, and `skill.record.reattach` refuses a record that is not orphaned.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SkillWriteRefusedReason {
    /// Another save or an external change replaced what the editor opened.
    FolderChanged,
    /// Only a skill of ours can be renamed here.
    NameReadOnly,
    /// A plugin's skill is read-only.
    PluginReadOnly,
    /// The record is not orphaned.
    NotOrphaned,
}

/// The `skill.writeRefused` refusal's details.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillWriteRefusedDetails {
    /// Why.
    pub reason: SkillWriteRefusedReason,
}

/// The `skill.nameTaken` refusal's details: the folder already holding the name, so the screen
/// names it under the Name field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillNameTakenDetails {
    /// The folder.
    pub folder_path: FilesystemPath,
    /// The WSL 2 distribution the folder is in, its path in Linux form; absent elsewhere.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WslPlace")]
    pub place: Option<WslPlace>,
}

methods! {
    /// The `skill.*` methods. `skill.subscribe` resends the whole `skill.list` reply each time a
    /// save from any window or the daemon's watch over the skill folders changes it.
    pub const SKILL_METHOD_DESCRIPTORS = [
        /// Every skill folder.
        SkillList = query "skill.list" {
            mutating: false,
            params: EmptyPayload,
            result: SkillListResponse,
            refusals: [],
        },
        /// Every skill folder, resent on each change.
        SkillSubscribe = subscription "skill.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: SkillListResponse,
            refusals: [],
        },
        /// One file's body.
        SkillFileRead = query "skill.file.read" {
            mutating: false,
            params: SkillFileReadRequest,
            result: SkillFileReadResponse,
            refusals: [SkillNotFound, SkillPathRefused, SkillFileUnreadable, SkillNotUtf8],
        },
        /// Creates a skill.
        SkillCreate = mutation "skill.create" {
            mutating: true,
            params: SkillCreateRequest,
            result: SkillEntryResponse,
            refusals: [SkillIdempotencyConflict, SkillPathRefused, SkillNameTooLong,
                ProjectNotFound, ProviderNotFound],
        },
        /// Saves a skill's folder whole.
        SkillUpdate = mutation "skill.update" {
            mutating: true,
            params: SkillUpdateRequest,
            result: SkillEntryResponse,
            refusals: [SkillNotFound, SkillPathRefused, SkillWriteRefused, SkillNameTaken,
                SkillNameTooLong, SkillFileUnreadable, SkillNotUtf8, ProviderNotFound],
        },
        /// The name a typed skill would be called by.
        SkillCallFormRead = query "skill.callForm.read" {
            mutating: false,
            params: SkillCallFormReadRequest,
            result: SkillCallFormReadResponse,
            refusals: [SkillNotFound, ProjectNotFound, SkillPathRefused, ProviderNotFound],
        },
        /// Sets one provider on or off.
        SkillAvailabilityUpdate = mutation "skill.availability.update" {
            mutating: true,
            params: SkillAvailabilityUpdateRequest,
            result: SkillAvailabilityUpdateResponse,
            refusals: [SkillNotFound, ProviderNotFound, SkillWriteRefused],
        },
        /// The scan a widening runs.
        SkillScan = query "skill.scan" {
            mutating: false,
            params: SkillScanRequest,
            result: SkillScanResponse,
            refusals: [SkillNotFound, ProviderNotFound, SkillWriteRefused],
        },
        /// Reattaches an orphaned record.
        SkillRecordReattach = mutation "skill.record.reattach" {
            mutating: true,
            params: SkillRecordReattachRequest,
            result: SkillEntryResponse,
            refusals: [SkillNotFound, SkillPathRefused, SkillWriteRefused],
        },
        /// Drops an orphaned record.
        SkillRecordDiscard = mutation "skill.record.discard" {
            mutating: true,
            params: SkillRecordDiscardRequest,
            result: SkillRecordDiscardResponse,
            refusals: [SkillNotFound, SkillWriteRefused],
        },
    ];
}

/// The TypeScript module of skills.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "skill",
    doc: "Skills: every skill folder, file reads and saves, call forms, availability per \
          provider, the scan a widening runs, and their refusals.",
    definitions: &[
        Definition::read::<SkillId>(),
        Definition::read::<SkillProviderAvailability>(),
        Definition::read::<SkillProviderStatus>(),
        Definition::read::<SkillProviderCallForm>(),
        Definition::read::<SkillFile>(),
        Definition::read::<SkillListEntry>(),
        Definition::read::<SkillListResponse>(),
        Definition::read::<SkillEntryResponse>(),
        Definition::read::<SkillFileReadRequest>(),
        Definition::read::<SkillFileReadResponse>(),
        Definition::read::<SkillFileChange>(),
        Definition::read::<SkillCreateRequest>(),
        Definition::read::<SkillUpdateRequest>(),
        Definition::read::<SkillCallFormReadRequest>(),
        Definition::read::<SkillNameTooLongDetails>(),
        Definition::read::<SkillCallFormCollision>(),
        Definition::read::<SkillCallFormReadResponse>(),
        Definition::read::<SkillAvailabilityUpdateRequest>(),
        Definition::read::<SkillAvailabilityUpdateResponse>(),
        Definition::read::<SkillScanRequest>(),
        Definition::read::<SkillScanTool>(),
        Definition::read::<SkillScanFinding>(),
        Definition::read::<SkillScanResponse>(),
        Definition::read::<SkillRecordReattachRequest>(),
        Definition::read::<SkillRecordDiscardRequest>(),
        Definition::read::<SkillRecordDiscardResponse>(),
        Definition::read::<SkillPathRefusedReason>(),
        Definition::read::<SkillPathRefusedDetails>(),
        Definition::read::<SkillWriteRefusedReason>(),
        Definition::read::<SkillWriteRefusedDetails>(),
        Definition::read::<SkillNameTakenDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SKILL_METHOD_DESCRIPTORS],
};
