//! What part of a provider's MCP config one read could not take, and which bindings it may have
//! declared there.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::requests::McpConfigFile;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::read::{
    McpConfiguredServer, McpFailedAccount, McpFailedRoot, McpServerDeclaration,
};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{McpBindingRead, McpInventoryService};
use crate::binding::declared_root;
use crate::errors::McpRefusal;

/// What part of one provider's MCP config a read could not take: the roots read in part, the
/// accounts whose servers did not read and the provider-wide config files refused.
#[derive(Debug, Default)]
pub(crate) struct McpUnreadConfig {
    /// Identifies this read even when the requested binding was absent.
    pub(crate) stamp: Option<u64>,
    /// The roots read in part, each with why where the driver knows it.
    pub(crate) roots: Vec<McpFailedRoot>,
    /// The accounts whose policy did not read.
    pub(crate) accounts: Vec<McpFailedAccount>,
    /// The accounts with known policy but unavailable connectors.
    pub(crate) connectors: Vec<ProviderAccountId>,
    /// The provider-wide config files the system refused access to.
    pub(crate) config_files: Vec<McpConfigFile>,
}

impl McpBindingRead {
    /// A call requires the policy for its actual account and project, even when the
    /// declaration itself belongs to the user or a plugin. Refuse a missing report.
    fn check_call(
        &self,
        root: Option<&PlacedPath>,
        account: Option<&ProviderAccountId>,
    ) -> Result<&McpServerDeclaration, McpRefusal> {
        let binding = &self.row.declaration.binding;
        self.unread.check_binding(binding, account)?;
        if self
            .unread
            .roots
            .iter()
            .any(|failed| Some(&failed.root) == root)
            || account.is_some_and(|id| {
                !self.context.accounts.iter().any(|home| {
                    home.provider == binding.provider().as_str() && home.account_id == id.as_str()
                })
            })
        {
            return Err(McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            });
        }
        let declaration = &self.row_for(account)?.declaration;
        crate::binding::check_policy(binding, &declaration.kept_out_by, root, account)?;
        if matches!(declaration.managed_account(), Some((_, false))) {
            return Err(McpRefusal::ServerNotRunning {
                binding: Box::new(binding.clone()),
            });
        }
        Ok(declaration)
    }
}

impl McpUnreadConfig {
    /// A listed entry can still lack its project's or account's policy and sign-in state.
    pub(crate) fn check_binding(
        &self,
        binding: &McpServerBindingRef,
        account: Option<&ProviderAccountId>,
    ) -> Result<(), McpRefusal> {
        let account = if let McpServerBindingRef::Connector { scope_ref, .. } = binding {
            if self.connectors.contains(scope_ref) {
                return Err(McpRefusal::ServerConfigUnreadable {
                    binding: Box::new(binding.clone()),
                });
            }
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
                self.connectors.contains(scope_ref)
                    || unread_servers.any(|failed| failed.provider_account_id == *scope_ref)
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
    /// Check this exact project's winner, including the account's policy. A provider
    /// that loads its own server list reports its bindings separately.
    pub(super) fn selected_server(
        &self,
        read: &McpBindingRead,
        driver: &dyn ProviderDriver,
        root: Option<&PlacedPath>,
        account: Option<&ProviderAccountId>,
        working: Option<&PlacedPath>,
        for_execution: bool,
    ) -> Result<Option<McpConfiguredServer>, McpRefusal> {
        let declaration = read.check_call(root, account)?;
        let binding = &declaration.binding;
        let refused = || McpRefusal::ServerNotRunning {
            binding: Box::new(binding.clone()),
        };
        let provider = binding.provider();
        let table = &self.sources.attribution;
        if driver.session_mcp_servers().is_none()
            || matches!(binding, McpServerBindingRef::Connector { .. })
        {
            let working = working.filter(|path| Some(*path) != root);
            if let Some(path) = working {
                read.check_call(Some(path), account)?;
            }
            if !table.permits_call(
                declaration,
                driver.project_mcp_servers().as_deref(),
                root,
                account,
                working,
            ) {
                return Err(refused());
            }
            return Ok(None);
        }
        let selected = table.selected(binding, root, account)?;
        if matches!(binding, McpServerBindingRef::Plugin { .. }) {
            let launch = selected.plugin.as_ref().ok_or_else(refused)?;
            // A workflow opens its own account. A live leg verifies the provider's
            // currently serving process separately, including a switching home.
            let homes = std::iter::once(None).chain(account.filter(|_| for_execution).map(Some));
            for home in homes {
                match launch.checks.iter().find(|(id, _)| id.as_ref() == home) {
                    Some((_, true)) => {}
                    Some((_, false)) => return Err(refused()),
                    None => {
                        return Err(McpRefusal::ServerConfigUnreadable {
                            binding: Box::new(binding.clone()),
                        });
                    }
                }
            }
        } else if selected.declared.is_none() {
            return Err(refused());
        }
        if !table.is_current_read(provider, read.stamp) {
            return Err(McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            });
        }
        Ok(Some(selected))
    }

    /// A linked checkout can narrow a project's grant. Its declaration must never
    /// replace the canonical binding or provide a different program or credentials.
    pub(super) fn checkout_selection(
        &self,
        read: &McpBindingRead,
        driver: &dyn ProviderDriver,
        principal: &McpConfiguredServer,
        working: &PlacedPath,
        account: Option<&ProviderAccountId>,
        for_execution: bool,
    ) -> Result<Option<McpConfiguredServer>, McpRefusal> {
        let binding = &principal.binding;
        let Some(root) = declared_root(binding) else {
            return self.selected_server(read, driver, Some(working), account, None, for_execution);
        };
        let refused = || McpRefusal::ServerNotRunning {
            binding: Box::new(binding.clone()),
        };
        if root.place != working.place {
            return Err(refused());
        }
        read.check_call(Some(working), account)?;
        // Private entries exist only at the project's canonical root. A checkout's
        // same-named shared server has no authority over the private one.
        let McpServerBindingRef::Project {
            provider,
            server_name,
            ..
        } = binding
        else {
            return Ok(None);
        };
        let table = &self.sources.attribution;
        let source = McpServerBindingRef::Project {
            provider: provider.clone(),
            server_name: server_name.clone(),
            scope_ref: working.path.clone(),
            place: working.place.clone(),
        };
        let checkout = table
            .selected(&source, Some(working), account)
            .map_err(|error| {
                if matches!(error, McpRefusal::ServerConfigUnreadable { .. }) {
                    McpRefusal::ServerConfigUnreadable {
                        binding: Box::new(binding.clone()),
                    }
                } else {
                    refused()
                }
            })?;
        if !table.is_current_read(provider, read.stamp) {
            return Err(McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            });
        }
        let limits = checkout.declared.ok_or_else(refused)?;
        let mut constrained = principal.clone();
        let grant = constrained.declared.as_mut().ok_or_else(refused)?;
        if grant.transport != limits.transport {
            return Err(refused());
        }
        grant.tool_defaults.limit_to(&limits.tool_defaults);
        Ok(Some(constrained))
    }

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
