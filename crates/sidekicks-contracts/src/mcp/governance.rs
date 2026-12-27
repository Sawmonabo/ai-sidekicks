//! The `mcp.*` method table, the status notice and the sign-in event payload. A notice or a payload
//! names a binding to a person by its provider, scope and server name, never its folder, which is
//! a path on this machine; a status notice also carries the binding's path-free id, which places
//! it on its `mcp.server.list` row.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::refusal::RefusalCode;
use crate::keychain::KeychainRefusalCause;
use crate::mcp::server::inventory::McpOverrideOrigin;
use crate::mcp::server::policy::McpKeepOutPolicy;
use crate::mcp::server::registry::{McpRegistrySearchRequest, McpRegistrySearchResponse};
use crate::mcp::server::requests::{
    McpServerDeleteRequest, McpServerDeleteResponse, McpServerEnabledUpdateRequest,
    McpServerListRequest, McpServerListResponse, McpServerMutationResponse, McpServerReadResponse,
    McpServerReconnectRequest, McpServerReconnectResponse, McpServerSignInRequest,
    McpServerSignInResponse, McpServerSignOutRequest, McpServerUpsertRequest,
    McpToolOverrideClearRequest, McpToolOverrideMutationResponse, McpToolOverrideUpdateRequest,
};
use crate::mcp::server::{
    McpBindingScope, McpServerBindingId, McpServerBindingRef, McpServerName, McpServerStatus,
};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::runtime_binding::RuntimeBindingId;
use crate::provider::id::ProviderId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;
use crate::wire::{Never, literal};

literal! {
    /// The `type` of a status notice.
    pub enum McpServerStatusChangedType = "mcp.server.status.changed";
}

/// Declares the status notice: each origin's arm repeats the notice's members, then adds its own.
macro_rules! status_notice {
    (
        $(#[doc = $doc:literal])+
        pub enum $name:ident {
            $($(#[doc = $arm_doc:literal])+ $arm:ident { $($extra:tt)* },)+
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(
            tag = "origin",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        pub enum $name {$(
            $(#[doc = $arm_doc])+
            $arm {
                /// Always `mcp.server.status.changed`.
                #[serde(rename = "type")]
                notice_type: McpServerStatusChangedType,
                /// The provider.
                provider: ProviderId,
                /// The binding's scope.
                scope: McpBindingScope,
                /// The server's name.
                server_name: McpServerName,
                /// The binding's id, the same as on its `mcp.server.list` entry, which places
                /// every notice on that row; the audit ref names the binding to a person.
                server_binding_id: McpServerBindingId,
                /// The status before.
                previous_status: McpServerStatus,
                /// The status now.
                status: McpServerStatus,
                /// Why it failed, where the provider said.
                #[serde(
                    default,
                    skip_serializing_if = "Option::is_none",
                    deserialize_with = "crate::wire::present"
                )]
                #[schemars(with = "String")]
                failure_reason: Option<String>,
                $($extra)*
            },
        )+}
    };
}

status_notice! {
    /// `mcp.server.status.changed`, the live notice of a server update on `mcp.subscribe`,
    /// written to no log, tagged on `origin`, placed on its row by `serverBindingId`: a
    /// `sessionFeed` notice names the session and the live leg that reported, its two
    /// statuses that leg's, so a page updates that leg's line; a `sessionEnded` notice names the
    /// session whose leg left, its `status` the aggregate over the legs that remain; a
    /// `machineProbe` notice carries the probe's own readings and names neither.
    /// Equal statuses can mark a change to the current tool list or failure text.
    pub enum McpServerStatusChangedNotice {
        /// A session's live leg reported a change.
        SessionFeed {
            /// The session.
            session_id: SessionId,
            /// The live leg.
            binding_id: RuntimeBindingId,
            /// When the leg's reading was observed.
            observed_at: WireInstant,
        },
        /// A session's leg left the aggregate: the session closed, its driver exited, the leg
        /// moved to another binding or the server was switched off for it; a page drops that leg
        /// and reads nothing again.
        SessionEnded {
            /// The session whose leg left.
            session_id: SessionId,
            /// The leg that left.
            binding_id: RuntimeBindingId,
        },
        /// The daemon's own probe's reading changed.
        MachineProbe {
            /// Never present: no session saw it.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "Never")]
            session_id: Option<Never>,
            /// Never present: no live leg saw it.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "Never")]
            binding_id: Option<Never>,
        },
    }
}

/// How a sign-in ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpServerSignInOutcome {
    /// Signed in.
    Success,
    /// Not signed in.
    Failure,
}

/// Why a write to a provider's own config lost to a concurrent edit: the
/// `mcp.server.configWriteConflict` refusal's `data.fields.reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpServerConfigWriteConflictReason {
    /// The provider refused the write's expected version as stale; `data.fields` carries
    /// `expectedVersion` and `currentVersion` so the caller can read the config again.
    StaleVersion,
    /// The provider's config file no longer holds what the daemon last read, so the edit was not
    /// written and the file was left as it was.
    ConfigFileChanged,
    /// Another writer changed the binding's entry in the provider's config after the daemon read
    /// it, so the provider holds that writer's entry and not this change.
    EntryChanged,
}

/// Why the daemon cannot sign in to a binding's server, or sign out of it: the
/// `mcp.server.signInUnsupported` refusal's `data.fields.reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpServerSignInUnsupportedReason {
    /// The binding is a program the provider starts or a provider account's connector.
    NotReachedAtAddress,
    /// The address the binding's sign-in settings name for its authorization server's metadata
    /// does not parse as an address.
    MetadataAddressUnreadable,
    /// The address the binding's sign-in settings name for its authorization server's metadata
    /// is not an `https:` address.
    MetadataAddressNotHttps,
    /// The address the binding's entry declares does not read as a web address once its
    /// variables are filled.
    AddressUnreadable,
    /// The server publishes no protected-resource or authorization-server metadata.
    NoSignInRoute,
    /// The authorization server's metadata names nothing the daemon's client can use.
    UnusableMetadata,
    /// The authorization server's metadata does not list `S256` among its PKCE methods.
    NoS256Challenge,
    /// The client the server's owner issued names a callback the daemon cannot serve.
    OwnerCallbackUnserved,
    /// The server does not admit the daemon's own client, and no provider's flow signs in to it.
    NoProviderFlow,
    /// A provider-owned flow cannot use this server's proof-bound token.
    ProofOfPossessionRequired,
}

/// Why the daemon's receipt key could not be used: one `mcp.bindingStoreUnavailable` cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpReceiptKeyCause {
    /// The receipt key no longer matched what the daemon's receipts were made under, so a new one
    /// was made and every unfinished change was answered with this failure; a retry under the same
    /// idempotency key answers it again, so the change is sent again under a new one.
    ReceiptKeyLost,
}

