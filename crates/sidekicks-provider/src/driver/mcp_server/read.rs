//! The read of a provider's MCP servers: what the daemon asks a driver, and what the driver
//! answers. Nothing here holds a secret value: a declaration crosses redacted, and a probed
//! server's declaration is re-read inside the driver, never sent in the request.

use std::collections::{BTreeMap, HashMap};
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

use crate::driver::mcp_server::address::McpSignInEndpoint;
use crate::driver::mcp_server::status::{McpListedTool, McpServerReading};

/// An exact server on one status registration. Its id need not identify a stored run.
pub struct McpLegRequest {
    /// The lead and its independent agents can share a session.
    pub session: sidekicks_contracts::session::id::SessionId,
    /// The status producer on which the server was reported.
    pub registration: sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId,
    /// The reported provider declaration.
    pub binding: McpServerBindingRef,
    /// Personal selection to verify on the exact provider service at reconnect.
    pub selection: Option<McpConfiguredServer>,
}

/// A live registration's authority, including a fork that has no stored run yet.
#[derive(Clone, PartialEq)]
pub struct McpLiveLeg {
    /// The exact connection table, replaced even when a fork keeps its status producer.
    pub generation: super::status::McpBindingLifetime,
    /// The executing account.
    pub account: ProviderAccountId,
    /// Project governance stays attached to the main checkout.
    pub project: Option<PlacedPath>,
    /// Where the conversation actually runs, including independent worktrees.
    pub folder: PlacedPath,
    /// Whether the current session table still enables this binding.
    pub enabled: bool,
}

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
    /// Recheck this binding's sign-in policy for a command without starting any server.
    pub sign_in_check: Option<McpServerBindingRef>,
    /// Whether the driver also asks the provider's own plugin list for its verdict on each plugin
    /// that declares a server, which may start a provider process; a driver whose provider has
    /// no such list ignores it.
    pub asks_plugin_verdicts: bool,
    /// Recheck these selections before a call or reconnect. Never start the server here.
    pub plugin_checks: Vec<McpPluginCheck>,
    /// The bindings the driver starts in a process of its own and reads once.
    pub probe: McpProbeScope,
    /// Private project bindings the driver reads from the daemon's store.
    pub emulated_local_bindings: Vec<McpServerBindingRef>,
}

/// A plugin chosen on one account in a particular working folder.
#[derive(Clone, Debug, PartialEq)]
pub struct McpPluginCheck {
    /// The installed plugin and server, including their provider.
    pub binding: McpServerBindingRef,
    /// The project or execution folder, or the provider's home for a chat.
    pub root: Option<PlacedPath>,
    /// The account opening this connection. None uses the personal configuration.
    pub account: Option<ProviderAccountId>,
    /// Only a daemon launch needs a fresh account read if no provider process is running.
    pub for_execution: bool,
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
    pub servers: Vec<McpConfiguredServer>,
}

/// One folder's candidate for a name, before the daemon applies saved switches.
#[derive(Clone, Debug, PartialEq)]
pub struct McpConfiguredServer {
    /// The exact declaration at this position in the provider's precedence order.
    pub binding: McpServerBindingRef,
    /// A disabled candidate can still shadow a lower-priority declaration.
    pub is_enabled: bool,
    /// The selected non-plugin entry, including the tool limits at this folder.
    pub declared: Option<McpDeclaredLaunch>,
    /// Present only for a plugin selected by the provider at this folder.
    pub plugin: Option<McpPluginLaunch>,
}

impl McpConfiguredServer {
    /// A plugin can run on another installation only with the same package and
    /// declaration, at least as restrictive a tool set and the same approval modes.
    pub fn permits_plugin(&self, active: &McpPluginLaunch) -> bool {
        self.is_enabled
            && self.plugin.as_ref().is_some_and(|plugin| {
                plugin.receipt == active.receipt
                    && plugin
                        .tool_defaults
                        .permits_selection(&active.tool_defaults)
            })
    }
}

/// A single provider-owned declaration. Keep the private comparison out of diagnostics.
#[derive(Clone, PartialEq)]
pub struct McpDeclaredLaunch {
    /// In-memory identity of the whole entry, including values omitted by the display view.
    pub revision: blake3::Hash,
    /// The same declaration without tool policy, for comparing an execution folder.
    pub transport: blake3::Hash,
    /// The effective tool filters, retaining trusted approval modes.
    pub tool_defaults: McpServerToolDefaults,
}

