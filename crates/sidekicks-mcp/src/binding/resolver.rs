//! The binding resolver: each provider's reading folded into binding rows beside what the store
//! keeps for them, the attached project roots as a driver's read takes them, and the attribution
//! table that says which binding a server name a session reports resolves to.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::{McpBindingScope, McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_provider::driver::mcp_server::project_servers::ProjectMcpServers;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpConfiguredServer, McpServerDeclaration, McpSessionConfig,
    ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::project::records::{AttachedProjectRoot, DetachedProjectRoot};
use tokio::sync::Notify;

use crate::binding::store::{McpBindingKey, McpStoredBinding, McpStoredBindings};
use crate::errors::McpRefusal;

mod probes;

/// The scopes a session in no project root loads its servers from, in the order a name two of them
/// declare resolves: an administrator's first, as both providers rank it above the person's.
const ROOT_FREE_SCOPES: [McpBindingScope; 3] = [
    McpBindingScope::Managed,
    McpBindingScope::User,
    McpBindingScope::Plugin,
];

/// One binding as the inventory lists it: the driver's declaration, under the binding it is
/// served as, and what the store keeps for it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct McpBindingRow {
    /// The declaration under its own binding.
    pub(crate) declaration: McpServerDeclaration,
    /// What the store keeps for the binding, the default where it has no row yet; `None` when the
    /// store did not answer.
    pub(crate) stored: Option<McpStoredBinding>,
}

/// Provider declarations and name resolution by project and account. Status prefers
/// a session's reported bindings. Calls can also identify the account in use.
/// Reads are stamped before asking the driver. Only the newest read replaces each
/// of the config and account reports, under a lock never held across an await.
/// Openings wait for the first fill and unresolved legs retry on each replacement.
#[derive(Debug, Default)]
pub struct McpAttributionTable {
    roots: Mutex<McpAttributionRoots>,
    next_read_stamp: AtomicU64,
    waiting_legs: McpWaitingLegs,
    fills: Notify,
}

/// Native connections last for a process. A declaration removed since it started
/// stays retired even if its first successful status arrives after the removal.
#[derive(Debug)]
pub struct McpNativeLaunch {
    provider: ProviderId,
    root: Option<PlacedPath>,
    retired: Mutex<HashMap<McpBindingKey, McpBindingLifetime>>,
}

impl McpNativeLaunch {
    /// The first lifetime retired during this launch, if any.
    pub fn retired_lifetime(&self, binding: &McpServerBindingRef) -> Option<McpBindingLifetime> {
        lock(&self.retired)
            .get(&McpBindingKey::of(binding))
            .cloned()
    }
}

/// How a provider's first fill of the table ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpFirstFill {
    /// A read replaced the provider's declarations.
    Filled,
    /// The fill's read of the provider failed and no read has replaced its declarations since.
    Failed,
}

/// A leg holding reports whose names resolved to no binding, handed each replacement of the table
/// to resolve them again.
pub(crate) trait McpUnresolvedReports: Send + Sync {
    /// Resolves the held reports against the table again, applying each that resolves now.
    fn resolve_again(&self);
}

// The legs waiting on the table's next replacement, each held weakly so a retired leg goes.
#[derive(Default)]
struct McpWaitingLegs(Mutex<Vec<Weak<dyn McpUnresolvedReports>>>);

