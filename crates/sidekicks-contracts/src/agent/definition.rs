//! Saved agents: the definition registry a person builds in the library and the editor, the
//! binding that says which provider runs an agent, and the requests and refusals of the
//! definition verbs. A definition is this machine's configuration, never session history, so no
//! verb here appends an event. `AgentId` lives here beside the definition's id because every
//! other agent module imports it.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::json;
use strum::VariantArray;

use crate::free_form_string::FilesystemPath;
use crate::internal::branded::branded_uuid_id;
use crate::jsonrpc::refusal::RefusalCode;
use crate::place::WslPlace;
use crate::project::ProjectId;
use crate::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::schema::{push_all_of, required_member};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{BoundedVec, ListKey, UniqueList};
use crate::wire::record::{JsonRecord, Record, RecordKey};
use crate::wire::text::{FreeFormText, NonEmptyText};
use crate::wire::{True, inline_scalar_definition};
use binding::{AgentDefinitionBindings, AgentListedBindings, AgentProviderBinding};

pub mod binding;
pub mod pages;
pub mod refusal;
pub mod requests;

ts_constants! {
    /// The longest reason text a refusal or a load failure carries.
    pub const AGENT_REASON_MAX_LEN: usize = 1024;
    /// A definition that exists but cannot produce a runnable agent now.
    AGENT_DEFINITION_RESOLUTION_REFUSED_CODE = RefusalCode::AgentDefinitionResolutionRefused;
    /// The agent hue wheel's twelve steps by token name, in wheel order.
    AGENT_ACCENT_HUES = AgentAccentHue::VARIANTS;
    /// The `effort` value of the effort control's automatic level: the model's own default level.
    AUTO_EFFORT = binding::AUTO_EFFORT;
    /// A native agent file that leaves the model to its provider.
    INHERIT_MODEL = binding::INHERIT_MODEL;
}

branded_uuid_id! {
    /// A saved definition's daemon-minted id, never its name, so a rename orphans no stored
    /// reference.
    AgentDefinitionId
}

/// A definition id names a member of a record keyed by definition, never `__proto__`.
impl RecordKey for AgentDefinitionId {
    fn is_prototype_key(&self) -> bool {
        false
    }
}

/// A record keyed by definition reports a failed value under its id.
impl garde::error::PathComponentKind for AgentDefinitionId {
    fn component_kind() -> garde::error::Kind {
        garde::error::Kind::Key
    }
}

branded_uuid_id! {
    /// A live agent's daemon-minted id: the lead of a session, or an agent it reached.
    AgentId
}

/// A tool name on an allowlist, as the catalog spells it.
pub type ToolName = FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>;

/// Where an agent's one memory lives: `user` in the daemon's own agent-memory folder, for every
/// project; `project` in the project's repository; `local` in the project but kept out of the
/// repository. Whichever provider runs the agent reads and writes the same folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentMemoryScope {
    /// Every project.
    User,
    /// In the project's repository.
    Project,
    /// In the project, kept out of the repository.
    Local,
}

/// One step of the agent hue wheel.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
pub enum AgentAccentHue {
    /// Step 0.
    #[serde(rename = "hue00")]
    Hue00,
    /// Step 1.
    #[serde(rename = "hue01")]
    Hue01,
    /// Step 2.
    #[serde(rename = "hue02")]
    Hue02,
    /// Step 3.
    #[serde(rename = "hue03")]
    Hue03,
    /// Step 4.
    #[serde(rename = "hue04")]
    Hue04,
    /// Step 5.
    #[serde(rename = "hue05")]
    Hue05,
    /// Step 6.
    #[serde(rename = "hue06")]
    Hue06,
    /// Step 7.
    #[serde(rename = "hue07")]
    Hue07,
    /// Step 8.
    #[serde(rename = "hue08")]
    Hue08,
    /// Step 9.
    #[serde(rename = "hue09")]
    Hue09,
    /// Step 10.
    #[serde(rename = "hue10")]
    Hue10,
    /// Step 11.
    #[serde(rename = "hue11")]
    Hue11,
}

