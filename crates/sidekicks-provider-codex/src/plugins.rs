//! Browse and change plugins on the terminal service. Only Codex chooses a plugin's source,
//! version and availability. The plugin browser never accepts an installation path from a row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{FutureExt, future::BoxFuture};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginCarriedItems, PluginInstallRequest,
    PluginOptionValues, PluginOptionsResponse, PluginReadResponse, PluginRef, PluginSection,
    PluginSource, PluginSummary, PluginToken,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::inventory::{
    child, empty_items, hook, item, metadata, read_files,
};
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, PluginInventory, PluginListing, PluginTarget, ProviderPlugins,
    plugin_failure, plugin_revision, plugin_source, require_revision, token,
};
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_provider::wsl::GuestHome;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    MARKETPLACE_ADD_METHOD, MARKETPLACE_REMOVE_METHOD, PLUGIN_INSTALLED_METHOD, PLUGIN_LIST_METHOD,
    PLUGIN_READ_METHOD,
};
use crate::lifecycle::CodexDriver;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};

pub(crate) mod accounts;
pub(crate) mod apps;
mod catalog;
mod terminal;
use terminal::Terminal;
pub(crate) mod installation;

pub(crate) use catalog::PluginCatalog;
use installation::{Installation, Package};

/// The marketplace metadata Codex writes after a successful upgrade.
const MARKETPLACES: &str = ".tmp/marketplaces";
const INSTALL_RECORD: &str = ".codex-marketplace-install.json";

