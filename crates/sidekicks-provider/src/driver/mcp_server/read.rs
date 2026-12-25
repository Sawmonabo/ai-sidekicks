//! The read of a provider's MCP servers: what the daemon asks a driver, and what the driver
//! answers. Nothing here holds a secret value: a declaration crosses redacted, and a probed
//! server's declaration is re-read inside the driver, never sent in the request.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::policy::{McpPolicyKeepOut, McpProviderPolicy};
use sidekicks_contracts::mcp::server::requests::{McpConfigFile, McpRootReadFailureCause};
use sidekicks_contracts::mcp::server::{
    McpApprovalMode, McpServerBindingRef, McpServerName, McpToolName,
};
use sidekicks_contracts::place::{PlacedPath, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;

use crate::driver::mcp_server::status::{McpListedTool, McpServerReading};

/// What the daemon asks a driver to read about its provider's MCP servers.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServersReadRequest {
    /// The attached project roots, each with the distribution it is in.
    pub attached_roots: Vec<PlacedPath>,
    /// The provider's accounts, whose connectors and organization servers the driver reads.
    pub provider_account_ids: Vec<ProviderAccountId>,
    /// Whether the person asked for a refresh, so the driver reads again what it keeps between
    /// reads.
    pub is_refresh: bool,
    /// Whether the driver also asks the provider's own plugin list for its verdict on each plugin
    /// that declares a server, which may start a provider process; a driver whose provider has
    /// no such list ignores it.
    pub asks_plugin_verdicts: bool,
    /// The bindings the driver starts in a process of its own and reads once.
    pub probe: McpProbeScope,
    /// Private project bindings the driver reads from the daemon's store.
    pub emulated_local_bindings: Vec<McpServerBindingRef>,
}

/// Which of its bindings a driver's read probes; the driver builds each probe's start from its own
/// declarations.
#[derive(Clone, Debug, PartialEq)]
pub enum McpProbeScope {
    /// No probe runs.
    None,
    /// Every binding the driver declares that its probe can start.
    EveryBinding,
    /// The named bindings among those.
    Bindings(Vec<McpServerBindingRef>),
}

/// One binding the probe starts, and what the provider must be sent to start it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpProbeTarget {
    /// The binding.
    pub binding: McpServerBindingRef,
    /// What the provider must be sent to start it.
    pub start: McpProbeStart,
}

/// What a probe sends the provider to start one binding. The declaration never travels with it:
/// where one is sent, the driver re-reads it from where it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpProbeStart {
    /// The provider loads it by its own config at the binding's root; nothing is sent.
    LoadedByProvider,
    /// Its entry in the person's config is off by default and is switched on by its name.
    SwitchedOnByName,
    /// The driver sends its declaration in the process's set of servers.
    DeclarationSent,
}

/// The bindings eligible for a session in one folder, in provider precedence order.
/// A disabled binding still claims its name, so a lower layer cannot reopen it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpSessionConfig {
    /// The project's root and distribution, absent for a chat.
    pub root: Option<PlacedPath>,
    /// Each declaration and the provider's effective switch at this root.
    pub servers: Vec<crate::driver::session_control::SessionToolServer>,
}

/// What a driver read about its provider's MCP servers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderMcpServersReading {
    /// Each server the provider's config, its project roots' files and its plugins declare.
    pub declarations: Vec<McpServerDeclaration>,
    /// What the driver read at each attached root.
    pub roots: Vec<McpRootReading>,
    /// Effective config by folder for providers that take a session tool-server set.
    pub session_configs: Vec<McpSessionConfig>,
    /// Whether an administrator's file on this computer takes over which servers the provider
    /// loads.
    pub is_machine_managed: bool,
    /// The allow and deny lists that bound which servers the provider may load.
    pub server_policy: McpServerPolicy,
    /// The servers each account brings: its connectors and its organization's servers.
    pub account_servers: Vec<McpAccountServers>,
    /// What the probe read for each binding it started; empty when no probe was asked for.
    pub probe_readings: Vec<McpProbeReading>,
    /// The attached roots where part of the provider's config could not be read, whether the
    /// driver could not place it or the system refused access to it: each root's servers the rest
    /// of its config declares are still in `declarations`.
    pub failed_roots: Vec<McpFailedRoot>,
    /// The requested accounts whose servers did not read, each once: each is missing from
    /// `account_servers`.
    pub failed_accounts: Vec<McpFailedAccount>,
    /// The provider-wide config files the system refused access to, each once: the servers each
    /// declares are missing from `declarations`.
    pub refused_config_files: Vec<McpConfigFile>,
}