/// One matcher's handlers under a hook event, in the canonical hook form each driver translates
/// into its provider's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentHookGroup {
    /// Which calls the handlers run on; absent runs them on every call.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub matcher: Option<String>,
    /// The handlers, each in the canonical handler form; the daemon checks each when it saves.
    pub hooks: BoundedVec<JsonRecord, 1, { usize::MAX }>,
}

/// An agent's own hooks in the canonical hook form each driver translates, the form an agent file's
/// `hooks` key holds: per event name, the matcher groups.
pub type AgentHooks = Record<ToolName, Vec<AgentHookGroup>>;

/// Whether a definition belongs to every project or to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentDefinitionScope {
    /// Every project.
    Global,
    /// One project.
    Project,
}

/// Which files a definition came from: ours, a provider's own, whose provider the entry names in
/// `originProvider`, or a plugin's, which is read-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentDefinitionOrigin {
    /// Ours, under `.ai-sidekicks/agents/`.
    Ours,
    /// A provider's own files.
    Provider,
    /// A plugin's.
    Plugin,
}

/// Whether a scope and a project agree: a project scope names its project and no other does; an
/// absent scope is global. Saved agents and skills share the rule.
pub fn project_matches_scope(
    scope: Option<AgentDefinitionScope>,
    project_id: Option<&ProjectId>,
) -> garde::Result {
    if (scope == Some(AgentDefinitionScope::Project)) == project_id.is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(
            "projectId is present exactly when scope is project",
        ))
    }
}

/// Whether an origin and a plugin name agree: a plugin's entry names its plugin and no other
/// does. Saved agents and skills share the rule.
pub fn plugin_name_matches_origin<T>(
    origin: AgentDefinitionOrigin,
    plugin_name: Option<&T>,
) -> garde::Result {
    if (origin == AgentDefinitionOrigin::Plugin) == plugin_name.is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(
            "pluginName is present exactly when origin is plugin",
        ))
    }
}

/// Whether an origin and its provider agree: a provider's own entry names its provider and no
/// other does. Saved agents and skills share the rule.
pub fn origin_provider_matches_origin(
    origin: AgentDefinitionOrigin,
    origin_provider: Option<&ProviderId>,
) -> garde::Result {
    if (origin == AgentDefinitionOrigin::Provider) == origin_provider.is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(
            "originProvider is present exactly when origin is provider",
        ))
    }
}

/// Whether a listed entry names its provider, its plugin and its project exactly where its origin
/// and scope say. Listed agents and skills share the rule.
pub(crate) fn entry_names_its_origin_and_project<T>(
    origin: AgentDefinitionOrigin,
    origin_provider: Option<&ProviderId>,
    plugin_name: Option<&T>,
    scope: AgentDefinitionScope,
    project_id: Option<&ProjectId>,
) -> garde::Result {
    origin_provider_matches_origin(origin, origin_provider)?;
    plugin_name_matches_origin(origin, plugin_name)?;
    project_matches_scope(Some(scope), project_id)
}

/// Appends to `schema`'s `allOf` the rule that `member` is present exactly when `discriminant`
/// is `value`.
pub(crate) fn add_present_exactly_when(
    schema: &mut Schema,
    discriminant: &str,
    value: &str,
    member: &str,
) {
    push_all_of(
        schema,
        json!({
            "if": {
                "type": "object",
                "properties": { discriminant: { "const": value } },
                "required": [discriminant],
            },
            "then": required_member(member),
            "else": { "not": required_member(member) },
        }),
    );
}

/// The schema twin of [`project_matches_scope`], for a schema's `transform`.
pub(crate) fn add_project_scope_rule(schema: &mut Schema) {
    add_present_exactly_when(schema, "scope", "project", "projectId");
}