#[derive(Deserialize)]
struct Listing {
    marketplaces: Vec<Marketplace>,
    #[serde(skip)]
    warning: Option<NonEmptyText>,
    #[serde(default, rename = "marketplaceLoadErrors")]
    load_errors: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Marketplace {
    name: String,
    path: Option<PathBuf>,
    plugins: Vec<Summary>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    id: String,
    remote_plugin_id: Option<String>,
    name: String,
    source: Value,
    interface: Option<Interface>,
    installed: bool,
    enabled: bool,
    version: Option<String>,
    local_version: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Interface {
    display_name: Option<String>,
    short_description: Option<String>,
    long_description: Option<String>,
}

#[derive(Deserialize)]
struct Reading {
    plugin: Detail,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    summary: Summary,
    skills: Vec<Value>,
    hooks: Vec<Value>,
    mcp_servers: Vec<String>,
    apps: Vec<apps::App>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MarketplaceLocation {
    name: String,
    path: Option<PathBuf>,
}

struct Selection {
    marketplace: Arc<MarketplaceLocation>,
    plugin: Summary,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PluginAddress {
    marketplace: Arc<MarketplaceLocation>,
    id: String,
    name: String,
    remote_plugin_id: Option<String>,
}

impl Marketplace {
    fn location(&self) -> Arc<MarketplaceLocation> {
        Arc::new(MarketplaceLocation {
            name: self.name.clone(),
            path: self.path.clone(),
        })
    }
}

impl Listing {
    fn selections(self) -> impl Iterator<Item = Selection> {
        self.marketplaces
            .into_iter()
            .filter(|market| !market.name.starts_with(MARKETPLACE_PREFIX))
            .flat_map(|market| {
                let marketplace = market.location();
                market.plugins.into_iter().map(move |plugin| Selection {
                    marketplace: Arc::clone(&marketplace),
                    plugin,
                })
            })
    }
}

impl PluginAddress {
    fn new(marketplace: Arc<MarketplaceLocation>, plugin: &Summary) -> Self {
        Self {
            marketplace,
            id: plugin.id.clone(),
            name: plugin.name.clone(),
            remote_plugin_id: plugin.remote_plugin_id.clone(),
        }
    }

    fn params(&self) -> Result<Value, CodexError> {
        if let Some(path) = &self.marketplace.path {
            Ok(json!({"marketplacePath":path, "pluginName":self.name}))
        } else {
            // Despite the protocol field name the remote endpoint takes the provider id.
            let id = self
                .remote_plugin_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    CodexError::Driver(plugin_failure("Codex didn't identify the remote plugin."))
                })?;
            Ok(json!({"remoteMarketplaceName":self.marketplace.name, "pluginName":id}))
        }
    }

    async fn detail(&self, connection: &CodexAppServerConnection) -> Result<Detail, CodexError> {
        let reading: Reading = request(connection, PLUGIN_READ_METHOD, self.params()?).await?;
        let plugin = &reading.plugin.summary;
        if plugin.id != self.id
            || plugin.name != self.name
            || plugin.remote_plugin_id != self.remote_plugin_id
        {
            return Err(CodexError::Driver(plugin_failure(
                "Codex returned details for another plugin.",
            )));
        }
        Ok(reading.plugin)
    }
}

impl Selection {
    fn address(&self) -> PluginAddress {
        PluginAddress::new(Arc::clone(&self.marketplace), &self.plugin)
    }

    fn section(&self) -> PluginSection {
        match self.marketplace.name.as_str() {
            "workspace-directory" => PluginSection::Workspace,
            name if name.starts_with("workspace-shared-with-me") => PluginSection::SharedWithMe,
            _ => PluginSection::Catalog,
        }
    }

    fn revision(&self, target: &PluginTarget) -> Result<PluginToken, DriverError> {
        let account =
            accounts::private_marketplace(&self.marketplace.name).then_some(&target.account);
        plugin_revision((
            &target.terminal,
            account,
            &self.marketplace.name,
            &self.marketplace.path,
            &self.plugin.id,
            &self.plugin.name,
            &self.plugin.remote_plugin_id,
            &self.plugin.source,
            &self.plugin.version,
            &self.plugin.local_version,
            self.plugin.installed,
        ))
    }

    fn summary(&self, target: &PluginTarget) -> Result<PluginSummary, DriverError> {
        let interface = self.plugin.interface.as_ref();
        Ok(PluginSummary {
            revision: self.revision(target)?,
            id: token(&self.plugin.id)?,
            provider: DESCRIPTOR.provider_id(),
            name: token(&self.plugin.name)?,
            display_name: interface
                .and_then(|entry| entry.display_name.clone())
                .and_then(NonEmptyText::new)
                .or_else(|| NonEmptyText::new(self.plugin.name.clone()))
                .ok_or_else(|| plugin_failure("Codex returned a plugin with no name."))?,
            marketplace: token(&self.marketplace.name)?,
            description: interface
                .and_then(|entry| {
                    entry
                        .short_description
                        .as_ref()
                        .or(entry.long_description.as_ref())
                })
                .cloned()
                .unwrap_or_default(),
            installed: self.plugin.installed,
            account_scoped: accounts::private_marketplace(&self.marketplace.name),
            has_options: false,
            load_error: None,
        })
    }

    fn source(&self, home: &Path) -> Result<PluginSource, DriverError> {
        if self.plugin.source["type"] == "git" {
            return plugin_source(
                &self.marketplace.name,
                self.plugin.source["url"].as_str(),
                self.plugin.source["sha"].as_str(),
            );
        }
        let record = child(&home.join(MARKETPLACES), &self.marketplace.name)
            .map_or_default(|folder| metadata(&folder, INSTALL_RECORD));
        plugin_source(
            &self.marketplace.name,
            record["source"].as_str(),
            record["revision"].as_str(),
        )
    }

    fn installation(&self) -> Option<Installation> {
        if self.marketplace.path.is_none() != self.plugin.remote_plugin_id.is_some()
            || self.plugin.id != format!("{}@{}", self.plugin.name, self.marketplace.name)
        {
            return None;
        }
        Installation::new(
            &self.marketplace.name,
            &self.plugin.name,
            self.plugin.local_version.as_deref(),
            self.plugin.remote_plugin_id.as_deref(),
        )
    }

    fn installed_package(&self, home: &Path) -> Result<Option<Package>, DriverError> {
        let Some(package) = self.installation() else {
            return Ok(None);
        };
        package
            .resolve(home)
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }
}

impl Detail {
    fn items(&self) -> PluginCarriedItems {
        PluginCarriedItems {
            agents: Vec::new(),
            skills: self
                .skills
                .iter()
                .filter_map(|skill| item(skill["name"].as_str()?, skill["description"].as_str()))
                .collect(),
            hooks: self
                .hooks
                .iter()
                .filter_map(|entry| hook(entry["eventName"].as_str()?))
                .collect(),
            mcp_servers: self
                .mcp_servers
                .iter()
                .filter_map(|name| item(name, None))
                .collect(),
        }
    }
}

async fn request<'a, T: DeserializeOwned>(
    connection: impl Into<CodexRequests<'a>>,
    method: &str,
    params: Value,
) -> Result<T, CodexError> {
    let raw = connection.into().request(method, &params).await?;
    serde_json::from_str(raw.get()).map_err(|error| CodexError::Transport {
        detail: format!("Codex returned an unreadable answer to {method}."),
        cause: Some(Box::new(error)),
    })
}

async fn catalog(
    connection: &CodexAppServerConnection,
    force: bool,
) -> Result<Listing, CodexError> {
    // Codex includes its global catalog only when marketplaceKinds is absent. An
    // explicit request adds collections and shared plugins but excludes that catalog.
    let mut listing: Listing = request(
        connection,
        PLUGIN_LIST_METHOD,
        json!({"forceRefetch":force}),
    )
    .await?;
    let more: Result<Listing, _> = request(
        connection,
        PLUGIN_LIST_METHOD,
        json!({
            "marketplaceKinds": [
                "vertical", "workspace-directory", "shared-with-me", "created-by-me-remote"
            ],
            "forceRefetch": force,
        }),
    )
    .await;
    match more {
        Ok(extra) => {
            listing.marketplaces.extend(extra.marketplaces);
            listing.load_errors.extend(extra.load_errors);
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "Could not read optional Codex marketplaces"
            );
            listing.warning =
                NonEmptyText::new("Codex couldn't load the additional marketplaces.".to_owned());
        }
    }
    if !listing.load_errors.is_empty() {
        listing.warning = NonEmptyText::new("Codex couldn't load all the marketplaces.".to_owned());
    }
    Ok(listing)
}

