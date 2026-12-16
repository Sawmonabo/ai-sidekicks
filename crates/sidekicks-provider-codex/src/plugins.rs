//! Browse and change plugins on the terminal service. Only Codex chooses a plugin's source,
//! version and availability. The plugin browser never accepts an installation path from a row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use futures::{FutureExt, StreamExt, TryStreamExt, future::BoxFuture, stream};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginCarriedItems, PluginCatalogListResponse,
    PluginInstallRequest, PluginMarketplace, PluginOptionValues, PluginOptionsResponse,
    PluginReadResponse, PluginSection, PluginSource, PluginSummary, PluginToken,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::inventory::{
    child, empty_items, hook, item, metadata, read_files,
};
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, ProviderPlugins, catalog_entry, plugin_failure, plugin_source, token,
};
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_provider::wsl::GuestHome;
use std::sync::Arc;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    MARKETPLACE_ADD_METHOD, MARKETPLACE_REMOVE_METHOD, McpServerStatusDetail,
    PLUGIN_INSTALL_METHOD, PLUGIN_INSTALLED_METHOD, PLUGIN_LIST_METHOD, PLUGIN_READ_METHOD,
    PLUGIN_UNINSTALL_METHOD,
};
use crate::lifecycle::CodexDriver;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::{CodexError, read_codex_failure_words};
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod accounts;
mod apps;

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
    interface: Option<Value>,
    installed: bool,
    enabled: bool,
    local_version: Option<String>,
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

struct Selection {
    marketplace: String,
    path: Option<PathBuf>,
    plugin: Summary,
}

impl Listing {
    fn selections(self) -> impl Iterator<Item = Selection> {
        self.marketplaces
            .into_iter()
            .filter(|market| !market.name.starts_with(MARKETPLACE_PREFIX))
            .flat_map(|market| {
                market.plugins.into_iter().map(move |plugin| Selection {
                    marketplace: market.name.clone(),
                    path: market.path.clone(),
                    plugin,
                })
            })
    }
}

impl Selection {
    fn params(&self) -> Value {
        if let Some(path) = &self.path {
            json!({"marketplacePath":path, "pluginName":self.plugin.name})
        } else {
            json!({"remoteMarketplaceName":self.marketplace, "pluginName":self.plugin.name})
        }
    }

    fn section(&self) -> PluginSection {
        match self.marketplace.as_str() {
            "workspace-directory" => PluginSection::Workspace,
            name if name.starts_with("workspace-shared-with-me") => PluginSection::SharedWithMe,
            _ => PluginSection::Catalog,
        }
    }

    fn summary(&self) -> Result<PluginSummary, DriverError> {
        let interface = self.plugin.interface.as_ref().unwrap_or(&Value::Null);
        Ok(PluginSummary {
            id: token(&self.plugin.id)?,
            provider: DESCRIPTOR.provider_id(),
            name: token(&self.plugin.name)?,
            display_name: interface["displayName"]
                .as_str()
                .and_then(|name| NonEmptyText::new(name.to_owned()))
                .or_else(|| NonEmptyText::new(self.plugin.name.clone()))
                .ok_or_else(|| plugin_failure("Codex returned a plugin with no name."))?,
            marketplace: token(&self.marketplace)?,
            description: interface["shortDescription"]
                .as_str()
                .or_else(|| interface["longDescription"].as_str())
                .unwrap_or_default()
                .to_owned(),
            installed: self.plugin.installed,
            has_options: false,
            load_error: None,
        })
    }

    fn source(&self, home: &Path) -> Result<PluginSource, DriverError> {
        let record = child(&home.join(MARKETPLACES), &self.marketplace)
            .map_or_default(|folder| metadata(&folder, INSTALL_RECORD));
        let (repository, commit) = if self.plugin.source["type"] == "git" {
            (&self.plugin.source["url"], &self.plugin.source["sha"])
        } else {
            (&record["source"], &record["revision"])
        };
        plugin_source(&self.marketplace, repository.as_str(), commit.as_str())
    }

    fn installed_folder(&self, home: &Path) -> Option<PathBuf> {
        let marketplace = child(&home.join("plugins/cache"), &self.marketplace)?;
        let plugin = child(&marketplace, &self.plugin.name)?;
        child(&plugin, self.plugin.local_version.as_deref()?)
    }

