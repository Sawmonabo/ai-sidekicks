//! The keychain services the daemon files its items under: one closed set, so a move and an erase
//! find every item this install made, orphans included, since no store keeps an attribute shared
//! across the app. In the operating system's store each name carries the install's mark
//! (`items::os_service_name`), so another install's items on the same account are never touched.
//! No name holds a `.`, which the Windows Credential Manager reads as the line between the account
//! and the service.

/// A keychain service the daemon files items under; each feature that keeps a secret has its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeychainService {
    /// Workflow secret values, each under an opaque key that changes on replacement.
    WorkflowSecrets,
    /// The write-probe-read-delete check's item, under a fresh account each start.
    Probe,
    /// This machine's identity key and channel key, under `identity-<machine id>` and
    /// `channel-<machine id>`. A pending rejoin keeps proposals under `rejoin-<machine id>`.
    MachineKeys,
    /// Each pasted provider token or API key, under its account's id.
    ProviderTokens,
    /// Each MCP server's sign-in, its credentials and any proof key, under the server's address.
    McpSignIns,
    /// The web address, its signing secret, the mail password and the Microsoft sign-in.
    DeliverySecrets,
    /// The key every MCP mutation receipt's digests are keyed with, under one account.
    McpReceiptKey,
    /// The encryption key protecting private project server declarations.
    McpPrivateServers,
    /// The key each provider process's secret for the daemon's tool servers is derived with,
    /// under one account.
    ToolServerKey,
    /// The hosted sign-in's secrets: its proof key under `dpop-key`, its refresh token under
    /// `refresh-token`, and each revoke still owed to the relay under `owed-revoke-<uuid>`.
    /// Shared-port ACME credentials and the current certificate and key use `acme-`
    /// accounts scoped to this registration's issuer, user and machine key.
    HostedAccount,
}

impl KeychainService {
    /// Every service, in the order a move and an erase walk them.
    pub(crate) const ALL: [Self; 10] = [
        Self::WorkflowSecrets,
        Self::Probe,
        Self::MachineKeys,
        Self::ProviderTokens,
        Self::McpSignIns,
        Self::DeliverySecrets,
        Self::McpReceiptKey,
        Self::McpPrivateServers,
        Self::ToolServerKey,
        Self::HostedAccount,
    ];

    /// The service's plain name: the key in the items file, and the word the operating system's
    /// store files it under before the install's mark.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkflowSecrets => "ai-sidekicks-workflow-secrets",
            Self::Probe => "ai-sidekicks-probe",
            Self::MachineKeys => "ai-sidekicks-machine-keys",
            Self::ProviderTokens => "ai-sidekicks-provider-tokens",
            Self::McpSignIns => "ai-sidekicks-mcp-sign-ins",
            Self::DeliverySecrets => "ai-sidekicks-delivery-secrets",
            Self::McpPrivateServers => "ai-sidekicks-mcp-private-servers",
            Self::McpReceiptKey => "ai-sidekicks-mcp-receipt-key",
            Self::ToolServerKey => "ai-sidekicks-tool-server-key",
            Self::HostedAccount => "ai-sidekicks-hosted-account",
        }
    }

    /// Whether a move carries the service's items: the probe's item belongs to one start's check
    /// and an erase sweeps any left behind.
    pub(crate) const fn is_moved(self) -> bool {
        match self {
            Self::WorkflowSecrets
            | Self::MachineKeys
            | Self::ProviderTokens
            | Self::McpSignIns
            | Self::DeliverySecrets
            | Self::McpPrivateServers
            | Self::McpReceiptKey
            | Self::ToolServerKey
            | Self::HostedAccount => true,
            Self::Probe => false,
        }
    }
}
