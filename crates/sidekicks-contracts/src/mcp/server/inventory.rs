//! What the daemon reports about a binding: one inventory row, each live session's observation of
//! it, and each of its tools' settings in force with where they came from.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::json;
use strum::{IntoStaticStr, VariantArray};

use crate::error::ERROR_MESSAGE_MAX_LEN;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::mcp::server::config::McpServerConfigView;
use crate::mcp::server::{
    McpApprovalMode, McpServerBindingId, McpServerStatus, McpToolDescription, McpToolName,
    McpToolTitle, binding_addressed,
};
use crate::place::PlacedPath;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::driver::runtime_binding::RuntimeBindingId;
use crate::release_manifest::Sha256Hex;
use crate::schema::{push_all_of, required_member};
use crate::session::id::SessionId;
use crate::wire::instant::WireInstant;
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::FreeFormText;
use crate::wire::{Never, True, literal};

/// One live session's observation of one binding, kept per session because two sessions'
/// connections to one binding can disagree, and one verdict would hide a partial outage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(Self::keeps_failure_reason_on_failed))]
#[schemars(transform = add_failure_reason_rule)]
pub struct McpServerLegStatus {
    /// The session.
    pub session_id: SessionId,
    /// The runtime binding the observation came from.
    pub binding_id: RuntimeBindingId,
    /// What the session saw.
    pub status: McpServerStatus,
    /// When it saw it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub observed_at: Option<WireInstant>,
    /// Why the session saw it fail, where the daemon knows; only on a failed leg.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpServerFailedReason")]
    pub failed_reason: Option<McpServerFailedReason>,
}

impl McpServerLegStatus {
    /// Whether a failure reason sits only on a failed leg.
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "garde passes a check's context by reference"
    )]
    fn keeps_failure_reason_on_failed(&self, (): &()) -> garde::Result {
        is_failure_reason_on_failed(self.status, self.failed_reason.as_ref())
    }
}

/// Why a session saw a server fail, where the daemon knows a reason the person can act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpServerFailedReason {
    /// The command or its arguments name a Windows program, which cannot run in the WSL 2
    /// distribution the session runs in; the leg's session names the distribution.
    CommandNotRunnable,
}

/// Where a provider's own configuration takes a declaration's place, switches it off or keeps it
/// out, as a project root, a settings file or a managed layer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum McpOverrideOrigin {
    /// A project root, or the settings file whose entry overrides the declaration, switches it
    /// off or keeps it out.
    Placed(PlacedPath),
    /// An administrator's layer, whether in a file or provided by the organization.
    ManagedLayer(McpManagedLayer),
}

/// Where an administrator set a rule and which account it applies to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpManagedLayer {
    /// Where the layer comes from.
    pub managed_layer: McpManagedLayerKind,
    /// The account where the provider observed the restriction, absent for machine-wide rules.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub provider_account_id: Option<ProviderAccountId>,
    /// The provider's own explanation of the restriction, where it reports one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub disabled_reason: Option<String>,
}

/// Where the administrator's layer comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpManagedLayerKind {
    /// A device-management profile the computer's administrator installed.
    DeviceManagement,
    /// The organization's policy the provider fetches from its own service.
    OrganizationCloud,
    /// The organization's settings file.
    AdministratorFile,
}

// An origin's read holds every rule it has.
impl ListKey for McpOverrideOrigin {
    type Key = Self;

    fn list_key(&self) -> Self {
        self.clone()
    }

    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// The interrupted-call classes a person can assign to a tool. `manualReconcileOnly` is the floor
/// a tool reads with no assignment, so it is cleared to, never set.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum McpAssignableIdempotencyClass {
    /// Safe to repeat.
    Idempotent,
    /// Undoable.
    Compensable,
}

literal! {
    /// The interrupted-call class a server's own reading holds: the floor.
    pub enum McpServerIdempotencyClass = "manualReconcileOnly";
}

/// One tool's override as `mcp.toolOverride.update` sets it, by facet: at least one facet is
/// present, and an absent facet is left as it stands. What a tool reads in force is its
/// [`McpToolReading`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(override_sets_a_facet))]
#[schemars(transform = add_sets_a_facet_rule)]
pub struct McpToolOverride {
    /// The tool.
    pub tool_name: McpToolName,
    /// Whether the tool is on.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub enabled: Option<bool>,
    /// The approval mode pinned on it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpApprovalMode")]
    pub approval_mode: Option<McpApprovalMode>,
    /// The interrupted-call class assigned to it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpAssignableIdempotencyClass")]
    pub idempotency_class: Option<McpAssignableIdempotencyClass>,
}