    async fn detail(&self, connection: &CodexAppServerConnection) -> Result<Detail, CodexError> {
        let reading: Reading = request(connection, PLUGIN_READ_METHOD, self.params()).await?;
        Ok(reading.plugin)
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
    request(connection, PLUGIN_LIST_METHOD, json!({
        "marketplaceKinds":["local","vertical","workspace-directory","shared-with-me","created-by-me-remote"],
        "forceRefetch":force,
    })).await
}

async fn selection(
    connection: &CodexAppServerConnection,
    id: &PluginToken,
) -> Result<Selection, CodexError> {
    let installed: Listing = request(connection, PLUGIN_INSTALLED_METHOD, json!({})).await?;
    if let Some(selection) = installed
        .selections()
        .find(|entry| entry.plugin.id == id.as_str())
    {
        return Ok(selection);
    }
    catalog(connection, false)
        .await?
        .selections()
        .find(|entry| entry.plugin.id == id.as_str())
        .ok_or_else(|| CodexError::Driver(plugin_failure("Codex no longer lists this plugin.")))
}

/// The server names Codex associates with a plugin, plus the cache version it selected.
#[derive(Clone, Debug)]
pub(crate) struct InstalledServers {
    /// Full provider id, as used in a thread's plugin switches.
    pub(crate) id: String,
    /// The plugin namespace used by a server binding.
    pub(crate) name: String,
    /// Relative to the Codex service's own home.
    pub(crate) cache: Option<PathBuf>,
    /// Names from the provider's status read and plugin detail.
    pub(crate) servers: BTreeSet<String>,
}

/// Reads the service's own plugin ids and versions. A status lists connected servers while
/// plugin details also list disabled servers that can be switched back on.
pub(crate) async fn installed_servers(
    connection: &CodexAppServerConnection,
) -> Result<Vec<InstalledServers>, CodexError> {
    let listing: Listing = request(connection, PLUGIN_INSTALLED_METHOD, json!({})).await?;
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
        let version = selection.plugin.local_version.as_deref();
        let mut servers = by_id.remove(&selection.plugin.id).unwrap_or_default();
        match selection.detail(connection).await {
            Ok(detail) => servers.extend(detail.mcp_servers),
            Err(error) => {
                tracing::warn!(%error,"Codex could not read an installed plugin's server list");
            }
        }
        if !servers.is_empty() {
            let cache = version.map(|version| {
                Path::new("plugins/cache")
                    .join(&selection.marketplace)
                    .join(&selection.plugin.name)
                    .join(version)
            });
            result.push(InstalledServers {
                id: selection.plugin.id,
                name: selection.plugin.name,
                cache,
                servers,
            });
        }
    }
    Ok(result)
}

impl CodexDriver {
    async fn plugin_detail(&self, id: PluginToken) -> Result<(Selection, Detail), CodexError> {
        self.registry
            .read_on_personal_folder(PersonalFolderRead::Config, |service| async move {
                let connection = service.connection()?;
                let selection = selection(&connection, &id).await?;
                let detail = selection.detail(&connection).await?;
                Ok((selection, detail))
            })
            .await
    }

    async fn change_plugin(&self, method: &str, params: Value) -> Result<Value, DriverError> {
        Ok(self
            .registry
            .read_on_personal_folder(PersonalFolderRead::Write, |service| async move {
                let connection = service.connection()?;
                request(&connection, method, params).await
            })
            .await?)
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
        vec![home.join("config.toml"), home.join(MARKETPLACES)]
    }

    fn revision(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<Option<u64>, DriverError>> {
        async move { Ok(accounts::revision(&self.plugin_home(guest.as_deref())).await?) }.boxed()
    }

    fn catalog(&self) -> BoxFuture<'_, Result<PluginCatalogListResponse, DriverError>> {
        async move {
            Ok(self
                .registry
                .read_on_personal_folder(PersonalFolderRead::Config, |service| async move {
                    let connection = service.connection()?;
                    let listing = catalog(&connection, true).await?;
                    let marketplaces = listing
                        .marketplaces
                        .iter()
                        .filter(|market| !market.name.starts_with(MARKETPLACE_PREFIX))
                        .map(|market| {
                            Ok(PluginMarketplace {
                                name: token(&market.name)?,
                                removable: market.path.is_some() && market.name != "openai-curated",
                            })
                        })
                        .collect::<Result<_, DriverError>>()
                        .map_err(CodexError::Driver)?;
                    let plugins = stream::iter(listing.selections())
                        .map(|selection| {
                            let connection = connection.clone();
                            async move {
                                let mut summary =
                                    selection.summary().map_err(CodexError::Driver)?;
                                let items = match selection.detail(&connection).await {
                                    Ok(detail) => detail.items(),
                                    Err(error) => {
                                        summary.load_error = NonEmptyText::new(
                                            read_codex_failure_words(&error).map_or_else(
                                                || "Codex couldn't read this plugin.".to_owned(),
                                                sidekicks_contracts::wire::text::FreeFormText::into_string,
                                            ),
                                        );
                                        empty_items()
                                    }
                                };
                                Ok::<_, CodexError>(catalog_entry(
                                    summary,
                                    selection.section(),
                                    &items,
                                ))
                            }
                        })
                        .buffered(4)
                        .try_collect()
                        .await?;
                    Ok(PluginCatalogListResponse {
                        plugins,
                        marketplaces,
                        next_cursor: None,
                    })
                })
                .await?)
        }
        .boxed()
    }