/// The provider-selected installation and the server names it reports for this plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InstalledServers {
    /// The provider's plugin configuration key.
    pub(crate) id: String,
    /// An exact binding includes the remote identity on shared marketplaces.
    pub(crate) scope: PluginToken,
    /// The package this service selected for the plugin.
    pub(crate) installation: Installation,
    /// Names in the catalog, including servers switched off.
    pub(crate) servers: BTreeSet<String>,
}

impl InstalledServers {
    /// A saved grant cannot follow the same short name to another marketplace or workspace.
    pub(crate) fn for_binding<'a>(
        plugins: &'a [Self],
        binding: &McpServerBindingRef,
    ) -> Option<&'a Self> {
        let McpServerBindingRef::Plugin {
            scope_ref,
            server_name,
            ..
        } = binding
        else {
            return None;
        };
        plugins.iter().find(|plugin| {
            plugin.scope == *scope_ref && plugin.servers.contains(server_name.as_str())
        })
    }
}

/// One inventory read. Enablement is local to the folder but the detail request names
/// only a marketplace and plugin. Share that answer only for the exact same installation.
pub(crate) struct InstalledCatalog<'service> {
    connection: &'service CodexAppServerConnection,
    details: BTreeMap<(PluginAddress, Option<String>), Option<BTreeSet<String>>>,
}

impl<'service> InstalledCatalog<'service> {
    /// A fresh snapshot on this service.
    pub(crate) fn new(connection: &'service CodexAppServerConnection) -> Self {
        Self {
            connection,
            details: BTreeMap::new(),
        }
    }

