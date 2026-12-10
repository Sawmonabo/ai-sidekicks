//! What part of a provider's MCP config one read could not take, and which bindings it may have
//! declared there.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::McpFailedRoot;

/// What part of one provider's MCP config a read could not take: the roots read in part, the
/// accounts whose servers did not read and whether the person's own config file was refused.
#[derive(Debug, Default)]
pub(crate) struct McpUnreadConfig {
    /// The roots read in part, each with why where the driver knows it.
    pub(crate) roots: Vec<McpFailedRoot>,
    /// The accounts whose connectors and organization servers did not read.
    pub(crate) accounts: Vec<ProviderAccountId>,
    /// Whether the system refused access to the person's own config file.
    pub(crate) is_person_config_refused: bool,
}

impl McpUnreadConfig {
    /// Whether the part the read could not take may declare `binding`: its root, for a `project`
    /// or `local` binding; the person's own file, for a `user` one; its account, for a connector;
    /// any account, for an organization's server, which names none. A plugin's server is read
    /// from its plugin's own files, which no failure here covers.
    pub(crate) fn may_declare(&self, binding: &McpServerBindingRef) -> bool {
        match binding {
            McpServerBindingRef::Project {
                scope_ref, place, ..
            }
            | McpServerBindingRef::Local {
                scope_ref, place, ..
            } => self
                .roots
                .iter()
                .any(|failed| failed.root.path == *scope_ref && failed.root.place == *place),
            McpServerBindingRef::User { .. } => self.is_person_config_refused,
            McpServerBindingRef::Connector { scope_ref, .. } => self.accounts.contains(scope_ref),
            McpServerBindingRef::Managed { .. } => !self.accounts.is_empty(),
            McpServerBindingRef::Plugin { .. } => false,
        }
    }
}