impl fmt::Debug for McpDeclaredLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpDeclaredLaunch")
            .finish_non_exhaustive()
    }
}

/// A provider's selection for this folder. A workflow must see the same selection
/// again before it opens the server or uses an approved call.
#[derive(Clone, PartialEq)]
pub struct McpPluginLaunch {
    /// Results of requested live checks. A missing answer cannot authorize a launch.
    pub checks: Vec<(Option<ProviderAccountId>, bool)>,
    /// The package and trusted account defaults, with the folder's effective tool filters.
    pub tool_defaults: McpServerToolDefaults,
    /// The same catalog selection across account-specific installation paths.
    pub receipt: blake3::Hash,
    /// An in-memory comparison of the installation and complete launch declaration.
    pub revision: blake3::Hash,
}

impl fmt::Debug for McpPluginLaunch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpPluginLaunch")
            .finish_non_exhaustive()
    }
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

/// A provider that chooses a sign-in route per account records its selection with the decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpAccountSignIn {
    /// An organization declaration from one account. A policy or a missing report
    /// can leave it listed even when this account did not load it.
    Managed {
        /// The account that supplied this declaration.
        account: ProviderAccountId,
        /// Whether the provider reported loading this server for that account.
        loaded: bool,
        /// A status-only row may still name an existing remote grant for sign-out.
        may_have_remote_grant: bool,
        /// The complete source and entry for a private launch, absent for status-only reports.
        revision: Option<blake3::Hash>,
        /// Distribution roots where this account reported the same enabled declaration.
        verified_guest_roots: Vec<PlacedPath>,
    },
    /// The selected account did not report this server's route.
    Unread,
    /// A decision from the selected account's own report.
    Reported {
        /// The selection at the time the provider read this declaration.
        selected: Option<ProviderAccountId>,
        /// Absent when this account uses the daemon's shared sign-in.
        native: Option<McpNativeSignInState>,
        /// The complete address behind the redacted declaration.
        endpoint: McpSignInEndpoint,
    },
}

/// A configured credential can be reported as signed in even when logout cannot remove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpNativeSignInState {
    /// The provider has no active sign-in.
    SignedOut,
    /// The account owns a grant that the provider can remove.
    Revocable,
    /// Credentials supplied externally, such as an authorization header.
    Configured,
}

/// One server declaration, redacted.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerDeclaration {
    /// The provider's policies keeping this server out of some or all sessions.
    pub kept_out_by: Vec<McpPolicyKeepOut>,
    /// The account's route decision, absent for a provider with no account-specific route.
    pub account_sign_in: Option<McpAccountSignIn>,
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
    /// Private comparison of the complete URL before expansion when the declaration
    /// supplies the endpoint. Account reports provide their own endpoint instead.
    pub declared_endpoint: Option<McpSignInEndpoint>,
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
    /// Its read-only declarations. An unavailable connector catalog leaves account
    /// policy intact. A read that positively found no servers supplies an empty list.
    pub declarations: Option<Vec<McpServerDeclaration>>,
    /// Only folders that reported a load for this account, including the distribution.
    pub root_loads: HashMap<PlacedPath, McpAccountRootLoad>,
}

/// The effective names from one provider process for an account and project.
#[derive(Clone, Debug, PartialEq)]
pub struct McpAccountRootLoad {
    /// The winning binding of each reported name, even when switched off.
    pub bindings: HashMap<McpServerName, McpServerBindingRef>,
    /// Names the process reported as switched off.
    pub disabled: Vec<McpServerName>,
    /// Rejected project declarations. Another scope may still win the name.
    pub rejected_projects: Vec<McpServerName>,
}

/// What the probe read for one binding it started.
#[derive(Clone, Debug, PartialEq)]
pub struct McpProbeReading {
    /// The binding.
    pub binding: McpServerBindingRef,
    /// The account that reported this managed declaration. Connectors already
    /// name their account in the binding. Machine declarations have none.
    pub managed_account: Option<ProviderAccountId>,
    /// What the provider reported.
    pub reading: McpServerReading,
    /// The provider's error text for the server, sanitized and cut to a bound.
    pub failure_text: Option<String>,
    /// The server's tools.
    pub tools: Vec<McpListedTool>,
}