/// Why the key a signed-in server's address digest is taken under could not be used: one
/// `mcp.bindingStoreUnavailable` cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpAddressKeyCause {
    /// The address key's keychain item holds no key; it is left as it is, since every sign-in is
    /// filed under its digests, and no MCP change is made until it is repaired or removed.
    AddressKeyDamaged,
}

/// The `mcp.bindingStoreUnavailable` refusal's `data.fields.cause`: the receipt key's cause, the
/// address key's, or the keychain's when it could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum McpBindingStoreUnavailableCause {
    /// The receipt key was lost.
    ReceiptKey(McpReceiptKeyCause),
    /// The address key could not be used.
    AddressKey(McpAddressKeyCause),
    /// The keychain holding the receipt key is locked or cannot be used.
    Keychain(KeychainRefusalCause),
}

/// The payload of `mcp.server.signIn.completed`: how a sign-in ended. A sign-in that fails after
/// `mcp.server.signIn` has answered arrives here as `failure`, never as a late error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerSignInCompletedPayload {
    /// The original sign-in press, distinguishing successive attempts on the same row.
    pub client_idempotency_key: crate::wire::id::ClientUuid,
    /// The exact inventory row, including its project, distribution or provider account.
    pub server_binding_id: crate::mcp::server::McpServerBindingId,
    /// The provider.
    pub provider: ProviderId,
    /// The binding's scope.
    pub scope: McpBindingScope,
    /// The server's name.
    pub server_name: McpServerName,
    /// How it ended.
    pub outcome: McpServerSignInOutcome,
    /// Why it failed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub failure_reason: Option<String>,
    /// The session the sign-in was started from.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub initiating_session_id: Option<SessionId>,
}

