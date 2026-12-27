//! A draft's lead settings and the provider catalogs. Lists group models and modes by provider
//! because the same id can mean different things on different providers.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::AgentId;
use crate::agent::definition::binding::ProviderToken;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::methods;
use crate::project::ProjectId;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::driver::capabilities::{ProviderMode, ProviderModel};
use crate::provider::driver::commands::{ProviderCommandBinding, ProviderCommandListResponse};
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::session::controls::methods::{PermissionLevel, SessionMode};
use crate::session::directory::SessionLead;
use crate::session::id::SessionId;
use crate::session::inspector::SessionCompactionBound;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::Never;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest short identifier or label: a model's and a mode's id and name, and the words
    /// in its capabilities, effort levels and output-speed levels.
    pub const PROVIDER_WIRE_TOKEN_MAX_LEN: usize = 128;
    /// The longest opaque provider handle a client echoes back, roomier than a token, because
    /// refusing a real handle would make a valid request unsendable.
    pub const PROVIDER_WIRE_HANDLE_MAX_LEN: usize = 256;
    /// The longest reason the person gives on an interrupt or a cancel.
    pub const PROVIDER_WIRE_REASON_MAX_LEN: usize = 512;
    /// The longest contract version a driver reports, where the daemon reads and stores it.
    pub const PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN: usize = 64;
    /// The refusal of a provider operation that outlived its deadline.
    PROVIDER_TIMEOUT_CODE = RefusalCode::ProviderTimeout;
    /// The provider is unavailable for this request.
    PROVIDER_UNAVAILABLE_CODE = RefusalCode::ProviderUnavailable;
}

/// The lead's destination and optional model pick. An existing session supplies the folder and
/// bound account. A draft uses the named account or the provider's current account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderLeadReadRequest {
    /// The provider the picker is reading.
    pub provider: ProviderId,
    /// Preview a fresh session from this plan's session. Its folder and the provider's
    /// current account determine the destination, ignoring draft and live-session picks.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub fresh_from_session_id: Option<SessionId>,
    /// The account chosen for a draft, absent to follow the current account. A session uses its own.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub provider_account_id: Option<ProviderAccountId>,
    /// The session whose current lead is being read, absent for a draft.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub session_id: Option<SessionId>,
    /// The attached project, absent for a chat.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectId")]
    pub project_id: Option<ProjectId>,
    /// The selected or remembered model.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub model_id: Option<ProviderToken>,
    /// The selected larger window, in tokens.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub larger_window: Option<SafeInt<1>>,
}

/// The controls the session opened with, independent of later changes and current defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionComposerStart {
    /// The original choices, including defaults reported when the provider opened.
    pub lead: SessionLead,
    /// False if the model and window were a preview the provider never confirmed.
    pub model_confirmed: bool,
    /// The level the session actually started at.
    pub permission_level: PermissionLevel,
    /// The mode in effect on activation.
    pub session_mode: SessionMode,
}

/// The lead's settings, resolved by its provider without sending a turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderLeadReadResponse {
    /// Available on the current session's lead read when its opening is known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionComposerStart")]
    pub session_start: Option<SessionComposerStart>,
    /// The account and conversation to which a session effort command applies.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "crate::agent::provider_binding::EffortScope")]
    pub effort_scope: Option<crate::agent::provider_binding::EffortScope>,
    /// The model the draft opens on.
    pub model_id: ProviderToken,
    /// The larger window in tokens, absent for the model's default window.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub larger_window: Option<SafeInt<1>>,
    /// The person's effort, or `null` where the provider chooses.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<ProviderToken>")]
    pub effort: Option<ProviderToken>,
    /// The permission level the project starts at.
    pub permission_level: PermissionLevel,
    /// Whether the provider starts in Build or Plan.
    pub session_mode: SessionMode,
    /// The levels on this account, model and system, including a temporarily unavailable sandbox.
    pub modes: Vec<PermissionLevel>,
    /// The provider's own warning when it could not read settings and chose Read-only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_warning: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// Whether it is Windows, rather than this account, that rules out Sandboxed.
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    pub sandbox_unavailable_on_windows: bool,
    /// The provider's reason where Sandboxed is temporarily unavailable.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub sandbox_unavailable_reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// The model's window, threshold and known stops, or `null` until the provider reports them.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SessionCompactionBound>")]
    pub compaction: Option<SessionCompactionBound>,
    /// The extra folders the person's own settings make writable in the sandbox.
    pub additional_writable_folders: Vec<FilesystemPath>,
}

/// A session uses its own account. A workflow can preview the account assigned to its
/// agent. The two scopes are mutually exclusive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum ProviderModelListRequest {
    /// The session's catalog or the ordinary list of providers on their current accounts.
    Catalog {
        /// The session whose lead selects the account.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionId")]
        session_id: Option<SessionId>,
    },
    /// Only the provider and account selected for this binding.
    Binding {
        /// The provider and its registered account.
        payer: ProviderCommandBinding,
    },
}

/// The request of `provider.mode.list`: the session whose level control reads the report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderModeListRequest {
    /// The session.
    pub session_id: SessionId,
}

/// Why one provider's models or modes could not be read: the refusal its read answered with, and
/// the provider's own words where it gave any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderReadFailure {
    /// The refusal's code, as a JSON-RPC error's `data.type` carries it.
    pub code: String,
    /// What the provider said, where it said anything.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// Declares one arm of a provider's outcome in the `provider.model.list` or `provider.mode.list`
/// reply, the provider it names written once.
macro_rules! provider_report_arm {
    ($(#[doc = $doc:literal])+ $name:ident { $($arm_member:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        pub struct $name {
            /// The provider.
            pub provider_name: ProviderId,
            $($arm_member)*
        }
    };
}