/// A provider account whose servers, its connectors and its organization's servers, the driver
/// could not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpFailedAccount {
    /// The account.
    pub provider_account_id: ProviderAccountId,
}

/// An attached root part of whose config the provider could not read, with why where the driver
/// knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpFailedRoot {
    /// The root, with the distribution it is in.
    pub root: PlacedPath,
    /// Why the read failed: `NoAccess` where the system refused access to part of it; `None` where
    /// the driver does not know.
    pub cause: Option<McpRootReadFailureCause>,
}

/// One server declaration, redacted.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerDeclaration {
    /// The provider's policies keeping this server out of some or all sessions.
    pub kept_out_by: Vec<McpPolicyKeepOut>,
    /// The provider account's own sign-in. Absent when the daemon owns this flow.
    pub native_signed_in: Option<bool>,
    /// The provider's own failure to list the declared server, for this read alone.
    pub unreported_text: Option<String>,
    /// The provider's description of a connector.
    pub description: Option<String>,
    /// A human-readable label where the server name is an opaque provider identifier.
    pub display_name: Option<String>,
    /// The plugin's name with its marketplace when known. Never includes a private remote id.
    pub plugin_label: Option<String>,
    /// The binding it declares.
    pub binding: McpServerBindingRef,
    /// The declaration with every credential-bearing value reduced to its name.
    pub config: McpServerConfigView,
    /// Where another declaration takes this one's place: a project root, or the settings file or
    /// the administrator's layer in no file whose entry overrides it field by field.
    pub superseded_in: Vec<McpOverrideOrigin>,
    /// Where it is switched off: the project roots where the provider's own per-project list
    /// switches it off, or the settings file or administrator's layer whose entry does.
    pub disabled_in: Vec<McpOverrideOrigin>,
    /// Whether the person cannot write it, since the provider or an administrator owns it.
    pub is_read_only: bool,
    /// The sign-in settings the declaration names, where it names any.
    pub sign_in_settings: Option<McpServerSignInSettings>,
    /// Whether the daemon keeps the binding's switch in its own store, since the provider's own
    /// config has none for it; the provider's `enabled` member is its switch otherwise.
    pub is_switch_kept_by_daemon: bool,
    /// The values the declaration gives its server's tools, which clearing an override returns
    /// to.
    pub tool_defaults: McpServerToolDefaults,
    /// Whether the account's organization manages a connector's sign-in, as the provider's own
    /// connector list reads it; `None` for every other server and where the list was not read.
    pub organization_managed: Option<bool>,
    /// The provider's own verdict on the plugin that declares the server, for this read alone;
    /// `None` where the read did not ask, the provider reported the plugin loaded, or the server
    /// is no plugin's.
    pub plugin_verdict: Option<McpPluginVerdict>,
}

/// The provider's own verdict on a plugin, read with its plugin list outside every session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpPluginVerdict {
    /// The provider did not load the plugin.
    NotLoaded {
        /// The provider's reason, in its own words.
        reason: String,
    },
    /// The provider's plugin list did not say whether it loaded the plugin this time: the list
    /// could not be read, left the plugin out, or gave reasons none of which is text.
    Unread,
}

/// The values a declaration gives its server's tools: whether each is on, and its approval mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerToolDefaults {
    /// The approval mode of a tool the declaration names none for.
    pub approval_mode: McpApprovalMode,
    /// Each tool's own approval mode, where the declaration names one.
    pub tool_approval_modes: BTreeMap<McpToolName, McpApprovalMode>,
    /// The tools the declaration allows; `None` where it allows every tool.
    pub enabled_tools: Option<Vec<McpToolName>>,
    /// The tools the declaration denies, applied after the allow list.
    pub disabled_tools: Vec<McpToolName>,
}