    /// Reads the catalog alone. A global status request can start every configured server
    /// before admission. Missing or ambiguous installations stay off. Fails on a lost listing.
    pub(crate) async fn servers(
        &mut self,
        folders: &[&Path],
    ) -> Result<Vec<InstalledServers>, CodexError> {
        let listing: Listing = request(
            self.connection,
            PLUGIN_INSTALLED_METHOD,
            json!({"cwds":folders}),
        )
        .await?;
        if !listing.load_errors.is_empty() {
            tracing::warn!(
                count = listing.load_errors.len(),
                "Codex omitted unreadable marketplaces"
            );
        }
        let mut entries = BTreeMap::new();
        for selection in listing.selections().filter(|entry| entry.plugin.installed) {
            // Two marketplace paths claiming one id provide no unique installation.
            entries
                .entry(selection.plugin.id.clone())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(selection));
        }
        let mut result = Vec::new();
        for selection in entries
            .into_values()
            .flatten()
            .filter(|entry| entry.plugin.enabled)
        {
            let Some(installation) = selection.installation() else {
                continue;
            };
            let plugin = &selection.plugin;
            let scope = match &plugin.remote_plugin_id {
                None => plugin.id.clone(),
                Some(id) => format!("{}@{id}", plugin.id),
            };
            let Ok(scope) = PluginToken::new(scope) else {
                continue;
            };
            let key = (selection.address(), plugin.local_version.clone());
            let names = match self.details.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let detail = entry.key().0.detail(self.connection).await;
                    let names = match detail {
                        Ok(detail)
                            if detail.summary.local_version == plugin.local_version
                                && detail.summary.installed
                                && detail
                                    .mcp_servers
                                    .iter()
                                    .all(|name| !name.trim().is_empty()) =>
                        {
                            Some(detail.mcp_servers.into_iter().collect())
                        }
                        _ => {
                            tracing::warn!("Codex could not confirm an installed plugin");
                            None
                        }
                    };
                    entry.insert(names)
                }
            };
            if let Some(servers) = names {
                result.push(InstalledServers {
                    id: selection.plugin.id,
                    scope,
                    installation,
                    servers: servers.clone(),
                });
            }
        }
        Ok(result)
    }
}

impl CodexDriver {
    fn plugin_home(&self, guest: Option<&GuestHome>) -> PathBuf {
        guest.map_or_else(
            || self.registry.personal_home(),
            |guest| guest.host_path(&crate::service::registry::personal_folder(guest)),
        )
    }
}

impl ProviderPlugins for CodexDriver {
    fn watch_paths(&self, guest: Option<&GuestHome>) -> Vec<PathBuf> {
        let home = self.plugin_home(guest);
        let mut paths = vec![home.join("config.toml"), home.join(MARKETPLACES)];
        paths.extend(accounts::files::watch_paths(&home));
        paths
    }