provider_report_arm! {
    /// A provider whose catalog was read: its models, with no session named those its current
    /// account's read listed.
    ProviderModelsListed {
        /// Every model the provider lists, in its own order, with its id and display name.
        pub models: Vec<ProviderModel>,
        /// Only a failed read carries a failure.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub failure: Option<Never>,
    }
}

provider_report_arm! {
    /// A provider whose catalog could not be read: why, never an empty catalog.
    ProviderModelsFailed {
        /// Why the read failed.
        pub failure: ProviderReadFailure,
        /// Only a read catalog carries models.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub models: Option<Never>,
    }
}

/// One installed provider's outcome in the `provider.model.list` reply: its models, or the failure
/// its catalog's read answered, so one provider's outage never hides another's models. With no
/// session named, a missing or signed-out default account reports a failure. Each available
/// provider lists models once on its default account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ProviderModelReport {
    /// The catalog was read.
    Listed(ProviderModelsListed),
    /// The catalog's read failed.
    Failed(ProviderModelsFailed),
}

/// The requested binding's catalog, or all installed providers in table order with the
/// session's own provider first where a session is named.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderModelListResponse {
    /// The groups.
    pub providers: Vec<ProviderModelReport>,
}

provider_report_arm! {
    /// A provider whose modes were read: its modes.
    ProviderModesListed {
        /// Its modes.
        pub modes: Vec<ProviderMode>,
        /// Only a failed read carries a failure.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub failure: Option<Never>,
    }
}

provider_report_arm! {
    /// A provider whose modes could not be read: why, never an empty list.
    ProviderModesFailed {
        /// Why the read failed.
        pub failure: ProviderReadFailure,
        /// Only a read list carries modes.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub modes: Option<Never>,
    }
}

/// One installed provider's outcome in the `provider.mode.list` reply: its modes, or the failure
/// their read answered, so one provider's outage never hides another's modes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ProviderModeReport {
    /// The modes were read.
    Listed(ProviderModesListed),
    /// The modes' read failed.
    Failed(ProviderModesFailed),
}

/// The reply of `provider.mode.list`: one outcome per installed provider, the session's own
/// provider first, then the provider table's order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderModeListResponse {
    /// The groups.
    pub providers: Vec<ProviderModeReport>,
}

/// The request of `provider.command.list`: the commands and skills one agent's providers
/// publish, one group per live binding the agent holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderCommandListRequest {
    /// The session, the scope checked first.
    pub session_id: SessionId,
    /// The agent within it.
    pub agent_id: AgentId,
}

methods! {
    /// The driver methods a client calls: their names, how each answers, and their shapes.
    pub const PROVIDER_DRIVER_METHOD_DESCRIPTORS = [
        /// Resolves the current lead's controls for a draft or an existing session.
        ProviderLeadRead = query "provider.lead.read" {
            mutating: false,
            params: ProviderLeadReadRequest,
            result: ProviderLeadReadResponse,
            refusals: [
                SessionNotFound,
                ProjectNotFound,
                ProviderNotFound,
                ProviderAccountNotRegistered,
                ProviderAccountNotFound,
                ProviderAccountCredentialHomeUnavailable,
                RepoMountNotFound,
                RepoMountOutsideTrustEnvelope,
                RepoMountRootResolutionFailed,
                SessionWorkingFolderMissing,
                SessionWorkingFolderIdentityMismatch,
                SessionWorktreeBranchGone,
                AgentProviderAxisInvalid,
                SessionChangeRefused,
                ProviderCapabilityUnsupported,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// Lists each installed provider's models, for a session's model control or, with no
        /// session named, for a page that has none.
        ProviderModelList = query "provider.model.list" {
            mutating: false,
            params: ProviderModelListRequest,
            result: ProviderModelListResponse,
            refusals: [SessionNotFound, SessionChangeRefused, ProviderNotFound,ProviderAccountNotFound, ProviderAccountNotAuthenticated, ProviderUnavailable, ProviderTimeout],
        },
        /// Lists each provider's modes for a session's level control.
        ProviderModeList = query "provider.mode.list" {
            mutating: false,
            params: ProviderModeListRequest,
            result: ProviderModeListResponse,
            refusals: [SessionNotFound, ProviderUnavailable, ProviderTimeout],
        },
        /// Lists the commands and skills an agent's providers publish.
        ProviderCommandList = query "provider.command.list" {
            mutating: false,
            params: ProviderCommandListRequest,
            result: ProviderCommandListResponse,
            refusals: [
                SessionNotFound,
                AgentNotFound,
                ProviderNotFound,
                ProviderUnavailable,
                ProviderCapabilityUnsupported,
                ProviderTimeout,
            ],
        },
    ];
}

/// The TypeScript module of the driver methods.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/driver/methods",
    doc: "The draft lead read and the model, mode and command lists grouped by provider.",
    definitions: &[
        Definition::read::<ProviderLeadReadRequest>(),
        Definition::read::<SessionComposerStart>(),
        Definition::read::<ProviderLeadReadResponse>(),
        Definition::read::<ProviderModelListRequest>(),
        Definition::read::<ProviderModeListRequest>(),
        Definition::read::<ProviderReadFailure>(),
        Definition::read::<ProviderModelsListed>(),
        Definition::read::<ProviderModelsFailed>(),
        Definition::read::<ProviderModelReport>(),
        Definition::read::<ProviderModelListResponse>(),
        Definition::read::<ProviderModesListed>(),
        Definition::read::<ProviderModesFailed>(),
        Definition::read::<ProviderModeReport>(),
        Definition::read::<ProviderModeListResponse>(),
        Definition::read::<ProviderCommandListRequest>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PROVIDER_DRIVER_METHOD_DESCRIPTORS],
};