/// The table's bindings, per provider, root and server name.
#[derive(Debug, Default)]
struct McpAttributionRoots {
    /// Only live legs and workflow calls need an identity across successive reads.
    lifetimes: HashMap<McpBindingKey, Arc<()>>,
    native_launches: Vec<Weak<McpNativeLaunch>>,
    /// What the provider loads at each root by its own config, as its last inventory read said.
    provider_loaded:
        HashMap<ProviderId, HashMap<PlacedPath, HashMap<McpServerName, McpServerBindingRef>>>,
    /// Only unscoped declarations can resolve without knowing which account is in use.
    root_free: HashMap<ProviderId, HashMap<McpServerName, McpServerBindingRef>>,
    /// The declarations each provider's own config made at the newest read that replaced them.
    config_declarations: HashMap<ProviderId, Vec<McpServerDeclaration>>,
    /// The bindings each provider's accounts declared at the newest read that asked them.
    account_declared: HashMap<ProviderId, Vec<McpAccountServers>>,
    /// The uninterrupted lifetime of each source in those declarations.
    probe_sources: HashMap<ProviderId, probes::ProbeSources>,
    /// Provider precedence and switches by root, independent of the displayed file origins.
    session_configs: HashMap<ProviderId, Vec<McpSessionConfig>>,
    /// The stamp of the newest read that replaced each provider's bindings.
    applied_stamps: HashMap<ProviderId, u64>,
    /// The stamp of the newest read that asked each provider's accounts and replaced their
    /// bindings.
    applied_account_stamps: HashMap<ProviderId, u64>,
    /// The providers whose fill's read failed before any read replaced their declarations.
    failed_first_fills: HashSet<ProviderId>,
}

impl McpAttributionRoots {
    /// A project report from this account takes precedence over the personal
    /// reading. A missing name or report leaves the ordinary selection in force.
    fn permits_at(
        &self,
        declaration: &McpServerDeclaration,
        name: &McpServerName,
        root: Option<&PlacedPath>,
        account: Option<&ProviderAccountId>,
    ) -> bool {
        let binding = &declaration.binding;
        let provider = binding.provider();
        let servers = account.and_then(|id| self.account_servers(provider, id));
        let load = root.and_then(|path| servers?.root_loads.get(path));
        let winner = load.and_then(|load| load.bindings.get(name));
        // Only the conflicting personal reading of this folder yields to the
        // account's reported winner. Administrator overrides still apply.
        let fallback = root.filter(|_| winner.is_none());
        if has_override(&declaration.superseded_in, account, &[fallback]) {
            return false;
        }
        if let Some(load) = load {
            if matches!(binding, McpServerBindingRef::Project { .. })
                && load.rejected_projects.contains(name)
            {
                return false;
            }
            if let Some(winner) = winner {
                return winner == binding && !load.disabled.contains(name);
            }
        }
        if root.is_none()
            && let Some(servers) = servers
            && matches!(
                binding,
                McpServerBindingRef::Managed { .. } | McpServerBindingRef::User { .. }
            )
            && let Some(rows) = &servers.declarations
            && let Some(winner) = rows.iter().find(|row| {
                matches!(row.binding, McpServerBindingRef::Managed { .. })
                    && row.binding.provider() == provider
                    && row.binding.server_name() == name
                    && row.managed_account() == Some((&servers.provider_account_id, true))
            })
        {
            return &winner.binding == binding;
        }
        self.bindings(provider, root)
            .and_then(|bindings| bindings.get(name))
            .is_none_or(|winner| winner == binding)
    }

    fn bindings(
        &self,
        provider: &ProviderId,
        root: Option<&PlacedPath>,
    ) -> Option<&HashMap<McpServerName, McpServerBindingRef>> {
        match root {
            Some(root) => self.provider_loaded.get(provider)?.get(root),
            None => self.root_free.get(provider),
        }
    }

    fn account_servers(
        &self,
        provider: &ProviderId,
        account: &ProviderAccountId,
    ) -> Option<&McpAccountServers> {
        self.account_declared
            .get(provider)?
            .iter()
            .find(|servers| &servers.provider_account_id == account)
    }
}

/// Whether a reading asked the provider's accounts, which decides where the table takes the
/// accounts' bindings from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpAccountsAsked {
    /// The reading's own account servers replace the accounts' bindings.
    Asked,
    /// The reading asked no account, so the accounts' bindings the last asking read left stand.
    NotAsked,
}

impl McpBindingRow {
    /// Whether the binding's own switch leaves it on: the daemon's switch where it keeps the
    /// binding's, else the declaration's own `enabled`, on where it sets none; `None` where the
    /// daemon keeps the switch and the store did not answer.
    pub(crate) fn own_switch(&self) -> Option<bool> {
        let is_declared_on = !is_off_by_default(&self.declaration.config);
        if !self.declaration.is_switch_kept_by_daemon {
            return Some(is_declared_on);
        }
        self.stored
            .as_ref()
            .map(|stored| stored.enabled_override.unwrap_or(is_declared_on))
    }
}

