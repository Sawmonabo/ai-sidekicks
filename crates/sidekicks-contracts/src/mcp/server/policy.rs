//! The policies a provider applies to the MCP servers it runs: why one keeps a server out of its
//! sessions and where it is set, and the ones that bear on every server it runs.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::mcp::server::inventory::McpOverrideOrigin;
use crate::place::PlacedPath;
use crate::provider::account::record::ProviderAccountId;
use crate::provider::id::ProviderId;

/// The policy that keeps a server out of a provider's sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpKeepOutPolicy {
    /// A list of refused servers names it.
    DeniedMcpServers,
    /// A list of the only admitted servers is in force and leaves it out.
    AllowedMcpServers,
    /// A lock admits only plugins' and the administrator's servers.
    StrictPluginOnlyCustomization,
    /// A requirement's list of the servers it may start leaves it out.
    McpServersRequirement,
    /// A requirement's list of its plugin's servers leaves it out, or other plugins set a list and
    /// its plugin sets none.
    PluginMcpServersRequirement,
}

/// Why a provider's policy keeps a server out of its sessions and where that policy is set; with
/// neither `projectRoot` nor `providerAccountId`, it keeps the server out of every session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpPolicyKeepOut {
    /// The policy, where the provider names it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpKeepOutPolicy")]
    pub policy: Option<McpKeepOutPolicy>,
    /// Where the policy is set, where the provider gives the source.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpOverrideOrigin")]
    pub origin: Option<McpOverrideOrigin>,
    /// The project whose own settings set it, keeping the server out of that project's sessions
    /// alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PlacedPath")]
    pub project_root: Option<PlacedPath>,
    /// The account whose organization sets it, keeping the server out of that account's sessions
    /// alone.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderAccountId")]
    pub provider_account_id: Option<ProviderAccountId>,
}

/// A policy that bears on every server a provider runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum McpProviderPolicyKind {
    /// An administrator's file takes over which servers the provider loads.
    ManagedMcpFile,
    /// The requirements leave the app's own tool server out, so the provider's sessions run
    /// without the tools the app serves.
    ServiceToolsRefused,
}

/// One policy a provider applies to every server it runs. Every layer it is read from is
/// machine-wide, so it names no account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpProviderPolicy {
    /// The provider.
    pub provider: ProviderId,
    /// The policy.
    pub policy: McpProviderPolicyKind,
    /// Where the policy is set, where the provider's reading names it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpOverrideOrigin")]
    pub origin: Option<McpOverrideOrigin>,
}
