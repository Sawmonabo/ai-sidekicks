//! Browse and change plugins on the terminal service. Only Codex chooses a plugin's source,
//! version and availability. The plugin browser never accepts an installation path from a row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::{FutureExt, future::BoxFuture};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginCarriedItems, PluginInstallRequest,
    PluginOptionValues, PluginOptionsResponse, PluginReadResponse, PluginSection, PluginSource,
    PluginSummary, PluginToken,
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
    InstalledPlugins, PluginInventory, PluginListing, ProviderPlugins, plugin_failure,
    plugin_source, token,
};
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_provider::wsl::GuestHome;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    MARKETPLACE_ADD_METHOD, MARKETPLACE_REMOVE_METHOD, McpServerStatusDetail,
    PLUGIN_INSTALL_METHOD, PLUGIN_INSTALLED_METHOD, PLUGIN_LIST_METHOD, PLUGIN_READ_METHOD,
    PLUGIN_UNINSTALL_METHOD,
};
use crate::lifecycle::CodexDriver;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod accounts;
pub(crate) mod apps;
mod catalog;
pub(crate) mod installation;

pub(crate) use catalog::PluginCatalog;
use installation::{Installation, Package};

/// The marketplace metadata Codex writes after a successful upgrade.
const MARKETPLACES: &str = ".tmp/marketplaces";
const INSTALL_RECORD: &str = ".codex-marketplace-install.json";

#[derive(Deserialize)]
struct Listing {
    marketplaces: Vec<Marketplace>,
}

#[derive(Deserialize)]
struct Marketplace {
    name: String,
    path: Option<PathBuf>,
    plugins: Vec<Summary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    id: String,
    name: String,
    source: Value,
    interface: Option<Interface>,
    installed: bool,
    enabled: bool,
    local_version: Option<String>,
}

#[derive(Deserialize)]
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

struct MarketplaceLocation {
    name: String,
    path: Option<PathBuf>,
}

struct Selection {
    marketplace: Arc<MarketplaceLocation>,
    plugin: Summary,
}

#[derive(Clone)]
struct PluginAddress {
    marketplace: Arc<MarketplaceLocation>,
    name: String,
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
    fn params(&self) -> Value {
        if let Some(path) = &self.marketplace.path {
            json!({"marketplacePath":path, "pluginName":self.name})
        } else {
            json!({"remoteMarketplaceName":self.marketplace.name, "pluginName":self.name})
        }
    }

    async fn detail(&self, connection: &CodexAppServerConnection) -> Result<Detail, CodexError> {
        let reading: Reading = request(connection, PLUGIN_READ_METHOD, self.params()).await?;
        Ok(reading.plugin)
    }
}

impl Selection {
    fn address(&self) -> PluginAddress {
        PluginAddress {
            marketplace: Arc::clone(&self.marketplace),
            name: self.plugin.name.clone(),
        }
    }

    fn section(&self) -> PluginSection {
        match self.marketplace.name.as_str() {
            "workspace-directory" => PluginSection::Workspace,
            name if name.starts_with("workspace-shared-with-me") => PluginSection::SharedWithMe,
            _ => PluginSection::Catalog,
        }
    }

