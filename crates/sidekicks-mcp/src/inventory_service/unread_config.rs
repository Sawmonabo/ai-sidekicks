//! What part of a provider's MCP config one read could not take, and which bindings it may have
//! declared there.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::{McpAccountReadFailureCause, McpConfigFile};
use sidekicks_provider::driver::mcp_server::read::{McpFailedAccount, McpFailedRoot};

use crate::errors::McpRefusal;

/// What part of one provider's MCP config a read could not take: the roots read in part, the
/// accounts part of whose config did not read and the provider-wide config files refused.
#[derive(Debug, Default)]
pub(crate) struct McpUnreadConfig {
    /// The roots read in part, each with why where the driver knows it.
    pub(crate) roots: Vec<McpFailedRoot>,
    /// The accounts part of whose config did not read, each with which part.
    pub(crate) accounts: Vec<McpFailedAccount>,
    /// The provider-wide config files the system refused access to.
    pub(crate) config_files: Vec<McpConfigFile>,
}

impl McpUnreadConfig {
    /// Whether the part the read could not take may declare `binding`: its root, for a `project`
    /// binding; its root or the person's own file, for a `local` one; the person's own file, for
    /// a `user` one; its account's servers, for a connector; the administrator's file or any
    /// account's servers, for an organization's server, which names no account; the plugin list,
    /// for a plugin's server. An account's own config file declares no server.
    pub(crate) fn may_declare(&self, binding: &McpServerBindingRef) -> bool {
        let is_refused = |file| self.config_files.contains(&file);
        let mut unread_servers = self
            .accounts
            .iter()
            .filter(|failed| failed.cause == McpAccountReadFailureCause::ServersUnread);
        match binding {
            McpServerBindingRef::Project {
                scope_ref, place, ..
            }
            | McpServerBindingRef::Local {
                scope_ref, place, ..
            } => {
                let is_root_unread = self
                    .roots
                    .iter()
                    .any(|failed| failed.root.path == *scope_ref && failed.root.place == *place);
                let is_local = matches!(binding, McpServerBindingRef::Local { .. });
                is_root_unread || (is_local && is_refused(McpConfigFile::PersonConfig))
            }
            McpServerBindingRef::User { .. } => is_refused(McpConfigFile::PersonConfig),
            McpServerBindingRef::Connector { scope_ref, .. } => {
                unread_servers.any(|failed| failed.provider_account_id == *scope_ref)
            }
            McpServerBindingRef::Managed { .. } => {
                is_refused(McpConfigFile::AdministratorServers) || unread_servers.next().is_some()
            }
            McpServerBindingRef::Plugin { .. } => is_refused(McpConfigFile::PluginList),
        }
    }

    /// The refusal for `binding`, which no read listed: `ServerConfigUnreadable` where the part
    /// the read could not take may declare it, `ServerNotFound` otherwise.
    pub(crate) fn refuse_unlisted(&self, binding: &McpServerBindingRef) -> McpRefusal {
        let binding_box = Box::new(binding.clone());
        if self.may_declare(binding) {
            McpRefusal::ServerConfigUnreadable {
                binding: binding_box,
            }
        } else {
            McpRefusal::ServerNotFound {
                binding: binding_box,
            }
        }
    }
}