/// Whether an override sets at least one facet.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
fn override_sets_a_facet(tool_override: &McpToolOverride, (): &()) -> garde::Result {
    let sets_a_facet = tool_override.enabled.is_some()
        || tool_override.approval_mode.is_some()
        || tool_override.idempotency_class.is_some();
    if sets_a_facet {
        Ok(())
    } else {
        Err(garde::Error::new(
            "a tool override sets at least one of enabled, approvalMode or idempotencyClass",
        ))
    }
}

/// The schema twin of [`override_sets_a_facet`].
fn add_sets_a_facet_rule(schema: &mut Schema) {
    let facets: Vec<_> = MCP_TOOL_OVERRIDE_FACETS
        .iter()
        .map(|facet| required_member(facet.as_str()))
        .collect();
    push_all_of(schema, json!({ "anyOf": facets }));
}

/// One facet of a tool override, as `mcp.toolOverride.clear` names the one it clears.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum McpToolOverrideFacet {
    /// Whether the tool is on.
    Enabled,
    /// The approval mode.
    ApprovalMode,
    /// The interrupted-call class.
    IdempotencyClass,
}

impl McpToolOverrideFacet {
    /// The facet's wire name, which is also its member's name on an override.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::ApprovalMode => "approvalMode",
            Self::IdempotencyClass => "idempotencyClass",
        }
    }
}

/// Every tool override facet, in declaration order.
pub const MCP_TOOL_OVERRIDE_FACETS: &[McpToolOverrideFacet] = McpToolOverrideFacet::VARIANTS;

/// One per-tool value in force, as the daemon resolved it, and where it came from. Under an
/// override it also carries `serverValue`, the server's own value that clearing the override
/// returns to, so a client choosing that value clears the facet rather than setting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "source",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[schemars(inline)]
pub enum McpToolSetting<OverrideValue, ServerValue> {
    /// The server's own value.
    Server {
        /// The value.
        value: ServerValue,
    },
    /// An override set on the page.
    Override {
        /// The value.
        value: OverrideValue,
        /// The server's own value, which clearing the override returns to.
        server_value: ServerValue,
    },
}

/// The daemon resolves each tool's settings from the server's declaration and any saved override.
/// An unset approval mode reads the provider's default and an unset interrupted-call class reads
/// `manualReconcileOnly`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpToolReading {
    /// The original name used for dispatch and overrides.
    pub tool_name: McpToolName,
    /// The same `PascalCase` word a call uses when the tool's own name yields one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub tool_word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The server's title for this tool, in its original casing, when listed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpToolTitle")]
    pub title: Option<McpToolTitle>,
    /// Whether the server's latest tool list includes this tool. Settings retains unlisted tools
    /// with a saved override so the person can still clear it.
    pub is_listed: bool,
    /// The tool's description in its server's words, from the newest list of the server's tools,
    /// cut to its cap; absent where the server gives none or only blank text, or where that list
    /// does not name the tool.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpToolDescription")]
    pub description: Option<McpToolDescription>,
    /// Whether it is on.
    pub enabled: McpToolSetting<bool, bool>,
    /// Its approval mode.
    pub approval_mode: McpToolSetting<McpApprovalMode, McpApprovalMode>,
    /// Its interrupted-call class.
    pub idempotency_class: McpToolSetting<McpAssignableIdempotencyClass, McpServerIdempotencyClass>,
}

/// Whether a failure reason sits only on a failed leg.
fn is_failure_reason_on_failed(
    status: McpServerStatus,
    failed_reason: Option<&McpServerFailedReason>,
) -> garde::Result {
    if failed_reason.is_none() || status == McpServerStatus::Failed {
        Ok(())
    } else {
        Err(garde::Error::new(
            "failedReason is carried only on a failed leg",
        ))
    }
}

/// The schema twin of [`is_failure_reason_on_failed`].
fn add_failure_reason_rule(schema: &mut Schema) {
    push_all_of(
        schema,
        json!({
            "if": {
                "type": "object",
                "properties": { "status": { "not": { "const": "failed" } } },
                "required": ["status"],
            },
            "then": { "type": "object", "properties": { "failedReason": false } },
        }),
    );
}