    fn installed(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<InstalledPlugins, DriverError>> {
        async move {
            let home = self.plugin_home(guest.as_deref());
            let read = |service: Arc<crate::service::supervisor::CodexService>| async move {
                let connection = service.connection()?;
                request(&connection, PLUGIN_INSTALLED_METHOD, json!({})).await
            };
            let listing: Listing = match &guest {
                Some(guest) => {
                    self.registry
                        .read_in_distribution(guest, None, read)
                        .await?
                }
                None => {
                    self.registry
                        .read_on_personal_folder(PersonalFolderRead::Config, read)
                        .await?
                }
            };
            tokio::task::spawn_blocking(move || {
                let mut result = InstalledPlugins::default();
                for entry in listing.selections().filter(|entry| entry.plugin.installed) {
                    let mut summary = entry.summary()?;
                    if entry.plugin.enabled {
                        if let Some(folder) = entry
                            .installed_folder(&home)
                            .filter(|folder| folder.is_dir())
                        {
                            let manifest = metadata(&folder, ".codex-plugin/plugin.json");
                            result.roots.push(read_files(
                                &summary,
                                &folder,
                                &manifest,
                                &mut empty_items(),
                            ));
                        } else {
                            summary.load_error = NonEmptyText::new(
                                "Codex couldn't find this plugin's files.".to_owned(),
                            );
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
            let home = self.registry.personal_home();
            let (mut selection, detail) = self.plugin_detail(id).await?;
            tokio::task::spawn_blocking(move || {
                let mut items = detail.items();
                selection.plugin = detail.summary;
                if let Some(folder) = selection.installed_folder(&home) {
                    let manifest = metadata(&folder, ".codex-plugin/plugin.json");
                    let mut files = empty_items();
                    read_files(&selection.summary()?, &folder, &manifest, &mut files);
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

    fn install(&self, request: PluginInstallRequest) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.registry
                .read_on_personal_folder(PersonalFolderRead::Write, |service| async move {
                    let connection = service.connection()?;
                    let plugin = selection(&connection, &request.id).await?;
                    connection
                        .request(PLUGIN_INSTALL_METHOD, &plugin.params())
                        .await?;
                    Ok(())
                })
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn uninstall(&self, id: PluginToken) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.change_plugin(PLUGIN_UNINSTALL_METHOD, json!({"pluginId":id}))
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn add_marketplace(&self, source: String) -> BoxFuture<'_, Result<PluginToken, DriverError>> {
        async move {
            let (repository, reference) = source
                .split_once('#')
                .map_or((source.as_str(), None), |(base, reference)| {
                    (base, Some(reference))
                });
            let params = if Path::new(&source).is_absolute() {
                json!({"source":source})
            } else {
                json!({"source":repository,"refName":reference})
            };
            let result = self.change_plugin(MARKETPLACE_ADD_METHOD, params).await?;
            token(
                result["marketplaceName"]
                    .as_str()
                    .ok_or_else(|| plugin_failure("Codex didn't return the marketplace name."))?,
            )
        }
        .boxed()
    }

    fn remove_marketplace(&self, name: PluginToken) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            self.change_plugin(MARKETPLACE_REMOVE_METHOD, json!({"marketplaceName":name}))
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
            let (_, detail) = self.plugin_detail(request.plugin_id).await?;
            apps::list(self, detail.apps, accounts, request.force_refetch).await
        }
        .boxed()
    }

    fn refresh(
        &self,
        accounts: Vec<RegisteredAccount>,
        _configured: Option<(PluginToken, PluginOptionValues)>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let active = accounts::has_plugins(&self.registry.personal_home()).await?;
            let mut first_failure = None;
            for account in &accounts {
                let refresh = async {
                    if active || accounts::has_plugins(account.credential_home.path()).await? {
                        self.registry
                            .read_on_account_home(&account.account_id, |service| async move {
                                service.refresh_plugins().await
                            })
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