/// The sign-in settings a declaration names: the owner's client, its callback, and where the
/// authorization server's metadata is read; never the client's secret.
#[derive(Clone, PartialEq, Eq)]
pub struct McpServerSignInSettings {
    /// The client's id, presented at sign-in.
    pub client_id: Option<String>,
    /// The callback address registered for the client, whole; a driver whose provider derives
    /// its callback from more than the entry answers it at the sign-in in place of this.
    pub callback_url: Option<String>,
    /// The address of the authorization server's metadata, read in place of discovery, as the
    /// entry writes it; `Debug` says only whether one is set, since it may carry a secret.
    pub authorization_server_metadata_url: Option<String>,
    /// Whether the sign-in also asks for `offline_access` where the authorization server's
    /// metadata lists it.
    pub asks_offline_access_where_listed: bool,
}

/// What a driver read at one attached root.
#[derive(Clone, Debug, PartialEq)]
pub struct McpRootReading {
    /// The root, with the distribution it is in.
    pub root: PlacedPath,
    /// The names of every server declared for this root, in any layer, that its sessions never
    /// load; none of them is in `provider_loaded`.
    pub kept_out_server_names: Vec<McpServerName>,
    /// Bindings the provider resolves at this root, including a switched-off declaration
    /// that still shadows a lower layer. The first binding of a name wins. A provider
    /// taking session tool servers supplies its per-folder switches in `session_configs`.
    pub provider_loaded: Vec<McpServerBindingRef>,
}

/// The allow and deny lists bounding which servers the provider may load.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpServerPolicy {
    /// Policies affecting every server, even where the provider declares none.
    pub provider_policies: Vec<McpProviderPolicy>,
    /// The servers the provider may load; absent where no allow list is set, and empty where
    /// none may load.
    pub allowed: Option<Vec<McpServerPolicyEntry>>,
    /// The servers the provider never loads.
    pub denied: Vec<McpServerPolicyEntry>,
}

/// One entry of an allow or deny list: the servers it matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerPolicyEntry {
    /// A server by name.
    ServerName(McpServerName),
    /// A server started by this command and these arguments.
    Command(Vec<String>),
    /// A remote server whose address matches this pattern, kept as written with its credentials
    /// scrubbed.
    AddressPattern(String),
}

/// The servers one account brings.
#[derive(Clone, Debug, PartialEq)]
pub struct McpAccountServers {
    /// The account.
    pub provider_account_id: ProviderAccountId,
    /// Its connectors and its organization's servers, each read-only.
    pub declarations: Vec<McpServerDeclaration>,
}

/// What the probe read for one binding it started.
#[derive(Clone, Debug, PartialEq)]
pub struct McpProbeReading {
    /// The binding.
    pub binding: McpServerBindingRef,
    /// What the provider reported.
    pub reading: McpServerReading,
    /// The provider's error text for the server, sanitized and cut to a bound.
    pub failure_text: Option<String>,
    /// The server's tools.
    pub tools: Vec<McpListedTool>,
}

impl McpServerDeclaration {
    /// Whether the entry is a command that a session in a distribution cannot run.
    pub fn names_windows_program(&self) -> bool {
        matches!(&self.config, McpServerConfigView::Stdio {command, args, ..} if
            super::names_windows_program(command, args.as_deref().unwrap_or_default()))
    }
}

impl McpServersReadRequest {
    /// Keeps account and root-free probes with the preferred installation. Each other
    /// distribution reads its projects and private bindings together.
    pub fn take_distributions(&mut self, preferred: Option<&WslPlace>) -> Vec<(WslPlace, Self)> {
        let mut groups: Vec<(WslPlace, Self)> = Vec::new();
        for root in std::mem::take(&mut self.attached_roots) {
            let Some(place) = &root.place else {
                self.attached_roots.push(root);
                continue;
            };
            if Some(place) == preferred {
                self.attached_roots.push(root);
                continue;
            }
            if let Some((_, group)) = groups.iter_mut().find(|(current, _)| current == place) {
                group.attached_roots.push(root);
                continue;
            }
            let mut group = self.clone();
            group.provider_account_ids.clear();
            group.attached_roots.clear();
            group
                .emulated_local_bindings
                .retain(|binding| binding_distribution(binding) == Some(place));
            if let McpProbeScope::Bindings(bindings) = &mut group.probe {
                bindings.retain(|binding| binding_distribution(binding) == Some(place));
            }
            let place = place.clone();
            group.attached_roots.push(root);
            groups.push((place, group));
        }
        self.emulated_local_bindings
            .retain(|binding| binding_distribution(binding) == preferred);
        if let McpProbeScope::Bindings(bindings) = &mut self.probe {
            bindings.retain(|binding| {
                binding_project(binding).is_none_or(|(_, place)| place == preferred)
            });
        }
        groups
    }
}