/// Keep every account declaration until the caller selects a representative for the
/// inventory, checks a particular account or enumerates all addresses for sign-out.
pub(crate) fn resolve_binding_rows(
    reading: &ProviderMcpServersReading,
    stored: Option<&McpStoredBindings>,
) -> Vec<McpBindingRow> {
    let declarations = reading.declarations.iter().chain(
        reading
            .account_servers
            .iter()
            .flat_map(|account| account.declarations.as_deref().unwrap_or_default()),
    );
    resolve_declared_rows(declarations.collect(), stored)
}

/// Folds `declarations` into their binding rows as [`resolve_binding_rows`] folds a reading's.
pub(crate) fn resolve_declared_rows(
    declarations: Vec<&McpServerDeclaration>,
    stored: Option<&McpStoredBindings>,
) -> Vec<McpBindingRow> {
    let stored_binding = |binding: &McpServerBindingRef| {
        stored.map(|stored| {
            stored
                .bindings
                .get(&McpBindingKey::of(binding))
                .cloned()
                .unwrap_or_default()
        })
    };
    declarations
        .into_iter()
        .map(|declaration| McpBindingRow {
            declaration: declaration.clone(),
            stored: stored_binding(&declaration.binding),
        })
        .collect()
}

// Apply account and project policy before reserving a name, including on reconnect.
fn eligible(
    row: &McpServerDeclaration,
    provider: &ProviderId,
    root: Option<&PlacedPath>,
    account: Option<&ProviderAccountId>,
) -> bool {
    let binding = &row.binding;
    binding.provider() == provider
        && crate::binding::declared_root(binding).is_none_or(|path| Some(&path) == root)
        && crate::binding::check_policy(binding, &row.kept_out_by, root, account).is_ok()
}

/// An attached project's root as a driver's read takes it: its path, and the WSL 2 distribution
/// it is in, none on Windows itself or outside Windows. Fails with the path's [`TextError`] when
/// the stored root is empty, holds a NUL or passes the path cap.
pub(crate) fn attached_root_path(root: &AttachedProjectRoot) -> Result<PlacedPath, TextError> {
    placed_root_path(&root.canonical_root, root.place.as_ref())
}

/// A detached project's root as a driver's read takes it, as [`attached_root_path`] reads an
/// attached one. Fails with the path's [`TextError`] as that read fails.
pub(crate) fn detached_root_path(root: &DetachedProjectRoot) -> Result<PlacedPath, TextError> {
    placed_root_path(&root.canonical_root, root.place.as_ref())
}

impl McpAttributionTable {
    /// Track removals from before the driver reads its launch configuration.
    /// The leg owns the record, so a relaunch starts with no retired declarations.
    pub fn watch_native_launch(
        &self,
        provider: ProviderId,
        root: Option<PlacedPath>,
    ) -> Arc<McpNativeLaunch> {
        let launch = Arc::new(McpNativeLaunch {
            provider,
            root,
            retired: Mutex::default(),
        });
        let mut roots = lock(&self.roots);
        roots
            .native_launches
            .retain(|entry| entry.strong_count() != 0);
        roots.native_launches.push(Arc::downgrade(&launch));
        launch
    }

    /// Captures the declaration before reading the settings or opening its connection.
    pub(crate) fn binding_lifetime(&self, binding: &McpServerBindingRef) -> McpBindingLifetime {
        let mut roots = lock(&self.roots);
        let lifetimes = &mut roots.lifetimes;
        let key = McpBindingKey::of(binding);
        if let Some(owner) = lifetimes.get(&key) {
            return McpBindingLifetime::new(owner);
        }
        // Failed workflow lookups also take a lifetime, even if inventory never refreshes.
        if lifetimes.len() == lifetimes.capacity() {
            lifetimes.retain(|_, owner| Arc::weak_count(owner) != 0);
        }
        McpBindingLifetime::new(lifetimes.entry(key).or_default())
    }

