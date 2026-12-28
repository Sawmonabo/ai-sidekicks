//! Each `mcp.server.*` and `mcp.toolOverride.*` method's request and reply: reading the
//! inventory, writing and removing a binding, switching it and its tools, its sign-in and
//! reconnecting it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ERROR_MESSAGE_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::mcp::server::config::McpServerConfigInput;
use crate::mcp::server::inventory::{
    McpServerInventoryEntry, McpServerLegStatus, McpToolOverride, McpToolOverrideFacet,
};
use crate::mcp::server::{McpApplicationGrade, McpToolName, binding_addressed};
use crate::method::KeyedRequest;
use crate::place::{PlacedPath, WslPlace};
use crate::provider::account::record::ProviderAccountId;
use crate::provider::driver::runtime_binding::RuntimeBindingId;
use crate::provider::id::ProviderId;
use crate::release_manifest::Sha256Hex;
use crate::session::id::SessionId;
use crate::web_address::WebAddress;
use crate::wire::id::ClientUuid;
use crate::wire::text::FreeFormText;
use crate::wire::{Never, literal};

/// Reads the whole inventory; `refresh` asks the daemon to probe before answering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpServerListRequest {
    /// Whether to probe first.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub refresh: Option<bool>,
}

binding_addressed! {
    /// Adds a binding or changes its declaration, at any writable scope on any provider. Every
    /// scope takes what the person typed, values included, written in that provider's own file
    /// format; a plugin's, connector's or organization's server is refused, and so is a transport
    /// or member the binding's provider does not declare.
    pub enum McpServerUpsertRequest in writable scopes {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// The declaration.
        #[garde(dive)]
        config: McpServerConfigInput,
        /// Names of existing environment values to preserve in a replacement map.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "Vec<crate::mcp::server::config::McpRequestText>")]
        keep_env: Option<Vec<crate::mcp::server::config::McpRequestText>>,
        /// Names of existing header values to preserve in a replacement map.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "Vec<crate::mcp::server::config::McpRequestText>")]
        keep_headers: Option<Vec<crate::mcp::server::config::McpRequestText>>,
        /// Keep the full address, including credentials and query values withheld from the client.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "bool")]
        keep_url: Option<bool>,
        /// Whether the replacement argument list contains a secret and must be withheld.
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
        #[schemars(with = "bool")]
        has_secret_args: Option<bool>,
    }
}

impl KeyedRequest for McpServerUpsertRequest {}

binding_addressed! {
    /// Removes a binding from its provider's config. A plugin's server leaves only with its
    /// plugin, and a connector or an organization's server only with the provider's own account or
    /// settings, so each is refused.
    pub enum McpServerDeleteRequest in writable scopes {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
    }
}

impl KeyedRequest for McpServerDeleteRequest {}

binding_addressed! {
    /// Turns one binding on or off. A connector or an organization's server names
    /// `projectRoot`. The provider keeps that project's switch where supported, otherwise
    /// the daemon does. Other bindings apply in their own scope and take no `projectRoot`.
    pub enum McpServerEnabledUpdateRequest in every scope {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// On or off.
        enabled: bool,
    }
    on connector and managed {
        /// The project the switch applies in.
        project_root: FilesystemPath,
        /// The distribution the project's root is in, in Linux form; absent elsewhere.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WslPlace")]
        place: Option<WslPlace>,
    }
    elsewhere {
        /// Never present: the binding is switched where it applies.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        project_root: Option<Never>,
    }
}

impl KeyedRequest for McpServerEnabledUpdateRequest {}

binding_addressed! {
    /// Starts a sign-in on one binding.
    pub enum McpServerSignInRequest in every scope {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// The displayed sign-in owner and target. A direct command resolves both on invocation.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Sha256Hex")]
        observed_sign_in: Option<Sha256Hex>,
    }
}

impl KeyedRequest for McpServerSignInRequest {}

binding_addressed! {
    /// Sets one tool's override on a binding.
    pub enum McpToolOverrideUpdateRequest in every scope {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// The override.
        #[garde(dive)]
        r#override: McpToolOverride,
    }
}

impl KeyedRequest for McpToolOverrideUpdateRequest {}