/// The `mcp.server.configFileInvalid` refusal's `data.fields`: the binding the write was for and
/// the provider's config files. It is the one MCP refusal detail whose paths leave the daemon
/// unredacted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerConfigFileInvalidDetails {
    /// The provider.
    pub provider: ProviderId,
    /// The binding's scope.
    pub scope: McpBindingScope,
    /// The server's name.
    pub server_name: McpServerName,
    /// The paths of the config's layers the provider reported on the read before the write; a
    /// layer with no file is named by its kind. A path read from the provider's words never goes
    /// in.
    pub config_files: Vec<String>,
    /// The provider's own answer, absent for a local config read failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// The `mcp.server.blockedByPolicy` refusal's `data.fields`: the server, the policy that keeps it
/// out and where that policy is set, and the provider's own words where it gave any. A path in
/// `origin` leaves the daemon redacted, as in every refusal but a config file's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerBlockedByPolicyDetails {
    /// The provider.
    pub provider: ProviderId,
    /// The server's name.
    pub server_name: McpServerName,
    /// The policy that keeps the server out.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpKeepOutPolicy")]
    pub policy: Option<McpKeepOutPolicy>,
    /// Where the policy is set.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpOverrideOrigin")]
    pub origin: Option<McpOverrideOrigin>,
    /// The provider's own words, where its own command refused the server.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

methods! {
    /// Every `mcp.*` method but `mcp.subscribe`, whose emissions are session events and live
    /// notices.
    pub const MCP_METHOD_DESCRIPTORS = [
        /// Reads the whole inventory.
        McpServerList = query "mcp.server.list" {
            mutating: false,
            params: McpServerListRequest,
            result: McpServerListResponse,
            refusals: [],
        },
        /// Reads one binding.
        McpServerRead = query "mcp.server.read" {
            mutating: false,
            params: McpServerBindingRef,
            result: McpServerReadResponse,
            refusals: [
                McpServerNotFound,
                McpServerConfigUnreadable,
                ProviderUnavailable,
                ProviderTimeout,
            ],
        },
        /// Searches the public MCP Registry.
        McpRegistrySearch = query "mcp.registry.search" {
            mutating: false,
            params: McpRegistrySearchRequest,
            result: McpRegistrySearchResponse,
            refusals: [McpRegistryNoNetwork, ProviderTimeout, ProviderUnavailable],
        },
        /// Adds a binding or changes its declaration.
        McpServerUpsert = mutation "mcp.server.upsert" {
            mutating: true,
            params: McpServerUpsertRequest,
            result: McpServerMutationResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerBlockedByPolicy,
                McpServerConfigInvalid,
                McpServerConfigUnreadable,
                McpServerConfigWriteConflict,
                McpServerIdempotencyConflict,
                McpServerConfigFileInvalid,
                ProviderUnavailable,
            ],
        },
        /// Removes a binding.
        McpServerDelete = mutation "mcp.server.delete" {
            mutating: true,
            params: McpServerDeleteRequest,
            result: McpServerDeleteResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerConfigUnreadable,
                McpServerConfigWriteConflict,
                ApprovalRuleNotKept,
                McpServerIdempotencyConflict,
                McpServerConfigFileInvalid,
                McpServerConfigInvalid,
                ProviderUnavailable,
            ],
        },
        /// Turns a binding on or off.
        McpServerEnabledUpdate = mutation "mcp.server.enabled.update" {
            mutating: true,
            params: McpServerEnabledUpdateRequest,
            result: McpServerMutationResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerConfigUnreadable,
                McpServerConfigWriteConflict,
                McpServerIdempotencyConflict,
                McpServerConfigFileInvalid,
                ProviderUnavailable,
                ProjectNotFound,
            ],
        },
        /// Sets one tool's override.
        McpToolOverrideUpdate = mutation "mcp.toolOverride.update" {
            mutating: true,
            params: McpToolOverrideUpdateRequest,
            result: McpToolOverrideMutationResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerConfigUnreadable,
                McpServerConfigWriteConflict,
                McpServerConfigInvalid,
                McpServerConfigFileInvalid,
                McpServerIdempotencyConflict,
                ProviderUnavailable,
            ],
        },
        /// Clears one facet of one tool's override.
        McpToolOverrideClear = mutation "mcp.toolOverride.clear" {
            mutating: true,
            params: McpToolOverrideClearRequest,
            result: McpToolOverrideMutationResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerConfigUnreadable,
                McpServerConfigWriteConflict,
                McpServerConfigInvalid,
                McpServerConfigFileInvalid,
                McpServerIdempotencyConflict,
                ProviderUnavailable,
            ],
        },
        /// Starts the daemon's sign-in to a server.
        McpServerSignIn = mutation "mcp.server.signIn" {
            mutating: true,
            params: McpServerSignInRequest,
            result: McpServerSignInResponse,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerBlockedByPolicy,
                McpServerConfigUnreadable,
                McpServerIdempotencyConflict,
                McpServerSignInFailed,
                McpServerSignInUnsupported,
                ProviderNotInstalled,
                ProviderUnavailable,
                ProviderTimeout,
                SystemInternalError,
            ],
        },
        /// Signs out of a binding's server.
        McpServerSignOut = mutation "mcp.server.signOut" {
            mutating: true,
            params: McpServerSignOutRequest,
            result: EmptyPayload,
            refusals: [
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerConfigUnreadable,
                McpServerIdempotencyConflict,
                McpServerSignOutFailed,
                McpServerSignInUnsupported,
                ProviderNotInstalled,
                ProviderUnavailable,
                ProviderTimeout,
                SystemInternalError,
            ],
        },
        /// Opens a binding's connection again.
        McpServerReconnect = mutation "mcp.server.reconnect" {
            mutating: true,
            params: McpServerReconnectRequest,
            result: McpServerReconnectResponse,
            refusals: [
                SessionNotFound,
                McpBindingStoreUnavailable,
                McpServerNotFound,
                McpServerBlockedByPolicy,
                McpServerConfigUnreadable,
                McpServerNotRunning,
                ProviderTimeout,
                ProviderUnavailable,
            ],
        },
    ];
}