    /// Retires pending calls before the removal releases the approval writer.
    pub(crate) fn retire_binding(&self, binding: &McpServerBindingRef) {
        let mut roots = lock(&self.roots);
        let key = McpBindingKey::of(binding);
        if let Some(sources) = roots.probe_sources.get_mut(&key.provider) {
            sources.retire(&key, self.next_read_stamp.load(Ordering::SeqCst));
        }
        // An unread declaration may not have an owner yet. Either way the
        // process must see a retired lifetime, never its replacement's.
        let lifetime = McpBindingLifetime::new(&roots.lifetimes.remove(&key).unwrap_or_default());
        let root = crate::binding::declared_root(binding);
        roots.native_launches.retain(|entry| {
            let Some(launch) = entry.upgrade() else {
                return false;
            };
            if launch.provider == key.provider && (root.is_none() || launch.root == root) {
                lock(&launch.retired)
                    .entry(key.clone())
                    .or_insert_with(|| lifetime.clone());
            }
            true
        });
    }

    /// The stamp of a read about to start, later than every stamp handed out before it.
    pub(crate) fn stamp_read(&self) -> u64 {
        self.next_read_stamp.fetch_add(1, Ordering::SeqCst)
    }

    /// A newer folder or account report invalidates an older pending call's evidence.
    pub(crate) fn is_current_read(&self, provider: &ProviderId, stamp: u64) -> bool {
        let roots = lock(&self.roots);
        roots.applied_stamps.get(provider) == Some(&stamp)
            && roots.applied_account_stamps.get(provider) == Some(&stamp)
    }

    /// Holds `leg` until the table's next replacement, which hands it the new bindings; a leg
    /// that has ended meanwhile is let go first.
    pub(crate) fn wait_for_replacement(&self, leg: Weak<dyn McpUnresolvedReports>) {
        let mut waiting = lock(&self.waiting_legs.0);
        waiting.retain(|waiting_leg| waiting_leg.strong_count() > 0);
        waiting.push(leg);
    }