binding_addressed! {
    /// Clears one facet of one tool's override, returning that facet to the server's own value
    /// and leaving the tool's other facets as they stand.
    pub enum McpToolOverrideClearRequest in every scope {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// The tool.
        tool_name: McpToolName,
        /// The facet it clears.
        facet: McpToolOverrideFacet,
    }
}

impl KeyedRequest for McpToolOverrideClearRequest {}

binding_addressed! {
    /// Removes the selected account's native grant or the shared grant for the
    /// binding's complete server address, according to the provider's route.
    pub enum McpServerSignOutRequest in every scope {
        /// The press's key; a retry reuses it.
        client_idempotency_key: ClientUuid,
        /// The displayed sign-in owner and target. A direct command resolves both on invocation.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Sha256Hex")]
        observed_sign_in: Option<Sha256Hex>,
    }
}

impl KeyedRequest for McpServerSignOutRequest {}

binding_addressed! {
    /// Asks the provider to open a binding's connection again. It carries no key: it writes
    /// nothing, so there is no receipt to return. `bindingId` names one live leg; `sessionId`
    /// alone names every leg of that session; neither names every live leg.
    pub enum McpServerReconnectRequest in every scope {
        /// The session whose legs to reconnect.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionId")]
        session_id: Option<SessionId>,
        /// The one live leg to reconnect.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RuntimeBindingId")]
        binding_id: Option<RuntimeBindingId>,
    }
}

/// What `mcp.server.list` answers with: the bindings of every provider whose read answered, each
/// provider whose read failed, and each project root, account and provider-wide config file a
/// provider could not read whole.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerListResponse {
    /// Policies applying across a provider, including one that leaves it with no servers.
    #[garde(skip)]
    pub provider_policies: Vec<crate::mcp::server::policy::McpProviderPolicy>,
    /// Every binding of the providers that answered.
    #[garde(dive)]
    pub servers: Vec<McpServerInventoryEntry>,
    /// One entry per provider whose read failed, whose bindings `servers` leaves out; empty when
    /// every provider answered.
    #[garde(skip)]
    pub failed_providers: Vec<McpProviderReadFailure>,
    /// One entry per project root and provider where part of the provider's config for that root
    /// could not be read; the root's other bindings are still in `servers`. Empty when every root
    /// was read whole.
    #[garde(skip)]
    pub failed_roots: Vec<McpRootReadFailure>,
    /// One entry per provider account whose servers (its connectors and its organization's
    /// servers) did not read, so `servers` leaves them out. Empty when every account answered.
    #[garde(skip)]
    pub failed_accounts: Vec<McpAccountReadFailure>,
    /// One entry per provider-wide config file the system refused a provider access to, whose
    /// servers `servers` leaves out. Empty when no such file was refused.
    #[garde(skip)]
    pub failed_config_files: Vec<McpConfigFileReadFailure>,
}

/// A project root part of whose MCP config a provider's read could not read. It carries no
/// system error text; the daemon's log keeps that.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpRootReadFailure {
    /// The provider.
    pub provider: ProviderId,
    /// The root, with the distribution it is in.
    pub root: PlacedPath,
    /// Why the root's config could not be read; absent where the provider's driver does not know.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpRootReadFailureCause")]
    pub cause: Option<McpRootReadFailureCause>,
}

/// Why a project root's MCP config could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpRootReadFailureCause {
    /// The system refused the provider access to the root's config.
    NoAccess,
}

/// A provider account whose servers, its connectors and its organization's servers, did not read,
/// so the list leaves them out. It carries no system error text; the daemon's log keeps that.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAccountReadFailure {
    /// The provider.
    pub provider: ProviderId,
    /// The account.
    pub provider_account_id: ProviderAccountId,
}

/// A provider-wide MCP config file the system refused a provider access to. It carries no system
/// error text or path; the daemon's log keeps those.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpConfigFileReadFailure {
    /// The provider.
    pub provider: ProviderId,
    /// Which file.
    pub file: McpConfigFile,
}

/// A provider-wide file that declares MCP servers, apart from any project's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpConfigFile {
    /// The person's own config file, which declares their `user` and `local` servers.
    PersonConfig,
    /// The list of installed plugins, which declares the plugins whose servers load.
    PluginList,
    /// The administrator's MCP file, which declares the organization's servers.
    AdministratorServers,
}