    fn summary(&self) -> Result<PluginSummary, DriverError> {
        let interface = self.plugin.interface.as_ref();
        Ok(PluginSummary {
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
        Installation::new(
            &self.marketplace.name,
            &self.plugin.name,
            self.plugin.local_version.as_deref()?,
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

async fn request<T: DeserializeOwned>(
    connection: &CodexAppServerConnection,
    method: &str,
    params: Value,
) -> Result<T, CodexError> {
    let raw = connection.request(method, &params).await?;
    serde_json::from_str(raw.get()).map_err(|error| CodexError::Transport {
        detail: format!("Codex returned an unreadable answer to {method}."),
        cause: Some(Box::new(error)),
    })
}

async fn catalog(
    connection: &CodexAppServerConnection,
    force: bool,
) -> Result<Listing, CodexError> {
    request(
        connection,
        PLUGIN_LIST_METHOD,
        json!({
            "marketplaceKinds": [
                "local", "vertical", "workspace-directory", "shared-with-me", "created-by-me-remote"
            ],
            "forceRefetch": force,
        }),
    )
    .await
}

async fn selection(
    connection: &CodexAppServerConnection,
    id: &PluginToken,
    index: Option<&catalog::PluginIndex>,
) -> Result<PluginAddress, CodexError> {
    if let Some(address) = index.and_then(|index| index.find(id.as_str())) {
        return Ok(address);
    }
    let installed: Listing = request(connection, PLUGIN_INSTALLED_METHOD, json!({})).await?;
    if let Some(index) = index {
        index.installed(&installed);
    }
    if let Some(selection) = installed
        .selections()
        .find(|entry| entry.plugin.id == id.as_str())
    {
        return Ok(selection.address());
    }
    let listing = catalog(connection, false).await?;
    if let Some(index) = index {
        index.catalog(&listing);
    }
    listing
        .selections()
        .find(|entry| entry.plugin.id == id.as_str())
        .map(|entry| entry.address())
        .ok_or_else(|| CodexError::Driver(plugin_failure("Codex no longer lists this plugin.")))
}

/// The server names Codex associates with a plugin, plus the cache version it selected.
#[derive(Clone, Debug)]
pub(crate) struct InstalledServers {
    /// Full provider id, as used in a thread's plugin switches.
    pub(crate) id: String,
    /// The plugin namespace used by a server binding.
    pub(crate) name: String,
    /// The package this service selected for the plugin.
    pub(crate) installation: Option<Installation>,
    /// Names from the provider's status read and plugin detail.
    pub(crate) servers: BTreeSet<String>,
}

/// Reads the service's own plugin ids and versions. A status lists connected servers while
/// plugin details also list disabled servers that can be switched back on.
pub(crate) async fn installed_servers(
    connection: &CodexAppServerConnection,
    folders: &[&Path],
) -> Result<Vec<InstalledServers>, CodexError> {
    let listing: Listing =
        request(connection, PLUGIN_INSTALLED_METHOD, json!({"cwds":folders})).await?;
    let entries = listing
        .selections()
        .filter(|entry| entry.plugin.installed && entry.plugin.enabled)
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id = BTreeMap::<String, BTreeSet<String>>::new();
    crate::mcp::status_list::list_codex_mcp_server_status_pages(
        connection,
        None,
        None,
        McpServerStatusDetail::ToolsAndAuthOnly,
        |rows| {
            for row in rows.as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (row["pluginId"].as_str(), row["name"].as_str()) {
                    by_id
                        .entry(id.to_owned())
                        .or_default()
                        .insert(name.to_owned());
                }
            }
        },
    )
    .await?;
    let mut result = Vec::new();
    for selection in entries {
        let mut servers = by_id.remove(&selection.plugin.id).unwrap_or_default();
        match selection.address().detail(connection).await {
            Ok(detail) => servers.extend(detail.mcp_servers),
            Err(error) => {
                tracing::warn!(%error,"Codex could not read an installed plugin's server list");
            }
        }
        if !servers.is_empty() {
            result.push(InstalledServers {
                installation: selection.installation(),
                id: selection.plugin.id,
                name: selection.plugin.name,
                servers,
            });
        }
    }
    Ok(result)
}

impl CodexDriver {
    async fn plugin_service(
        &self,
    ) -> Result<(Arc<HeldServiceOnHome>, Arc<catalog::PluginIndex>), CodexError> {
        let held = if let Some(active) = self.plugin_catalog.active() {
            active
        } else {
            let guest = self
                .registry
                .preferred_guest(None)
                .await
                .map_err(CodexError::Driver)?;
            Arc::new(
                self.registry
                    .hold_personal_service(guest.as_ref(), PersonalFolderRead::Config)
                    .await?,
            )
        };
        let index = self.plugin_catalog.hold(Arc::clone(&held));
        Ok((held, index))
    }

    async fn plugin_detail(
        &self,
        id: PluginToken,
    ) -> Result<(Arc<HeldServiceOnHome>, PluginAddress, Detail), CodexError> {
        let (held, index) = self.plugin_service().await?;
        let connection = held.service().connection()?;
        let address = selection(&connection, &id, Some(&index)).await?;
        let detail = address.detail(&connection).await?;
        Ok((held, address, detail))
    }

    async fn change_plugin(
        &self,
        guest: Option<&Arc<GuestHome>>,
        method: &str,
        params: Value,
    ) -> Result<Value, DriverError> {
        Ok(self
            .registry
            .read_on_personal_folder(guest, PersonalFolderRead::Write, |service| async move {
                let connection = service.connection()?;
                request(&connection, method, params).await
            })
            .await?)
    }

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
        vec![home.join("config.toml"), home.join(MARKETPLACES)]
    }

    fn revision(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<Option<u64>, DriverError>> {
        async move { Ok(accounts::revision(&self.plugin_home(guest.as_deref())).await?) }.boxed()
    }

    fn browser_guest(&self) -> BoxFuture<'_, Result<Option<Arc<GuestHome>>, DriverError>> {
        async move {
            if let Some(active) = self.plugin_catalog.active() {
                return Ok(active.service().dependencies().guest.clone());
            }
            self.registry.preferred_guest(None).await
        }
        .boxed()
    }

    fn catalog(&self, force_refetch: bool) -> BoxFuture<'_, Result<PluginListing, DriverError>> {
        async move {
            let (held, index) = self.plugin_service().await?;
            let connection = held.service().connection()?;
            let listing = catalog(&connection, force_refetch).await?;
            index.catalog(&listing);
            listing.into_catalog()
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
            let listing: Listing = {
                let held = self
                    .registry
                    .hold_personal_service(guest, PersonalFolderRead::Config)
                    .await?;
                let connection = held.service().connection()?;
                let listing = request(&connection, PLUGIN_INSTALLED_METHOD, json!({})).await?;
                if browsing {
                    self.plugin_catalog.hold(Arc::new(held)).installed(&listing);
                }
                listing
            };
            tokio::task::spawn_blocking(move || {
                let mut result = InstalledPlugins::default();
                for entry in listing.selections().filter(|entry| entry.plugin.installed) {
                    let mut summary = entry.summary()?;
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

    fn read(&self, id: PluginToken) -> BoxFuture<'_, Result<PluginReadResponse, DriverError>> {
        async move {
            let (held, address, detail) = self.plugin_detail(id).await?;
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
                        &selection.summary()?,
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
            self.registry
                .read_on_personal_folder(
                    guest.as_ref(),
                    PersonalFolderRead::Write,
                    |service| async move {
                        let connection = service.connection()?;
                        let plugin = selection(&connection, &request.id, None).await?;
                        connection
                            .request(PLUGIN_INSTALL_METHOD, &plugin.params())
                            .await?;
                        Ok(())
                    },
                )
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn uninstall(
        &self,
        id: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.change_plugin(
                guest.as_ref(),
                PLUGIN_UNINSTALL_METHOD,
                json!({"pluginId":id}),
            )
            .await?;
            Ok(())
        }
        .boxed()
    }

    fn add_marketplace(
        &self,
        source: String,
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
            let result = self
                .change_plugin(guest.as_ref(), MARKETPLACE_ADD_METHOD, params)
                .await?;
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
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.change_plugin(
                guest.as_ref(),
                MARKETPLACE_REMOVE_METHOD,
                json!({"marketplaceName":name}),
            )
            .await?;
            Ok(())
        }
        .boxed()
    }

    fn options(
        &self,
        _id: PluginToken,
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
            let (held, _, detail) = self.plugin_detail(request.plugin_id).await?;
            let place = held
                .service()
                .dependencies()
                .guest
                .as_ref()
                .map(|guest| Place::Wsl(guest.place.clone()));
            apps::list(
                self,
                place.as_ref(),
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
            let place = guest.as_ref().map(|guest| Place::Wsl(guest.place.clone()));
            let mut first_failure = None;
            for account in &accounts {
                let refresh = async {
                    let folder = guest.as_ref().map_or_else(
                        || account.credential_home.path().to_owned(),
                        |guest| home_path(&guest.host_path(&guest.data), &account.account_id),
                    );
                    if active || accounts::has_plugins(&folder).await? {
                        let account_guest = self
                            .registry
                            .account_guest(place.as_ref(), Some(&account.account_id))
                            .await
                            .map_err(CodexError::Driver)?;
                        self.registry
                            .read_on_account_home(
                                &account.account_id,
                                account_guest.as_ref(),
                                |service| async move { service.refresh_plugins().await },
                            )
                            .await?;
                    }
                    Ok::<_, CodexError>(())
                }
                .await;
                if let Err(error) = refresh {
                    tracing::warn!(%error,"Couldn't refresh Codex plugins for an account");
                    first_failure.get_or_insert(error);
                }
            }
            for service in self.registry.services().into_iter().filter(|service| {
                service.is_serving()
                    && service
                        .dependencies()
                        .guest
                        .as_ref()
                        .map(|guest| &guest.place)
                        == guest.as_ref().map(|guest| &guest.place)
                    && matches!(
                        service.home().kind,
                        crate::service::home::CodexHomeKind::Switching
                    )
            }) {
                if let Err(error) = service.refresh_plugins().await {
                    tracing::warn!(%error,"Couldn't refresh Codex plugins on the current account");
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