impl McpProbeReading {
    /// Only observations of the same declaration can replace one another.
    pub fn same_source(&self, other: &Self) -> bool {
        self.binding == other.binding && self.managed_account == other.managed_account
    }
}

impl McpServerDeclaration {
    /// The source of an account-specific organization declaration and its load result.
    pub fn managed_account(&self) -> Option<(&ProviderAccountId, bool)> {
        match self.account_sign_in.as_ref()? {
            McpAccountSignIn::Managed {
                account, loaded, ..
            } => Some((account, *loaded)),
            McpAccountSignIn::Reported { .. } | McpAccountSignIn::Unread => None,
        }
    }

    /// The full managed entry this account loaded. A masked status cannot authorize a launch.
    pub fn managed_revision(&self) -> Option<blake3::Hash> {
        match self.account_sign_in.as_ref()? {
            McpAccountSignIn::Managed {
                loaded: true,
                revision,
                ..
            } => *revision,
            McpAccountSignIn::Managed { loaded: false, .. }
            | McpAccountSignIn::Reported { .. }
            | McpAccountSignIn::Unread => None,
        }
    }

    /// The complete target the person can select, before any later expansion.
    pub fn sign_in_endpoint(&self) -> Option<McpSignInEndpoint> {
        match &self.account_sign_in {
            Some(McpAccountSignIn::Reported { endpoint, .. }) => Some(*endpoint),
            Some(McpAccountSignIn::Managed {
                loaded: true,
                revision: Some(_),
                ..
            })
            | None => self.sign_in_settings.as_ref()?.declared_endpoint,
            Some(McpAccountSignIn::Unread | McpAccountSignIn::Managed { .. }) => None,
        }
    }

    /// The provider's observed status on its own route. A shared flow uses daemon custody.
    pub fn native_sign_in(&self) -> Option<McpNativeSignInState> {
        match self.account_sign_in.as_ref()? {
            McpAccountSignIn::Unread | McpAccountSignIn::Managed { .. } => None,
            McpAccountSignIn::Reported { native, .. } => *native,
        }
    }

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
            group.sign_in_check = group
                .sign_in_check
                .filter(|binding| binding_distribution(binding) == Some(place));
            group.plugin_checks.retain(|check| {
                check.root.as_ref().and_then(|root| root.place.as_ref()) == Some(place)
            });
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
        self.sign_in_check = self
            .sign_in_check
            .take()
            .filter(|binding| binding_project(binding).is_none_or(|(_, place)| place == preferred));
        self.plugin_checks.retain(|check| {
            check
                .root
                .as_ref()
                .is_none_or(|root| root.place.as_ref() == preferred)
        });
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
                .any(|prior| prior.same_source(&observation))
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
    /// Apply a second tool filter without accepting its approval modes. A present
    /// empty allowlist still permits no tools, even if the other list is absent.
    pub fn limit_to(&mut self, limits: &Self) {
        if let Some(allowed) = &limits.enabled_tools {
            match &mut self.enabled_tools {
                Some(names) => names.retain(|name| allowed.contains(name)),
                None => self.enabled_tools = Some(allowed.clone()),
            }
        }
        for name in &limits.disabled_tools {
            if !self.disabled_tools.contains(name) {
                self.disabled_tools.push(name.clone());
            }
        }
    }

    /// Whether the execution folder limits access at least as much as this project.
    /// A stored switch can enable a currently disabled tool. Its trusted approval
    /// mode must therefore agree even before the switch is applied.
    pub fn permits_selection(&self, selected: &Self) -> bool {
        if self.approval_mode != selected.approval_mode
            || self
                .tool_approval_modes
                .keys()
                .chain(selected.tool_approval_modes.keys())
                .any(|name| self.tool_approval_mode(name) != selected.tool_approval_mode(name))
        {
            return false;
        }
        self.permits_tools(selected)
    }

    /// Whether the supplied allow and deny lists permit only a subset of this grant.
    /// Use this for readings that report filters without the approval settings.
    pub fn permits_tools(&self, selected: &Self) -> bool {
        let permits =
            |name: &McpToolName| !selected.is_tool_enabled(name) || self.is_tool_enabled(name);
        match &selected.enabled_tools {
            Some(names) => names.iter().all(permits),
            None => self.enabled_tools.is_none() && self.disabled_tools.iter().all(permits),
        }
    }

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
            .field("has_declared_endpoint", &self.declared_endpoint.is_some())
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