/// A provider whose MCP servers could not be read, with why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProviderReadFailure {
    /// The provider.
    pub provider: ProviderId,
    /// Why its read failed, with no credential, address query or file path in it.
    pub cause: FreeFormText<ERROR_MESSAGE_MAX_LEN>,
}

/// What `mcp.server.read` answers with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerReadResponse {
    /// The binding.
    #[garde(dive)]
    pub server: McpServerInventoryEntry,
}

/// How a mutation went on one live session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpLiveApplicationOutcome {
    /// The session took the change.
    Applied,
    /// The session did not.
    Failed,
}

/// One live session's outcome after a mutation that touched it. A mutation that committed and
/// failed on one session still answers served and reports that session here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpLiveApplicationResult {
    /// The session.
    pub session_id: SessionId,
    /// The live leg.
    pub binding_id: RuntimeBindingId,
    /// How it went.
    pub outcome: McpLiveApplicationOutcome,
    /// The provider's error code, on a failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub error_code: Option<String>,
    /// What went wrong, on a failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub detail: Option<String>,
}

/// What a governance mutation answers with: the row as it now stands, where the change took
/// effect, each live session's outcome, and why the provider's running service did not reload the
/// change, where it did not. `liveResults` is absent, not empty, where none was touched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpServerMutationResponse {
    /// The row.
    #[garde(dive)]
    pub server: McpServerInventoryEntry,
    /// Where the change took effect.
    pub applied: McpApplicationGrade,
    /// Each touched session's outcome.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpLiveApplicationResult>")]
    pub live_results: Option<Vec<McpLiveApplicationResult>>,
    /// Explains a failed or unconfirmed reload after a saved change.
    /// Contains no configuration value or file path.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<ERROR_MESSAGE_MAX_LEN>")]
    pub reload_failure: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
}

/// What removing a binding answers with: where the change took effect, each live session's
/// outcome, and why the provider's running service did not reload the removal, where it did not.
/// There is no row left to return.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpServerDeleteResponse {
    /// Where the change took effect.
    pub applied: McpApplicationGrade,
    /// Each touched session's outcome.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<McpLiveApplicationResult>")]
    pub live_results: Option<Vec<McpLiveApplicationResult>>,
    /// Explains a failed or unconfirmed reload after a saved change.
    /// Contains no configuration value or file path.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<ERROR_MESSAGE_MAX_LEN>")]
    pub reload_failure: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
}

literal! {
    /// The grade an interrupted-call class takes: always enforced at the daemon, at once.
    pub enum McpDaemonEnforcedGrade = const McpApplicationGrade::DaemonEnforced.as_str();
}

/// One tool override's result, per facet it touched. An `enabled` or `approvalMode` facet may be
/// written into the provider's own config, where the provider keeps it, so each facet carries its
/// own grade.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpToolOverrideApplication {
    /// The `enabled` facet's grade.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpApplicationGrade")]
    pub enabled: Option<McpApplicationGrade>,
    /// The `approvalMode` facet's grade.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpApplicationGrade")]
    pub approval_mode: Option<McpApplicationGrade>,
    /// The `idempotencyClass` facet's grade.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpDaemonEnforcedGrade")]
    pub idempotency_class: Option<McpDaemonEnforcedGrade>,
}

/// What setting or clearing a tool override answers with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpToolOverrideMutationResponse {
    /// The row.
    #[garde(dive)]
    pub server: McpServerInventoryEntry,
    /// Each touched facet's grade.
    pub applied: McpToolOverrideApplication,
    /// Explains a failed or unconfirmed reload after a native tool setting was saved.
    /// Absent when the change needs no reload.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<ERROR_MESSAGE_MAX_LEN>")]
    pub reload_failure: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
}

/// What starting a sign-in answers with: the sign-in page's address for the client to open. A
/// retry answered with the saved result comes without it, because the address is used once and
/// never stored; that caller starts a new sign-in under a new key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct McpServerSignInResponse {
    /// The sign-in page, `http:` or `https:`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WebAddress")]
    pub authorization_url: Option<WebAddress>,
}