/// The schema twin of [`plugin_name_matches_origin`], for a schema's `transform`.
pub(crate) fn add_plugin_origin_rule(schema: &mut Schema) {
    add_present_exactly_when(schema, "origin", "plugin", "pluginName");
}

/// The schema twin of [`origin_provider_matches_origin`], for a schema's `transform`.
pub(crate) fn add_provider_origin_rule(schema: &mut Schema) {
    add_present_exactly_when(schema, "origin", "provider", "originProvider");
}

/// Declares a definition record: the members every stored definition carries, its bindings, and
/// the members the caller adds.
macro_rules! definition_record {
    (
        $(#[$meta:meta])*
        pub struct $name:ident { bindings: $bindings:ty, $($extra:tt)* }
    ) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[garde(allow_unvalidated)]
        $(#[$meta])*
        pub struct $name {
            /// The definition's id.
            pub definition_id: AgentDefinitionId,
            /// The name.
            pub name: ToolName,
            /// The description.
            pub description: String,
            /// A glyph key from the app's icon set; `null` is the generic agent mark.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<NonEmptyText>")]
            pub icon: Option<NonEmptyText>,
            /// One step of the hue wheel; `null` is no chosen hue.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<AgentAccentHue>")]
            pub accent_hue: Option<AgentAccentHue>,
            /// The bindings.
            #[garde(dive)]
            pub bindings: $bindings,
            /// The instructions.
            pub instructions: String,
            /// The goal, or `null` for none.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<String>")]
            pub goal: Option<String>,
            /// `null` is the driver's defaults, `[]` no tools, and a list exactly those, so "I did
            /// not choose" never reads as "I chose nothing".
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<Vec<ToolName>>")]
            pub tool_allowlist: Option<Vec<ToolName>>,
            /// The turns before the agent is stopped, or `null` for no cap.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
            pub turn_cap: Option<SafeInt<1>>,
            /// The agent's own hooks, or `null` for none.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<AgentHooks>")]
            pub hooks: Option<AgentHooks>,
            /// Where its memory lives, or `null` for no memory.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<AgentMemoryScope>")]
            pub memory_scope: Option<AgentMemoryScope>,
            /// When it was created.
            #[garde(dive)]
            pub created_at: WireInstant,
            /// When it last changed.
            #[garde(dive)]
            pub updated_at: WireInstant,
            $($extra)*
        }
    };
}

definition_record! {
    /// One saved definition, as our own agent files hold it.
    pub struct AgentDefinition { bindings: AgentDefinitionBindings, }
}

/// A binding's exact identifier in the calling provider's session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDefinitionCallForm {
    /// The configured provider that runs this binding.
    pub target_provider: ProviderId,
    /// Name reported by an active child.
    pub identifier: NonEmptyText,
    /// Name with the driver's mention prefix.
    pub text: NonEmptyText,
}

/// A project where a global agent or skill has a different provider switch from its account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectProviderVisibility {
    /// The project whose settings differ.
    pub project_id: ProjectId,
    /// The provider reporting the switch.
    pub provider: ProviderId,
    /// Whether the provider switches the entry off in this project.
    pub disabled: bool,
}