/// Declares one inventory arm: the binding, what an entry carries whether or not the binding
/// store answered, and the members the caller adds. `status` is the daemon's aggregate over
/// `legs`, or what a read outside every session decided: the machine probe's reading or the
/// provider's own verdict on the server's plugin. A leg's failure reason sits only on a failed leg.
macro_rules! inventory_entry {
    ($(#[$meta:meta])+ pub enum $name:ident { $($extra:tt)* }) => {
        binding_addressed! {
            $(#[$meta])+
            pub enum $name in every scope {
                /// The binding's id, which places a status notice on this row.
                server_binding_id: McpServerBindingId,
                /// The redacted declaration.
                config: McpServerConfigView,
                /// The status folded over the legs, or decided by a read outside every session.
                status: McpServerStatus,
                /// Each live session's observation.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Vec<McpServerLegStatus>")]
                #[garde(dive)]
                legs: Option<Vec<McpServerLegStatus>>,
                /// When the status was last observed; for a status the provider's verdict on the
                /// server's plugin decides, the time of this read.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "WireInstant")]
                #[garde(dive)]
                observed_at: Option<WireInstant>,
                /// Why the server reads `failed`, from the deciding stdio leg, the machine
                /// probe or the provider's verdict on the plugin that declares the server.
                /// Present only while that reading decides the failure, with no credential,
                /// address query or file path in it.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "FreeFormText<ERROR_MESSAGE_MAX_LEN>")]
                failure_reason: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
                /// The provider's reported state or the service's held sign-in.
                is_signed_in: bool,
                /// A provider-owned flow cannot carry the proof required by the server.
                proof_of_possession_required: bool,
                /// The provider's description of a connector, when it supplies one.
                #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
                #[schemars(with = "String")]
                description: Option<String>,
                /// A human-readable label where the server name is an opaque provider identifier.
                #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
                #[schemars(with = "String")]
                display_name: Option<String>,
                /// The owning plugin's readable name and marketplace, separate from its binding.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "String")]
                plugin_label: Option<String>,
                /// Whether write-only arguments were withheld from the declaration.
                has_secret_args: bool,
                /// Whether this server accepts a sign-in through the app.
                can_sign_in: bool,
                /// Whether this read identifies an existing grant that can be revoked.
                can_sign_out: bool,
                /// Whether the provider runs the sign-in in its own service.
                sign_in_by_provider: bool,
                /// Opaque comparison of the binding, sign-in owner and target, echoed by its actions.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "Sha256Hex")]
                observed_sign_in: Option<Sha256Hex>,
                /// Each of the provider's policies that keeps the server out of sessions.
                kept_out_by: Vec<crate::mcp::server::policy::McpPolicyKeepOut>,
                /// Where another declaration of this provider takes this one's place, by the
                /// provider's order: a project root, with the distribution it is in, where a
                /// project's `local` binding wins over its `project` one, either over the `user`
                /// one, matched by server name, or, on a provider that matches that way, a plugin's
                /// server or a connector that points at the same address or command; or the
                /// settings file, the person's or a project's, or the administrator's layer written
                /// in no file, whose entry overrides a lower layer's server field by field. Absent
                /// where it is used wherever it applies.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "UniqueList<McpOverrideOrigin, 1, { usize::MAX }>")]
                #[garde(dive)]
                superseded_in: Option<UniqueList<McpOverrideOrigin, 1, { usize::MAX }>>,
                /// Where the server is switched off: the project roots, each with its
                /// distribution, where the provider's own per-project list or, on a connector or an
                /// organization's server, the daemon's per-project switch keeps it out of those
                /// projects' sessions; or the settings file, or the administrator's layer written
                /// in no file, whose entry switches it off. Absent where nothing switched it off,
                /// and on a connector or an organization's server while the binding store, which
                /// keeps its switch, is unavailable.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "UniqueList<McpOverrideOrigin, 1, { usize::MAX }>")]
                #[garde(dive)]
                disabled_in: Option<UniqueList<McpOverrideOrigin, 1, { usize::MAX }>>,
                /// Whether the account's organization manages the connector's sign-in, as the
                /// provider's own connector list reads it. Present only on a connector whose list
                /// was read; absent on every other row and where the list could not be read, which
                /// a client renders as unknown, never as not managed.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "bool")]
                organization_managed: Option<bool>,
                $($extra)*
            }
        }
    };
}

inventory_entry! {
    /// An inventory row whose binding store answered.
    pub enum McpAnsweredInventoryEntry {
        /// Never present: the store answered.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        binding_store_unavailable: Option<Never>,
        /// Whether the binding is on.
        enabled: bool,
        /// The server's listed tools followed by any unlisted tools with saved overrides.
        tools: Vec<McpToolReading>,
    }
}

inventory_entry! {
    /// An inventory row while the binding store is unavailable: the members that need the store
    /// are absent, not `false`, `unknown` or an empty list, so no made-up verdict exists. A
    /// binding whose switch the daemon keeps in the store leaves `enabled` out.
    pub enum McpStoreUnavailableInventoryEntry {
        /// Always `true`.
        binding_store_unavailable: True,
        /// Whether the binding is on, as the provider's own config says; absent where the switch
        /// lives in the store.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "bool")]
        enabled: Option<bool>,
    }
}

/// One inventory row: the binding and what is known about it. A client renders an absent member
/// as unknown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum McpServerInventoryEntry {
    /// The binding store answered.
    Answered(#[garde(dive)] McpAnsweredInventoryEntry),
    /// The binding store did not answer.
    StoreUnavailable(#[garde(dive)] McpStoreUnavailableInventoryEntry),
}
