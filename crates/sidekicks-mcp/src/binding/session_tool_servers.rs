//! Composes a session's tool servers in the provider's layer order at its exact project
//! and account. A disabled winner keeps its name, even across resume and account changes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_provider::driver::mcp_server::read::McpPluginLaunch;
use sidekicks_provider::driver::mcp_server::status::McpToolSettings;
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_workspace::project::records::AttachedProjectRoot;

use crate::binding::resolver::{
    McpAttributionTable, McpBindingRow, McpFirstFill, attached_root_path, resolve_declared_rows,
};
use crate::binding::store::{McpBindingKey, McpBindingStore, McpBindingStoreError};
use crate::inventory_service::{McpInventoryError, McpInventoryService};

/// Why a session's set of tool servers could not be composed.
#[derive(Debug, thiserror::Error)]
pub enum McpSessionToolServersError {
    /// The daemon's first read of the provider's tool servers failed and the opening's own read
    /// failed too, so which of them the session runs is not known.
    #[error("the provider's tool servers could not be read, so the session's set is not known")]
    ProviderUnread(#[source] McpInventoryError),
    /// The inventory the opening reads the provider through is not registered yet.
    #[error(transparent)]
    Inventory(#[from] PortRegistrationError),
    /// The session's project root is no path the wire carries.
    #[error("the session's project root is no path its tool servers can be read at")]
    RootPath(#[source] TextError),
    /// The binding store's rows could not be read.
    #[error(transparent)]
    Store(#[from] McpBindingStoreError),
}

/// Composes the set of tool servers a session opens with, from the attribution table and the
/// binding store, reading a provider through the inventory where the table's first fill of it
/// failed.
pub struct McpSessionToolServers {
    table: Arc<McpAttributionTable>,
    store: McpBindingStore,
    inventory: PortRegistration<Arc<McpInventoryService>>,
    // Each provider's hold over the one read that refills the table after its failed fill.
    refills: KeyedLock<ProviderId>,
}

impl McpSessionToolServers {
    /// A composer reading `table` and `store`, its inventory registered once it is built.
    pub fn new(table: Arc<McpAttributionTable>, store: McpBindingStore) -> Self {
        Self {
            table,
            store,
            inventory: PortRegistration::new("MCP inventory"),
            refills: KeyedLock::new(),
        }
    }

    /// Registers the inventory over the same table, which an opening reads a provider through
    /// where the first fill of it failed. Fails where one is registered already.
    pub fn register_inventory(
        &self,
        inventory: Arc<McpInventoryService>,
    ) -> Result<(), PortRegistrationError> {
        self.inventory.register(inventory)
    }

    /// Resolves every name once at the current root and account. A saved session switch
    /// follows only the same binding. New accounts get their own connector switches.
    pub async fn compose(
        &self,
        provider: &ProviderId,
        account: &ProviderAccountId,
        project: Option<&AttachedProjectRoot>,
        saved: &[SessionToolServer],
    ) -> Result<Vec<SessionToolServer>, McpSessionToolServersError> {
        let root = project
            .map(attached_root_path)
            .transpose()
            .map_err(McpSessionToolServersError::RootPath)?;
        self.ensure_filled(provider, Some((account, root.as_ref())))
            .await?;
        let mut servers = self.current(provider, account, project, root, None).await?;
        Self::apply_saved_switches(&mut servers, saved);
        Ok(servers)
    }

    /// Checks a front against the current personal selection and persisted switches.
    /// Never start another provider service to fill an unavailable inventory during a call.
    pub async fn permits_plugin(
        &self,
        account: &ProviderAccountId,
        project: Option<&AttachedProjectRoot>,
        binding: &McpServerBindingRef,
        selection: &McpPluginLaunch,
    ) -> Result<bool, McpSessionToolServersError> {
        let root = project
            .map(attached_root_path)
            .transpose()
            .map_err(McpSessionToolServersError::RootPath)?;
        let servers = self
            .current(binding.provider(), account, project, root, Some(selection))
            .await?;
        Ok(servers
            .iter()
            .any(|row| &row.binding == binding && row.is_enabled))
    }

    async fn current(
        &self,
        provider: &ProviderId,
        account: &ProviderAccountId,
        project: Option<&AttachedProjectRoot>,
        root: Option<PlacedPath>,
        selected: Option<&McpPluginLaunch>,
    ) -> Result<Vec<SessionToolServer>, McpSessionToolServersError> {
        let stored = self.store.read_provider_bindings(provider).await?;
        let declarations =
            self.table
                .session_declarations(provider, account, root.as_ref(), selected);
        let mut names = HashSet::new();
        let mut servers = Vec::new();
        for (row, native_enabled) in declarations {
            let binding = &row.binding;
            if !names.insert(binding.server_name().clone()) {
                continue;
            }
            let key = McpBindingKey::of(binding);
            let record = stored.bindings.get(&key);
            let disabled = row.disabled_in.iter().any(|origin| match origin {
                McpOverrideOrigin::Placed(path) => Some(path) == root.as_ref(),
                McpOverrideOrigin::ManagedLayer(layer) => layer
                    .provider_account_id
                    .as_ref()
                    .is_none_or(|id| id == account),
            });
            let default = !crate::binding::resolver::is_off_by_default(&row.config);
            let enabled = !row.is_switch_kept_by_daemon
                || record
                    .and_then(|record| record.enabled_override)
                    .unwrap_or(default);
            let is_enabled = enabled
                && native_enabled
                && !disabled
                && row.plugin_verdict.is_none()
                && !project.is_some_and(|project| {
                    record
                        .is_some_and(|record| record.switched_off_in.contains(&project.project_id))
                });
            servers.push(SessionToolServer {
                binding: row.binding,
                is_enabled,
            });
        }
        Ok(servers)
    }

    /// Keeps a session switch off across restarts without transferring it to another binding.
    pub fn apply_saved_switches(servers: &mut [SessionToolServer], saved: &[SessionToolServer]) {
        let saved_off: HashSet<_> = saved
            .iter()
            .filter(|server| !server.is_enabled)
            .map(|server| McpBindingKey::of(&server.binding))
            .collect();
        if !saved_off.is_empty() {
            for server in servers {
                server.is_enabled &= !saved_off.contains(&McpBindingKey::of(&server.binding));
            }
        }
    }

    /// Reads the same stored settings as inventory for the declarations a live leg serves.
    pub async fn read_tool_overrides(
        &self,
        provider: &ProviderId,
        bindings: HashMap<McpServerName, McpServerBindingRef>,
    ) -> Result<McpToolSettings, McpSessionToolServersError> {
        let lifetimes = bindings
            .iter()
            .map(|(name, binding)| (name.clone(), self.table.binding_lifetime(binding)))
            .collect();
        let stored = self.store.read_provider_bindings(provider).await?;
        let overrides = bindings
            .into_iter()
            .filter_map(|(name, binding)| {
                let row = stored.bindings.get(&McpBindingKey::of(&binding))?;
                (!row.tool_overrides.is_empty()).then(|| (name, row.tool_overrides.clone()))
            })
            .collect();
        Ok(McpToolSettings {
            overrides,
            lifetimes,
        })
    }

    /// Reads the current attached root so a stored leg uses the same project as an opening.
    pub async fn project_root(
        &self,
        session: sidekicks_contracts::session::id::SessionId,
    ) -> Result<Option<AttachedProjectRoot>, McpSessionToolServersError> {
        self.inventory
            .require_port()?
            .sources
            .projects
            .read_project_root_of_session(session)
            .await
            .map_err(|error| {
                McpSessionToolServersError::ProviderUnread(McpInventoryError::Projects(error))
            })
    }

    /// The bindings whose daemon switch is off for runs, read as [`Self::compose`] reads them.
    /// Match against the session's own load since accounts at one root can load different servers.
    pub async fn read_off_for_runs(
        &self,
        provider: &ProviderId,
    ) -> Result<Vec<McpServerBindingRef>, McpSessionToolServersError> {
        Ok(self
            .read_rows(provider)
            .await?
            .into_iter()
            .filter(|row| {
                row.declaration.is_switch_kept_by_daemon
                    && row
                        .stored
                        .as_ref()
                        .is_some_and(|stored| stored.enabled_override == Some(false))
            })
            .map(|row| row.declaration.binding)
            .collect())
    }

    // `provider`'s binding rows, from the table's declarations and the store's rows, once the
    // table's first fill of the provider ended, after one read of the provider where it failed.
    async fn read_rows(
        &self,
        provider: &ProviderId,
    ) -> Result<Vec<McpBindingRow>, McpSessionToolServersError> {
        self.ensure_filled(provider, None).await?;
        let declarations = self.table.config_declarations(provider);
        let stored = self.store.read_provider_bindings(provider).await?;
        Ok(resolve_declared_rows(
            declarations.iter().collect(),
            Some(&stored),
        ))
    }

    // Reads `provider` through the inventory under its hold, unless an opening that held it first
    // already refilled the table, so the openings that meet one failed fill share one read.
    async fn ensure_filled(
        &self,
        provider: &ProviderId,
        session: Option<(&ProviderAccountId, Option<&PlacedPath>)>,
    ) -> Result<(), McpSessionToolServersError> {
        let complete = || {
            session.is_none_or(|(account, root)| {
                self.table.has_session_config(provider, account, root)
            })
        };
        if self.table.wait_for_first_fill(provider).await == McpFirstFill::Filled && complete() {
            return Ok(());
        }
        let _hold = self.refills.acquire(provider.clone()).await;
        if self.table.wait_for_first_fill(provider).await == McpFirstFill::Filled && complete() {
            return Ok(());
        }
        self.inventory
            .require_port()?
            .read_declarations(provider)
            .await
            .map_err(McpSessionToolServersError::ProviderUnread)?;
        Ok(())
    }
}