    /// Replaces whole what `provider` loads by its own config with what the read stamped `stamp`
    /// says, unless a read stamped later already replaced it, and answers whether it did: at each
    /// root, where a root missing from the reading resolves no provider-loaded name afterwards,
    /// and in no root, from the bindings it declares in a root-free scope. Where a root's list
    /// names a server twice, its first binding stands; where two root-free scopes declare one
    /// name, the scope first in [`ROOT_FREE_SCOPES`] stands. The accounts' bindings come from the
    /// reading where `accounts` says it asked them and no read stamped later that asked them has
    /// replaced them, even where a later read replaced the rest, else from the last read that did.
    /// Each leg waiting on the table then resolves its held reports again.
    pub(crate) fn replace_provider_loaded(
        &self,
        provider: &ProviderId,
        project_servers: Option<&dyn ProjectMcpServers>,
        reading: &ProviderMcpServersReading,
        accounts: McpAccountsAsked,
        stamp: u64,
    ) -> bool {
        let loaded = read_provider_loaded(reading, project_servers);
        let configs: Vec<_> = reading
            .session_configs
            .iter()
            .filter(|config| {
                !reading
                    .failed_roots
                    .iter()
                    .any(|failed| Some(&failed.root) == config.root.as_ref())
            })
            .cloned()
            .collect();
        let root_free = find_root_free(&reading.declarations, &configs, project_servers);
        let is_later = |applied: Option<&u64>| applied.is_some_and(|applied| *applied > stamp);
        let is_newest = {
            let mut roots = lock(&self.roots);
            let is_newest = !is_later(roots.applied_stamps.get(provider));
            let takes_accounts = accounts == McpAccountsAsked::Asked
                && !is_later(roots.applied_account_stamps.get(provider));
            if !is_newest && !takes_accounts {
                return false;
            }
            let accounts = takes_accounts.then(|| {
                reading
                    .account_servers
                    .iter()
                    .filter(|account| {
                        !reading
                            .failed_accounts
                            .iter()
                            .any(|failed| failed.provider_account_id == account.provider_account_id)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            });
            roots.index_probe_sources(
                provider,
                is_newest.then_some(reading.declarations.as_slice()),
                accounts.as_deref(),
            );
            if let Some(accounts) = accounts {
                roots.account_declared.insert(provider.clone(), accounts);
                roots.applied_account_stamps.insert(provider.clone(), stamp);
            }
            if is_newest {
                roots
                    .config_declarations
                    .insert(provider.clone(), reading.declarations.clone());
                roots.provider_loaded.insert(provider.clone(), loaded);
                roots.root_free.insert(provider.clone(), root_free);
                roots.session_configs.insert(provider.clone(), configs);
                roots.applied_stamps.insert(provider.clone(), stamp);
                roots.failed_first_fills.remove(provider);
            }
            is_newest
        };
        self.resolve_waiting_legs();
        if is_newest {
            self.fills.notify_waiters();
        }
        is_newest
    }

    /// Records that the fill's read of `provider` failed, which ends the first fill's wait for a
    /// provider no read has replaced yet.
    pub(crate) fn record_failed_fill(&self, provider: &ProviderId) {
        {
            let mut roots = lock(&self.roots);
            if roots.applied_stamps.contains_key(provider) {
                return;
            }
            roots.failed_first_fills.insert(provider.clone());
        }
        self.fills.notify_waiters();
    }

    /// Waits until `provider`'s first fill of the table ended, answering at once where it has.
    pub async fn wait_for_first_fill(&self, provider: &ProviderId) -> McpFirstFill {
        loop {
            let filled = self.fills.notified();
            tokio::pin!(filled);
            // Registered before the check, so a fill landing between the two still wakes it.
            filled.as_mut().enable();
            {
                let roots = lock(&self.roots);
                if roots.applied_stamps.contains_key(provider) {
                    return McpFirstFill::Filled;
                }
                if roots.failed_first_fills.contains(provider) {
                    return McpFirstFill::Failed;
                }
            }
            filled.await;
        }
    }

    /// The declarations `provider`'s own config made at the newest read that replaced them, none
    /// before a read did.
    pub(crate) fn config_declarations(&self, provider: &ProviderId) -> Vec<McpServerDeclaration> {
        lock(&self.roots)
            .config_declarations
            .get(provider)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether the provider read this exact folder and account, even if it has no apps.
    pub(crate) fn has_session_config(
        &self,
        provider: &ProviderId,
        account: &ProviderAccountId,
        root: Option<&PlacedPath>,
    ) -> bool {
        let roots = lock(&self.roots);
        roots
            .account_servers(provider, account)
            .is_some_and(|entry| entry.declarations.is_some())
            && roots
                .session_configs
                .get(provider)
                .is_some_and(|configs| configs.iter().any(|config| config.root.as_ref() == root))
    }

    /// The launch selected by the same account and project policy as a session.
    /// The first eligible declaration owns the name even if it is switched off.
    pub(crate) fn selected(
        &self,
        binding: &McpServerBindingRef,
        root: Option<&PlacedPath>,
        account: Option<&ProviderAccountId>,
    ) -> Result<McpConfiguredServer, McpRefusal> {
        let roots = lock(&self.roots);
        let provider = binding.provider();
        let missing = || McpRefusal::ServerConfigUnreadable {
            binding: Box::new(binding.clone()),
        };
        let config = roots
            .session_configs
            .get(provider)
            .and_then(|configs| configs.iter().find(|config| config.root.as_ref() == root))
            .ok_or_else(missing)?;
        let declarations = roots
            .config_declarations
            .get(provider)
            .ok_or_else(missing)?;
        config
            .servers
            .iter()
            .filter(|candidate| candidate.binding.server_name() == binding.server_name())
            .find(|candidate| {
                declarations.iter().any(|row| {
                    row.binding == candidate.binding && eligible(row, provider, root, account)
                })
            })
            .filter(|candidate| candidate.is_enabled && &candidate.binding == binding)
            .cloned()
            .ok_or_else(|| McpRefusal::ServerNotRunning {
                binding: Box::new(binding.clone()),
            })
    }

    /// The ordered candidates for one opening. Read the config, switches and account
    /// together so a concurrent refresh cannot mix two inventories.
    pub(crate) fn session_declarations(
        &self,
        provider: &ProviderId,
        account: &ProviderAccountId,
        root: Option<&PlacedPath>,
    ) -> Vec<(McpServerDeclaration, Option<McpConfiguredServer>)> {
        let roots = lock(&self.roots);
        let Some(servers) = roots.account_servers(provider, account) else {
            tracing::warn!("MCP account policy is unreadable, leaving external servers off");
            return Vec::new();
        };
        let Some(config) = roots
            .session_configs
            .get(provider)
            .into_iter()
            .flatten()
            .find(|config| config.root.as_ref() == root)
        else {
            tracing::warn!("MCP project policy is unreadable, leaving external servers off");
            return Vec::new();
        };
        let mut declarations = Vec::new();
        if let Some(rows) = roots.config_declarations.get(provider) {
            let by_key: HashMap<_, _> = rows
                .iter()
                .map(|row| (McpBindingKey::of(&row.binding), row))
                .collect();
            for server in &config.servers {
                if let Some(row) = by_key.get(&McpBindingKey::of(&server.binding)) {
                    declarations.push(((*row).clone(), Some(server.clone())));
                }
            }
        }
        if let Some(entries) = &servers.declarations {
            declarations.extend(
                entries
                    .iter()
                    .filter(|row| {
                        !matches!(
                            &row.binding,
                            McpServerBindingRef::Connector { scope_ref, .. } if scope_ref != account
                        )
                    })
                    .cloned()
                    .map(|row| (row, None)),
            );
        }
        declarations.retain(|(row, _)| eligible(row, provider, root, Some(account)));
        declarations
    }

    /// The provider's effective switch, including overrides whose display origin is
    /// a config file instead of the repository directory.
    pub(crate) fn is_disabled_at(
        &self,
        binding: &McpServerBindingRef,
        root: Option<&PlacedPath>,
    ) -> bool {
        lock(&self.roots)
            .session_configs
            .get(binding.provider())
            .into_iter()
            .flatten()
            .find(|config| config.root.as_ref() == root)
            .and_then(|config| {
                config
                    .servers
                    .iter()
                    .find(|server| &server.binding == binding)
            })
            .is_some_and(|server| !server.is_enabled)
    }

    // Hands every leg waiting on the table the replacement, each resolving its held reports again.
    fn resolve_waiting_legs(&self) {
        let waiting = std::mem::take(&mut *lock(&self.waiting_legs.0));
        for leg in waiting.iter().filter_map(Weak::upgrade) {
            leg.resolve_again();
        }
    }

    /// Reported names the provider itself loads here, excluding account-only declarations.
    pub(crate) fn provider_bindings(
        &self,
        provider: &ProviderId,
        root: Option<&PlacedPath>,
    ) -> HashMap<McpServerName, McpServerBindingRef> {
        lock(&self.roots)
            .bindings(provider, root)
            .cloned()
            .unwrap_or_default()
    }

    /// Check the original binding against the project and any distinct working
    /// folder in one reading. A checkout cannot replace the project's declaration.
    pub(crate) fn permits_call(
        &self,
        declaration: &McpServerDeclaration,
        project_servers: Option<&dyn ProjectMcpServers>,
        root: Option<&PlacedPath>,
        account: Option<&ProviderAccountId>,
        working: Option<&PlacedPath>,
    ) -> bool {
        let Some(name) = reported_name(&declaration.binding, project_servers) else {
            return false;
        };
        let roots = lock(&self.roots);
        roots.permits_at(declaration, &name, root, account)
            && working.is_none_or(|path| roots.permits_at(declaration, &name, Some(path), account))
    }

    /// What the provider loads at this root without assuming an account.
    /// A missing name never falls back to another root or scope.
    pub fn resolve(
        &self,
        provider: &ProviderId,
        root: Option<&PlacedPath>,
        server_name: &McpServerName,
    ) -> Option<McpServerBindingRef> {
        lock(&self.roots)
            .bindings(provider, root)?
            .get(server_name)
            .cloned()
    }
}

/// Whether a switch or superseding declaration applies in these folders or to this account.
pub(crate) fn has_override(
    origins: &[McpOverrideOrigin],
    account: Option<&ProviderAccountId>,
    folders: &[Option<&PlacedPath>],
) -> bool {
    origins.iter().any(|origin| match origin {
        McpOverrideOrigin::Placed(path) => folders.contains(&Some(path)),
        McpOverrideOrigin::ManagedLayer(layer) => layer
            .provider_account_id
            .as_ref()
            .is_none_or(|id| Some(id) == account),
    })
}

/// The canonical project root and distribution used by a binding or a live session.
pub(crate) fn placed_root_path(
    canonical_root: &Path,
    place: Option<&Place>,
) -> Result<PlacedPath, TextError> {
    Ok(PlacedPath {
        path: FilesystemPath::new(canonical_root.to_string_lossy().into_owned())?,
        place: match place {
            Some(Place::Wsl(place)) => Some(place.clone()),
            Some(Place::Windows(_)) | None => None,
        },
    })
}

/// Whether the declaration starts switched off.
pub(crate) fn is_off_by_default(config: &McpServerConfigView) -> bool {
    match config {
        McpServerConfigView::Stdio { enabled, .. }
        | McpServerConfigView::Http { enabled, .. }
        | McpServerConfigView::Sse { enabled, .. }
        | McpServerConfigView::Unknown { enabled } => *enabled == Some(false),
        McpServerConfigView::Ws { .. } => false,
    }
}

impl fmt::Debug for McpWaitingLegs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpWaitingLegs")
            .field("count", &lock(&self.0).len())
            .finish()
    }
}

// Native reports can qualify a name with its plugin. Never substitute a bare
// name for an invalid report, since it can belong to another server.
fn reported_name(
    binding: &McpServerBindingRef,
    project_servers: Option<&dyn ProjectMcpServers>,
) -> Option<McpServerName> {
    match project_servers {
        Some(servers) => McpServerName::new(servers.reported_server_name(binding)).ok(),
        None => Some(binding.server_name().clone()),
    }
}

// The first binding in provider precedence order owns each reported name.
fn index_binding(
    names: &mut HashMap<McpServerName, McpServerBindingRef>,
    binding: &McpServerBindingRef,
    project_servers: Option<&dyn ProjectMcpServers>,
) {
    if let Some(name) = reported_name(binding, project_servers) {
        names.entry(name).or_insert_with(|| binding.clone());
    }
}

// What `reading` says the provider loads at each root by its own config, each name to the first
// binding the root's list gives it.
fn read_provider_loaded(
    reading: &ProviderMcpServersReading,
    project_servers: Option<&dyn ProjectMcpServers>,
) -> HashMap<PlacedPath, HashMap<McpServerName, McpServerBindingRef>> {
    reading
        .roots
        .iter()
        .map(|root| {
            let mut names = HashMap::new();
            for binding in &root.provider_loaded {
                index_binding(&mut names, binding, project_servers);
            }
            (root.root.clone(), names)
        })
        .collect()
}

// A provider that supplies session configs selects its chat plugins there.
// Otherwise plugins join the other root-free declarations in scope order.
fn find_root_free(
    declared: &[McpServerDeclaration],
    configs: &[McpSessionConfig],
    project_servers: Option<&dyn ProjectMcpServers>,
) -> HashMap<McpServerName, McpServerBindingRef> {
    let mut root_free = HashMap::new();
    for scope in ROOT_FREE_SCOPES {
        if scope == McpBindingScope::Plugin && !configs.is_empty() {
            let Some(chat) = configs.iter().find(|config| config.root.is_none()) else {
                continue;
            };
            for server in &chat.servers {
                if server.plugin.is_some() && server.is_enabled {
                    index_binding(&mut root_free, &server.binding, project_servers);
                }
            }
            continue;
        }
        for declaration in declared {
            if McpBindingKey::of(&declaration.binding).scope == scope {
                index_binding(&mut root_free, &declaration.binding, project_servers);
            }
        }
    }
    root_free
}

#[cfg(test)]
mod tests;