definition_record! {
    /// One definition as the list serves it: the record, where it lives, and its provider facts,
    /// none excluding another, since an orphaned record can also carry a load error.
    #[garde(custom(|entry: &Self, (): &()| entry_names_its_origin_and_project(
        entry.origin,
        entry.origin_provider.as_ref(),
        entry.plugin_name.as_ref(),
        entry.scope,
        entry.project_id.as_ref(),
    )))]
    #[schemars(transform = add_provider_origin_rule)]
    #[schemars(transform = add_plugin_origin_rule)]
    #[schemars(transform = add_project_scope_rule)]
    pub struct AgentDefinitionListEntry {
        bindings: AgentListedBindings,
        /// Invocation spellings by caller, with one form per supported target binding.
        pub call_forms: Record<ProviderId, Vec<AgentDefinitionCallForm>>,
        /// The suggested name for an editable copy, on live library rows only.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolName")]
        pub copy_name: Option<ToolName>,
        /// The driver interpreting native tool rules, including in imported definitions.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "ProviderId")]
        pub native_tool_provider: Option<ProviderId>,
        /// Which files it came from.
        pub origin: AgentDefinitionOrigin,
        /// The provider whose own agent files hold it, exactly when `origin` is `provider`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderId")]
        pub origin_provider: Option<ProviderId>,
        /// The plugin, exactly on a plugin's agent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ToolName")]
        pub plugin_name: Option<ToolName>,
        /// Every project or one.
        pub scope: AgentDefinitionScope,
        /// The project, exactly when `scope` is `project`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProjectId")]
        pub project_id: Option<ProjectId>,
        /// The record's file, or for an orphaned record the last path it was known at; shown,
        /// never a capability.
        pub source_path: FilesystemPath,
        /// The WSL 2 distribution the file is in, its path in Linux form; absent elsewhere.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WslPlace")]
        pub place: Option<WslPlace>,
        /// The memory folder left in place on deletion, when its location is known.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "FilesystemPath")]
        pub memory_path: Option<FilesystemPath>,
        /// A provider's file was renamed or deleted outside the app; the record keeps its extras
        /// until it is reattached or discarded.
        pub orphaned: bool,
        /// The provider's own configuration switches the agent off.
        pub disabled_in_provider: bool,
        /// Project exceptions to the global file's account setting, in project order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub project_visibility: Vec<ProjectProviderVisibility>,
        /// Each provider whose load of the file fails, with the reason; empty when every provider
        /// loads it.
        #[garde(dive)]
        pub load_errors: ProviderLoadErrors,
    }
}

/// One provider's failure to load a definition's file or a skill's folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderLoadError {
    /// The provider whose load fails.
    pub provider: ProviderId,
    /// Why it fails.
    pub reason: FreeFormText<AGENT_REASON_MAX_LEN>,
    /// The saved agent has only repair data. No binding can run from this source.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub source_unavailable: Option<True>,
}

impl ListKey for ProviderLoadError {
    type Key = ProviderId;
    const KEY_MEMBER: Option<&'static str> = Some("provider");

    fn list_key(&self) -> ProviderId {
        self.provider.clone()
    }

    // It carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// Every provider whose load of an entry fails, one failure per provider; empty when every
/// provider loads it. The listed agents and skills share it.
pub type ProviderLoadErrors = UniqueList<ProviderLoadError, 0, { usize::MAX }>;

/// Provider file restrictions for an independent conversation, including an explicit
/// empty tool list. A native rule is never a grant to an application tool or server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentNativeAccess {
    /// The provider that interprets these rules.
    pub provider_name: ProviderId,
    /// Tools the provider must exclude, including scoped rules.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<NonEmptyText>")]
    pub disallowed_tools: Option<Vec<NonEmptyText>>,
    /// The provider's own limit on agentic turns, separate from an application limit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub max_turns: Option<SafeInt<1>>,
}

/// The provider role selected for a conversation. Inline server credentials are
/// only read at launch, from the exact registered file this role came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentNativeRole {
    /// Provider-facing name, including any plugin namespace.
    pub name: String,
    /// The description at selection.
    pub description: String,
    /// Skills preloaded for this role.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<String>")]
    pub skills: Option<Vec<String>>,
    /// The provider's observer selection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub observer: Option<String>,
    /// Instructions sent to the observers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub observer_message: Option<String>,
    /// The provider's critical system reminder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub critical_reminder: Option<String>,
    /// Named server references without commands or credentials.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<String>")]
    pub servers: Option<Vec<String>>,
    /// Verified source revision required to load private declarations.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub inline_revision: Option<String>,
    /// The role's own first turn, only when chosen to lead a new session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "crate::wire::text::NulFreeText<{ usize::MAX }>")]
    pub initial_prompt: Option<crate::wire::text::NulFreeText<{ usize::MAX }>>,
}