/// A project or private binding's root and optional distribution. Bindings without a
/// project follow the provider's home, which can itself be in a distribution.
pub fn binding_project(binding: &McpServerBindingRef) -> Option<(&str, Option<&WslPlace>)> {
    match binding {
        McpServerBindingRef::Project {
            scope_ref, place, ..
        }
        | McpServerBindingRef::Local {
            scope_ref, place, ..
        } => Some((scope_ref.as_str(), place.as_ref())),
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => None,
    }
}

/// The distribution owning a project or private binding, if any.
pub fn binding_distribution(binding: &McpServerBindingRef) -> Option<&WslPlace> {
    binding_project(binding).and_then(|(_, place)| place)
}

impl ProviderMcpServersReading {
    /// Adds the provider's declarations and root precedence from a distribution. A root-free
    /// binding has one identity, so a second copy contributes only its own project switches.
    pub fn include_distribution(&mut self, reading: Self) {
        for policy in reading.server_policy.provider_policies {
            if !self.server_policy.provider_policies.contains(&policy) {
                self.server_policy.provider_policies.push(policy);
            }
        }
        self.roots.extend(reading.roots);
        self.session_configs.extend(
            reading
                .session_configs
                .into_iter()
                .filter(|config| config.root.is_some()),
        );
        for root in reading.failed_roots {
            if !self
                .failed_roots
                .iter()
                .any(|failed| failed.root == root.root)
            {
                self.failed_roots.push(root);
            }
        }
        for account in reading.failed_accounts {
            if !self.failed_accounts.contains(&account) {
                self.failed_accounts.push(account);
            }
        }
        for row in reading.declarations {
            if let Some(existing) = self
                .declarations
                .iter_mut()
                .find(|kept| kept.binding == row.binding)
            {
                for policy in row.kept_out_by {
                    if !existing.kept_out_by.contains(&policy) {
                        existing.kept_out_by.push(policy);
                    }
                }
                existing.superseded_in.extend(row.superseded_in);
                existing.disabled_in.extend(row.disabled_in);
            } else {
                self.declarations.push(row);
            }
        }
        for observation in reading.probe_readings {
            if !self
                .probe_readings
                .iter()
                .any(|prior| prior.binding == observation.binding)
            {
                self.probe_readings.push(observation);
            }
        }
        for file in reading.refused_config_files {
            if !self.refused_config_files.contains(&file) {
                self.refused_config_files.push(file);
            }
        }
    }
}

impl McpProbeScope {
    /// Whether the scope takes `binding`.
    pub fn contains(&self, binding: &McpServerBindingRef) -> bool {
        match self {
            Self::None => false,
            Self::EveryBinding => true,
            Self::Bindings(bindings) => bindings.contains(binding),
        }
    }
}

impl McpServerToolDefaults {
    /// Defaults that give every tool `approval_mode` and switch none off.
    pub fn with_approval_mode(approval_mode: McpApprovalMode) -> Self {
        Self {
            approval_mode,
            tool_approval_modes: BTreeMap::new(),
            enabled_tools: None,
            disabled_tools: Vec::new(),
        }
    }

    /// Whether the declaration leaves `tool` on: allowed, where an allow list is set, and not
    /// denied.
    pub fn is_tool_enabled(&self, tool: &McpToolName) -> bool {
        self.enabled_tools
            .as_ref()
            .is_none_or(|allowed| allowed.contains(tool))
            && !self.disabled_tools.contains(tool)
    }

    /// The approval mode the declaration gives `tool`.
    pub fn tool_approval_mode(&self, tool: &McpToolName) -> McpApprovalMode {
        self.tool_approval_modes
            .get(tool)
            .copied()
            .unwrap_or(self.approval_mode)
    }
}

impl fmt::Debug for McpServerSignInSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpServerSignInSettings")
            .field("client_id", &self.client_id)
            .field("callback_url", &self.callback_url)
            .field(
                "has_authorization_server_metadata_url",
                &self.authorization_server_metadata_url.is_some(),
            )
            .field(
                "asks_offline_access_where_listed",
                &self.asks_offline_access_where_listed,
            )
            .finish()
    }
}
