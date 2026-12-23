//! What part of a provider's MCP config one read could not take, and which bindings it may have
//! declared there.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::McpConfigFile;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::mcp_server::read::{McpFailedAccount, McpFailedRoot};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::McpInventoryService;
use crate::binding::declared_root;
use crate::errors::McpRefusal;

/// What part of one provider's MCP config a read could not take: the roots read in part, the
/// accounts whose servers did not read and the provider-wide config files refused.
#[derive(Debug, Default)]
pub(crate) struct McpUnreadConfig {
    /// The roots read in part, each with why where the driver knows it.
    pub(crate) roots: Vec<McpFailedRoot>,
    /// The accounts whose servers did not read.
    pub(crate) accounts: Vec<McpFailedAccount>,
    /// The provider-wide config files the system refused access to.
    pub(crate) config_files: Vec<McpConfigFile>,
}

impl McpUnreadConfig {
    /// A listed entry can still lack its project's or account's policy and sign-in state.
    pub(crate) fn check_binding(
        &self,
        binding: &McpServerBindingRef,
        account: Option<&ProviderAccountId>,
    ) -> Result<(), McpRefusal> {
        let account = if let McpServerBindingRef::Connector { scope_ref, .. } = binding {
            Some(scope_ref)
        } else {
            account
        };
        if self
            .accounts
            .iter()
            .any(|failed| Some(&failed.provider_account_id) == account)
            || declared_root(binding)
                .is_some_and(|root| self.roots.iter().any(|failed| failed.root == root))
        {
            return Err(McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            });
        }
        Ok(())
    }

    /// Whether the part the read could not take may declare `binding`: its root, for a `project`
    /// binding; its root or the person's own file, for a `local` one; the person's own file, for
    /// a `user` one; its account's servers, for a connector; the administrator's file or any
    /// account's servers, for an organization's server, which names no account; the plugin list,
    /// for a plugin's server.
    pub(crate) fn may_declare(&self, binding: &McpServerBindingRef) -> bool {
        let is_refused = |file| self.config_files.contains(&file);
        let mut unread_servers = self.accounts.iter();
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

impl McpInventoryService {
    /// Checks a change against the affected account even if another account listed the server.
    pub(crate) async fn check_binding(
        &self,
        binding: &McpServerBindingRef,
        unread: &McpUnreadConfig,
    ) -> Result<(), McpRefusal> {
        if unread.accounts.is_empty() || matches!(binding, McpServerBindingRef::Connector { .. }) {
            return unread.check_binding(binding, None);
        }
        let account = self.current_account(binding.provider()).await?;
        unread.check_binding(binding, account.as_ref())
    }

    /// The account whose policy applies to a new call, or a refusal when it cannot be read.
    pub(super) async fn current_account(
        &self,
        provider: &ProviderId,
    ) -> Result<Option<ProviderAccountId>, McpRefusal> {
        let provider = provider.clone();
        let selected = self
            .sources
            .reads
            .read(ReadLength::Short, move |connection| {
                select_current_account(connection, &provider)
                    .map_err(Box::<dyn std::error::Error + Send + Sync>::from)
            })
            .await
            .map_err(|error| McpRefusal::BindingStoreUnavailable {
                cause: None,
                source: Some(error),
            })?;
        Ok(match selected {
            CurrentProviderAccount::Current(account) => Some(account),
            CurrentProviderAccount::NoneRegistered => None,
        })
    }
}