/// What reconnecting answers with: each leg's status after the attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerReconnectResponse {
    /// Each leg.
    #[garde(dive)]
    pub legs: Vec<McpServerLegStatus>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::McpServerUpsertRequest;
    use crate::mcp::server::config::McpServerConfigInput;
    use crate::wire::attachment::{ReceivedError, parse_received};
    use crate::wire::number::PositiveNumber;
    use crate::wire::text::FreeFormText;

    const KEY: &str = "00000000-0000-4000-8000-000000000000";

    /// An address whose kept form is short but whose text as sent is past the request text's cap.
    #[rstest]
    #[case::spaces(format!("{}https://example.com/", " ".repeat(8190)))]
    #[case::line_breaks(format!("https://example.com/a{}b", "\n".repeat(8180)))]
    fn a_server_address_is_capped_as_sent(#[case] padded: String) {
        let upsert = |url: &str| {
            serde_json::json!({
                "scope": "user",
                "provider": "claude",
                "serverName": "s",
                "clientIdempotencyKey": KEY,
                "config": { "transport": "http", "url": url },
            })
            .to_string()
        };
        parse_received::<McpServerUpsertRequest>(upsert("https://example.com/").as_bytes(), vec![])
            .expect("an address within the cap is read");
        assert!(matches!(
            parse_received::<McpServerUpsertRequest>(upsert(&padded).as_bytes(), vec![]),
            Err(ReceivedError::Read { .. })
        ));
    }

    /// What a clearable member reads as: kept, cleared or set.
    #[derive(Debug, PartialEq)]
    enum Reading<T> {
        Keep,
        Clear,
        Set(T),
    }

    impl<T> Reading<T> {
        #[expect(
            clippy::option_option,
            reason = "it reads the clearable member's own three-meaning type"
        )]
        fn of(member: Option<Option<T>>) -> Self {
            match member {
                None => Self::Keep,
                Some(None) => Self::Clear,
                Some(Some(value)) => Self::Set(value),
            }
        }
    }

    /// A clearable member reads absent as keep, `null` as remove and a value as set, on a remote
    /// member and a shared one alike, and writes each back as sent; a switch still refuses `null`.
    #[rstest]
    #[case::absent(serde_json::json!({}), Reading::Keep, Reading::Keep)]
    #[case::null(
        serde_json::json!({ "bearerTokenEnvVar": null, "startupTimeoutSec": null }),
        Reading::Clear,
        Reading::Clear
    )]
    #[case::value(
        serde_json::json!({ "bearerTokenEnvVar": "TOKEN", "startupTimeoutSec": 10.0 }),
        Reading::Set("TOKEN"),
        Reading::Set(10.0)
    )]
    fn a_clearable_member_keeps_its_three_meanings(
        #[case] members: serde_json::Value,
        #[case] bearer: Reading<&str>,
        #[case] startup: Reading<f64>,
    ) {
        let upsert = |members: &serde_json::Value| {
            let mut config =
                serde_json::json!({ "transport": "http", "url": "https://example.com/" });
            for (name, value) in members.as_object().expect("the members are an object") {
                config[name] = value.clone();
            }
            let request = serde_json::json!({
                "scope": "user",
                "provider": "codex",
                "serverName": "s",
                "clientIdempotencyKey": KEY,
                "config": config,
            });
            (config, request.to_string())
        };
        let (sent, request) = upsert(&members);
        let read = parse_received::<McpServerUpsertRequest>(request.as_bytes(), vec![])
            .expect("a clearable member is read absent, null or set");
        let McpServerUpsertRequest::User { config, .. } = &read else {
            panic!("{read:?} is not the user arm");
        };
        let McpServerConfigInput::Http {
            bearer_token_env_var,
            startup_timeout_sec,
            ..
        } = config
        else {
            panic!("{config:?} is not the http arm");
        };
        assert_eq!(
            Reading::of(
                bearer_token_env_var
                    .as_ref()
                    .map(|member| member.as_ref().map(FreeFormText::as_str))
            ),
            bearer
        );
        assert_eq!(
            Reading::of((*startup_timeout_sec).map(|member| member.map(PositiveNumber::get))),
            startup
        );
        assert_eq!(
            serde_json::to_value(config).expect("the config writes"),
            sent
        );

        let (_, switched_off) = upsert(&serde_json::json!({ "enabled": null }));
        assert!(matches!(
            parse_received::<McpServerUpsertRequest>(switched_off.as_bytes(), vec![]),
            Err(ReceivedError::Shape { .. })
        ));
    }
}