    fn revision(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<Option<u64>, DriverError>> {
        async move {
            match guest {
                Some(guest) => Ok(self.guest_plugin_revision(&guest).await?),
                None => Ok(accounts::revision(&self.registry.personal_home()).await?),
            }
        }
        .boxed()
    }

    fn watch_login(&self) -> Option<sidekicks_platforms::LoginEnvironment> {
        self.registry.personal_login()
    }

    fn watched_settings(&self, guest: Option<Arc<GuestHome>>) -> Option<BoxFuture<'_, ()>> {
        Some(
            async move {
                for service in accounts::running(&self.registry, guest.as_deref()) {
                    if let Err(error) = service.refresh_personal_settings(false).await {
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "Could not update a running Codex account's settings"
                        );
                    }
                }
            }
            .boxed(),
        )
    }

    fn browser_guest(&self) -> BoxFuture<'_, Result<Option<Arc<GuestHome>>, DriverError>> {
        self.registry.passive_guest().boxed()
    }

    fn catalog(&self, force_refetch: bool) -> BoxFuture<'_, Result<PluginListing, DriverError>> {
        async move {
            let mut terminal = Terminal::open(
                self,
                self.browser_guest().await?,
                PersonalFolderRead::Config,
                true,
            )
            .await?;
            let listing = catalog(&terminal.connection, force_refetch).await?;
            terminal.verify().await?;
            self.plugin_catalog
                .hold(terminal.held)
                .catalog(&listing, &terminal.target);
            listing.into_catalog(terminal.target)
        }
        .boxed()
    }

    fn installed(
        &self,
        inventory: PluginInventory,
    ) -> BoxFuture<'_, Result<InstalledPlugins, DriverError>> {
        async move {
            let browsing = matches!(inventory, PluginInventory::Browser(_));
            let guest = inventory.guest();
            let read_roots = !browsing || guest.is_none();
            let home = self.plugin_home(guest.map(AsRef::as_ref));
            let mut terminal =
                Terminal::open(self, guest.cloned(), PersonalFolderRead::Config, browsing).await?;
            let listing = terminal.installed().await?;
            terminal.verify().await?;
            if browsing {
                self.plugin_catalog
                    .hold(terminal.held)
                    .installed(&listing, &terminal.target);
            }
            let target = terminal.target;
            tokio::task::spawn_blocking(move || {
                let mut result = InstalledPlugins {
                    target,
                    plugins: Vec::new(),
                    roots: Vec::new(),
                };
                for entry in listing.selections().filter(|entry| entry.plugin.installed) {
                    let mut summary = entry.summary(&result.target)?;
                    if entry.plugin.enabled {
                        match entry.installed_package(&home) {
                            Ok(Some(package)) => {
                                if read_roots {
                                    result.roots.push(read_files(
                                        &summary,
                                        &package.folder,
                                        &package.manifest,
                                        &mut empty_items(),
                                    ));
                                }
                            }
                            Ok(None) => {
                                summary.load_error = NonEmptyText::new(
                                    "Codex couldn't find this plugin's files.".to_owned(),
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    plugin = %entry.plugin.id,
                                    error = &error as &(dyn std::error::Error + 'static),
                                    "Could not read an installed plugin"
                                );
                                summary.load_error = NonEmptyText::new(
                                    "Couldn't read this plugin's files.".to_owned(),
                                );
                            }
                        }
                    }
                    result.plugins.push(summary);
                }
                Ok(result)
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
        }
        .boxed()
    }

    fn read(&self, plugin: PluginRef) -> BoxFuture<'_, Result<PluginReadResponse, DriverError>> {
        async move {
            let (held, address, detail, target) =
                self.plugin_detail(&plugin.id, &plugin.revision).await?;
            let home = held.service().home().codex_home.clone();
            tokio::task::spawn_blocking(move || {
                let mut items = detail.items();
                let selection = Selection {
                    marketplace: address.marketplace,
                    plugin: detail.summary,
                };
                if let Some(package) = selection.installed_package(&home)? {
                    let mut files = empty_items();
                    read_files(
                        &selection.summary(&target)?,
                        &package.folder,
                        &package.manifest,
                        &mut files,
                    );
                    items.agents = files.agents;
                }
                Ok(PluginReadResponse {
                    items,
                    source: selection.source(&home)?,
                    options: Vec::new(),
                    has_apps: !detail.apps.is_empty(),
                })
            })
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
        }
        .boxed()
    }

    fn install(
        &self,
        request: PluginInstallRequest,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.change_installation(
                PluginRef {
                    provider: request.provider,
                    id: request.id,
                    revision: request.revision,
                },
                guest,
                true,
            )
            .await
        }
        .boxed()
    }

    fn uninstall(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.change_installation(plugin, guest, false).boxed()
    }

    fn add_marketplace(
        &self,
        source: String,
        reviewed: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<PluginToken, DriverError>> {
        async move {
            let (repository, reference) = source
                .split_once('#')
                .map_or((source.as_str(), None), |(base, reference)| {
                    (base, Some(reference))
                });
            let rules = if guest.is_some() {
                PathRules::Posix
            } else {
                PathRules::NATIVE
            };
            let params = if rules.is_absolute(&source) {
                json!({"source":source})
            } else {
                json!({"source":repository,"refName":reference})
            };
            let mut terminal =
                Terminal::open(self, guest, PersonalFolderRead::Write, false).await?;
            require_revision(&reviewed, &terminal.target.terminal)?;
            let result = terminal.change(MARKETPLACE_ADD_METHOD, params).await?;
            token(
                result["marketplaceName"]
                    .as_str()
                    .ok_or_else(|| plugin_failure("Codex didn't return the marketplace name."))?,
            )
        }
        .boxed()
    }

    fn remove_marketplace(
        &self,
        name: PluginToken,
        revision: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let mut terminal =
                Terminal::open(self, guest, PersonalFolderRead::Write, false).await?;
            let listing = catalog(&terminal.connection, false)
                .await?
                .into_catalog(terminal.target.clone())?;
            let market = listing
                .marketplaces
                .iter()
                .find(|market| market.name == name && market.removable)
                .ok_or_else(|| {
                    plugin_failure("Codex no longer lists this marketplace for removal.")
                })?;
            require_revision(&revision, &market.revision)?;
            terminal
                .change(MARKETPLACE_REMOVE_METHOD, json!({"marketplaceName":name}))
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn options(
        &self,
        _plugin: PluginRef,
        _guest: Option<Arc<GuestHome>>,
        _values: Option<PluginOptionValues>,
    ) -> BoxFuture<'_, Result<PluginOptionsResponse, DriverError>> {
        async { Err(plugin_failure("Codex has no plugin options.")) }.boxed()
    }

    fn apps(
        &self,
        request: PluginAppListRequest,
        accounts: Vec<RegisteredAccount>,
    ) -> BoxFuture<'_, Result<PluginAppListResponse, DriverError>> {
        async move {
            let (held, _, detail, _) = self
                .plugin_detail(&request.plugin_id, &request.revision)
                .await?;
            apps::list(
                self,
                held.service().dependencies().guest.as_deref(),
                detail.apps,
                accounts,
                request.force_refetch,
            )
            .await
        }
        .boxed()
    }

    fn refresh(
        &self,
        accounts: Vec<RegisteredAccount>,
        _configured: Option<(PluginToken, PluginOptionValues)>,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.plugin_catalog.invalidate();
            let active = accounts::has_plugins(&self.plugin_home(guest.as_deref())).await?;
            let mut first_failure = None;
            let mut refreshed = BTreeSet::new();
            for account in &accounts {
                let refresh = async {
                    let folder = guest.as_ref().map_or_else(
                        || account.credential_home.path().to_owned(),
                        |guest| home_path(&guest.host_path(&guest.data), &account.account_id),
                    );
                    if active || accounts::has_plugins(&folder).await? {
                        refreshed.insert(account.account_id.clone());
                        let account_guest = self
                            .registry
                            .account_on_terminal(guest.as_deref(), &account.account_id)
                            .await
                            .map_err(CodexError::Driver)?;
                        self.registry
                            .read_on_account_home(
                                &account.account_id,
                                account_guest.as_ref(),
                                |service| async move {
                                    service.refresh_personal_settings(true).await
                                },
                            )
                            .await?;
                    }
                    Ok::<_, CodexError>(())
                }
                .await;
                if let Err(error) = refresh {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Couldn't refresh Codex plugins for an account"
                    );
                    first_failure.get_or_insert(error);
                }
            }
            // The full account path above already updated any live copy it held.
            // A removal may leave both files empty, but other settings still apply.
            for service in accounts::running(&self.registry, guest.as_deref()) {
                if service
                    .home()
                    .provider_account_id()
                    .is_some_and(|id| refreshed.contains(id))
                {
                    continue;
                }
                if let Err(error) = service.refresh_personal_settings(true).await {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Couldn't refresh Codex plugins on a running account"
                    );
                    first_failure.get_or_insert(error);
                }
            }
            if let Some(error) = first_failure {
                return Err(error.into());
            }
            Ok(())
        }
        .boxed()
    }
}