/// What a running agent was started with, echoed on whichever reply started it: a record of the
/// start with the resolved binding, never a live view of the definition, which may have moved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentResolvedConfiguration {
    /// Absent for a general-purpose subagent with a delegated tool restriction.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentDefinitionId")]
    pub resolved_from_definition_id: Option<AgentDefinitionId>,
    /// The binding it resolved to.
    pub resolved_binding: AgentProviderBinding,
    /// The definition's chosen hue, which the agent wears for the session's life.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<AgentAccentHue>")]
    pub accent_hue: Option<AgentAccentHue>,
    /// The tool allowlist as applied.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<Vec<ToolName>>")]
    pub tool_allowlist: Option<Vec<ToolName>>,
    /// Native-file tool semantics and restrictions for the original provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentNativeAccess")]
    pub native_access: Option<AgentNativeAccess>,
    /// The captured native role, active only on its original provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentNativeRole")]
    pub native_role: Option<AgentNativeRole>,
    /// The hooks in effect at start.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<AgentHooks>")]
    pub hooks: Option<AgentHooks>,
    /// The memory scope in effect at start.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<AgentMemoryScope>")]
    pub memory_scope: Option<AgentMemoryScope>,
    /// The packed name whose notes follow this agent across providers and restarts.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<NonEmptyText>")]
    pub memory_name: Option<NonEmptyText>,
    /// The agent's own turn limit.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
    pub turn_cap: Option<SafeInt<1>>,
    /// The instructions as applied.
    pub instructions: String,
    /// The goal as applied.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<String>")]
    pub goal: Option<String>,
}