ts_constants! {
    /// No binding with the requested provider, scope, folder and name exists.
    MCP_SERVER_NOT_FOUND_CODE = RefusalCode::McpServerNotFound;
    /// The submitted configuration failed validation before anything was written.
    MCP_SERVER_CONFIG_INVALID_CODE = RefusalCode::McpServerConfigInvalid;
    /// The provider's config file changed under the write: the provider's own version check
    /// failed, a project file no longer hashes to what the daemon last read, or another writer
    /// changed the binding's entry since the daemon read it.
    MCP_SERVER_CONFIG_WRITE_CONFLICT_CODE = RefusalCode::McpServerConfigWriteConflict;
    /// The change reused a key with another request; the screen sends the change again under a
    /// new key.
    MCP_SERVER_IDEMPOTENCY_CONFLICT_CODE = RefusalCode::McpServerIdempotencyConflict;
    /// The provider's own config does not load, so nothing was written; the screen names the
    /// files.
    MCP_SERVER_CONFIG_FILE_INVALID_CODE = RefusalCode::McpServerConfigFileInvalid;
    /// The sign-in could not be started for a passing reason; retry under a new key. A failure
    /// after it started arrives as an event.
    MCP_SERVER_SIGN_IN_FAILED_CODE = RefusalCode::McpServerSignInFailed;
    /// The daemon cannot sign in to the server, or sign out of it; `data.fields.reason` says why.
    MCP_SERVER_SIGN_IN_UNSUPPORTED_CODE = RefusalCode::McpServerSignInUnsupported;
    /// The keychain refused to delete the sign-in, so the server stays signed in; the refusal
    /// carries the keychain's cause.
    MCP_SERVER_SIGN_OUT_FAILED_CODE = RefusalCode::McpServerSignOutFailed;
}

/// The TypeScript module of the `mcp.*` method table, the status notice, the sign-in payload, a
/// write conflict's reason, a refused sign-in's reason, the binding store's cause, a config file
/// refusal's details and a policy refusal's details.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "mcp/governance",
    doc: "The `mcp.*` method table, the sign-in event payload, the status notice, the refusal \
          codes, a write conflict's reason, a refused sign-in's reason, the binding store's \
          cause, a config file refusal's details and a policy refusal's details.",
    definitions: &[
        Definition::read::<McpServerStatusChangedNotice>(),
        Definition::read::<McpServerSignInOutcome>(),
        Definition::read::<McpServerConfigWriteConflictReason>(),
        Definition::read::<McpServerSignInUnsupportedReason>(),
        Definition::read::<McpReceiptKeyCause>(),
        Definition::read::<McpAddressKeyCause>(),
        Definition::read::<McpBindingStoreUnavailableCause>(),
        Definition::read::<McpServerSignInCompletedPayload>(),
        Definition::read::<McpServerConfigFileInvalidDetails>(),
        Definition::read::<McpServerBlockedByPolicyDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&MCP_METHOD_DESCRIPTORS],
};