/// The TypeScript module of saved agents.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "agent/definition",
    doc: "Saved agents: the definition registry, the binding that says which provider runs an \
          agent, and the requests and refusals of the definition verbs.",
    definitions: &[
        Definition::read::<AgentDefinitionId>(),
        Definition::read::<AgentId>(),
        Definition::read::<binding::AgentProviderBinding>(),
        Definition::read::<binding::AgentBindingOverrides>(),
        Definition::read::<binding::AgentDefinitionBindings>(),
        Definition::read::<binding::AgentDefinitionBindingsDraft>(),
        Definition::read::<binding::AgentListedProviderBinding>(),
        Definition::read::<binding::AgentListedBindings>(),
        Definition::read::<AgentMemoryScope>(),
        Definition::read::<AgentAccentHue>(),
        Definition::read::<AgentHookGroup>(),
        inline_scalar_definition!(
            AgentHooks,
            "AgentHooks",
            "An agent's own hooks in the canonical hook form each driver translates: per event \
             name, the matcher groups."
        ),
        Definition::read::<AgentDefinitionScope>(),
        Definition::read::<AgentDefinitionOrigin>(),
        Definition::read::<ProviderLoadError>(),
        Definition::read::<AgentDefinition>(),
        Definition::read::<AgentDefinitionCallForm>(),
        Definition::read::<ProjectProviderVisibility>(),
        Definition::read::<AgentDefinitionListEntry>(),
        Definition::read::<AgentNativeAccess>(),
        Definition::read::<AgentNativeRole>(),
        Definition::read::<AgentResolvedConfiguration>(),
        Definition::read::<pages::AgentDefinitionSubscribeRequest>(),
        Definition::read::<pages::AgentDefinitionListRequest>(),
        Definition::read::<pages::AgentDefinitionCreateCall>(),
        Definition::read::<pages::AgentDefinitionUpdateCall>(),
        Definition::read::<pages::AgentDefinitionImportCall>(),
        Definition::read::<pages::AgentDefinitionReceipt>(),
        Definition::read::<pages::AgentDefinitionPageRequest>(),
        Definition::read::<pages::AgentDefinitionPageResponse>(),
        Definition::read::<pages::AgentDefinitionItem>(),
        Definition::read::<requests::AgentDefinitionListResponse>(),
        Definition::read::<requests::AgentDefinitionCreateRequest>(),
        Definition::read::<requests::AgentDefinitionCreateResponse>(),
        Definition::read::<requests::AgentDefinitionUpdateRequest>(),
        Definition::read::<requests::AgentDefinitionUpdateResponse>(),
        Definition::read::<requests::AgentDefinitionDeleteRequest>(),
        Definition::read::<requests::AgentDefinitionDeleteResponse>(),
        Definition::read::<requests::AgentDefinitionExportRequest>(),
        Definition::read::<requests::AgentDefinitionExportResponse>(),
        Definition::read::<requests::AgentDefinitionImportRequest>(),
        Definition::read::<requests::SkippedImportFile>(),
        Definition::read::<requests::AgentDefinitionImportResponse>(),
        Definition::read::<refusal::AgentDefinitionResolutionRefusedCode>(),
        Definition::read::<refusal::AgentDefinitionExportWriteFailedDetails>(),
        Definition::read::<refusal::AgentDefinitionResolutionRefusedDetails>(),
        Definition::read::<refusal::AgentDefinitionUpdateRefusedReason>(),
        Definition::read::<refusal::AgentDefinitionUpdateRefusedDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::AgentDefinitionListEntry;
    use crate::wire::attachment::{ReceivedError, parse_received};

    #[rstest]
    #[case::two_providers_fail(
        json!([
            { "provider": "claude", "reason": "The front matter is not YAML." },
            { "provider": "codex", "reason": "The name is too long." },
        ]),
        true
    )]
    #[case::one_provider_twice(
        json!([
            { "provider": "codex", "reason": "The front matter is not YAML." },
            { "provider": "codex", "reason": "The name is too long." },
        ]),
        false
    )]
    #[case::every_provider_loads(json!([]), true)]
    fn keeps_one_load_error_per_provider(#[case] load_errors: Value, #[case] is_taken: bool) {
        let sent = json!({
            "definitionId": "0190f1c4-7e3a-7b1c-9d2e-3f4a5b6c7d91",
            "name": "reviewer",
            "description": "Reviews a change.",
            "icon": null,
            "accentHue": null,
            "bindings": {
                "default": {
                    "providerName": "claude",
                    "modelId": "claude-opus-4-5",
                    "providerAccountId": null,
                    "effort": null,
                },
                "overrides": [],
            },
            "instructions": "Review the change.",
            "goal": null,
            "toolAllowlist": null,
            "turnCap": null,
            "hooks": null,
            "memoryScope": null,
            "createdAt": "2026-11-14T10:00:00.000Z",
            "updatedAt": "2026-11-14T10:00:00.000Z",
            "origin": "ours",
            "scope": "global",
            "sourcePath": "/tmp/agents/reviewer.md",
            "orphaned": false,
            "disabledInProvider": false,
            "callForms": {"claude":[{
                "targetProvider": "claude",
                "identifier": "sidekicks:reviewer",
                "text": "@agent-sidekicks:reviewer",
            }]},
            "loadErrors": load_errors,
        });
        let bytes = serde_json::to_vec(&sent).expect("the case serializes");
        let parsed = parse_received::<AgentDefinitionListEntry>(&bytes, Vec::new());
        if is_taken {
            let entry = parsed.expect("an entry with one failure per provider reads");
            let written = serde_json::to_value(&entry).expect("an entry serializes");
            assert_eq!(written, sent, "an accepted entry writes back as sent");
        } else {
            assert!(
                matches!(parsed, Err(ReceivedError::Rule { .. })),
                "a provider's second failure is refused: {parsed:?}"
            );
        }
    }
}
