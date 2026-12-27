//! Claude Code installs into the person's own config folder. Accounts follow its settings,
//! using Claude Code's synchronous install before a session starts.

use std::path::PathBuf;
use std::sync::Arc;

use futures::{FutureExt, future::BoxFuture};
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginInstallRequest, PluginOptionValues,
    PluginOptionsResponse, PluginReadResponse, PluginRef, PluginSection, PluginToken,
};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, PluginInventory, PluginListing, ProviderPlugins, catalog_entry,
    plugin_failure, require_revision, token,
};
use sidekicks_provider::wsl::GuestHome;

use self::command::{Commands, argument};
use crate::lifecycle::ClaudeDriver;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;

pub(crate) mod accounts;
pub(crate) mod command;
pub(crate) mod inventory;

async fn remove(commands: &Commands<'_>, id: &PluginToken) -> Result<(), DriverError> {
    commands
        .change(&["plugin", "uninstall", argument(id)?, "--json"])
        .await?;
    Ok(())
}

impl ClaudeDriver {
    fn plugin_home(&self, guest: Option<&GuestHome>) -> PathBuf {
        guest.map_or_else(
            || self.sources.plugin_folder(),
            |guest| guest.host_path(&command::guest_plugin_folder(guest)),
        )
    }
}

impl ProviderPlugins for ClaudeDriver {
    fn browser_guest(&self) -> BoxFuture<'_, Result<Option<Arc<GuestHome>>, DriverError>> {
        self.sources.passive_guest(None).boxed()
    }

    fn watch_login(&self) -> Option<sidekicks_platforms::LoginEnvironment> {
        Some(self.sources.base_environment.clone())
    }

    fn watch_paths(&self, guest: Option<&GuestHome>) -> Vec<PathBuf> {
        let home = self.plugin_home(guest);
        vec![
            home.join(CLAUDE_USER_SETTINGS_FILE),
            home.join("plugins/known_marketplaces.json"),
            home.join("plugins/installed_plugins.json"),
        ]
    }

    fn revision(
        &self,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<Option<u64>, DriverError>> {
        async move { accounts::revision(&self.plugin_home(guest.as_deref())).await }.boxed()
    }

    fn catalog(&self, _force_refetch: bool) -> BoxFuture<'_, Result<PluginListing, DriverError>> {
        async move {
            let guest = self.browser_guest().await?;
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let catalog = inventory::read(&commands, true, guest).await?;
            let plugins = catalog
                .rows
                .into_iter()
                .map(|row| {
                    catalog_entry(
                        row.summary,
                        PluginSection::Catalog,
                        Some(&row.details.items),
                    )
                })
                .collect();
            Ok(PluginListing {
                target: catalog.target,
                warning: None,
                plugins,
                marketplaces: catalog.marketplaces,
            })
        }
        .boxed()
    }

    fn installed(
        &self,
        inventory: PluginInventory,
    ) -> BoxFuture<'_, Result<InstalledPlugins, DriverError>> {
        async move {
            let guest = inventory.guest().cloned();
            // Installation watches must stay on their own disk, unlike an unplaced browser read.
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let inventory = inventory::read(&commands, false, guest).await?;
            let mut result = InstalledPlugins {
                target: inventory.target,
                plugins: Vec::new(),
                roots: Vec::new(),
            };
            for row in inventory.rows {
                result.plugins.push(row.summary);
                result.roots.extend(row.root);
            }
            Ok(result)
        }
        .boxed()
    }

    fn read(&self, plugin: PluginRef) -> BoxFuture<'_, Result<PluginReadResponse, DriverError>> {
        async move {
            let guest = self.browser_guest().await?;
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let catalog = match inventory::read(&commands, true, guest.clone()).await {
                Ok(listing) if listing.rows.iter().any(|row| row.summary.id == plugin.id) => {
                    listing
                }
                Ok(_) => inventory::read(&commands, false, guest).await?,
                Err(error) => {
                    let installed = inventory::read(&commands, false, guest).await?;
                    if !installed.rows.iter().any(|row| row.summary.id == plugin.id) {
                        return Err(error);
                    }
                    installed
                }
            };
            let mut row = catalog.selected(&plugin.id, &plugin.revision)?;
            if row.summary.installed && row.summary.has_options && row.summary.load_error.is_none()
            {
                row.details.options = inventory::options(&commands, &plugin.id).await?.options;
            }
            Ok(row.details)
        }
        .boxed()
    }

    fn install(
        &self,
        request: PluginInstallRequest,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let catalog = inventory::read(&commands, true, guest).await?;
            let terminal = catalog.target.terminal.clone();
            let selected = catalog.selected(&request.id, &request.revision)?;
            if selected.summary.installed {
                return Err(plugin_failure(
                    "Claude Code already has this plugin. Refresh the catalog.",
                ));
            }
            let _hold = self.account_legs.own_setup.hold_changes().await;
            require_revision(&terminal, &commands.target().await?.terminal)?;
            commands
                .change(&["plugin", "install", argument(&request.id)?, "--json"])
                .await?;
            if let Some(values) = request.options
                && let Err(error) = commands.configure(&request.id, &values).await
            {
                remove(&commands, &request.id).await?;
                return Err(error);
            }
            Ok(())
        }
        .boxed()
    }

    fn uninstall(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            inventory::read(&commands, false, guest)
                .await?
                .selected(&plugin.id, &plugin.revision)?;
            remove(&commands, &plugin.id).await
        }
        .boxed()
    }

    fn add_marketplace(
        &self,
        source: String,
        terminal: PluginToken,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<PluginToken, DriverError>> {
        async move {
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            require_revision(&terminal, &commands.target().await?.terminal)?;
            let name = commands
                .change(&["plugin", "marketplace", "add", &source, "--json"])
                .await?
                .ok_or_else(|| plugin_failure("Claude Code didn't return the marketplace name."))?;
            token(&name)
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
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let listing = inventory::read(&commands, true, guest).await?;
            let current = listing
                .marketplaces
                .iter()
                .find(|market| market.name == name && market.removable)
                .ok_or_else(|| {
                    plugin_failure("Claude Code no longer lists this marketplace for removal.")
                })?;
            require_revision(&revision, &current.revision)?;
            commands
                .change(&[
                    "plugin",
                    "marketplace",
                    "remove",
                    argument(&name)?,
                    "--json",
                ])
                .await?;
            Ok(())
        }
        .boxed()
    }

    fn options(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
        values: Option<PluginOptionValues>,
    ) -> BoxFuture<'_, Result<PluginOptionsResponse, DriverError>> {
        async move {
            let commands = Commands::browser(&self.sources, guest.as_ref()).await?;
            let id = plugin.id;
            inventory::read(&commands, false, guest)
                .await?
                .selected(&id, &plugin.revision)?;
            if let Some(values) = values {
                commands.configure(&id, &values).await?;
            }
            inventory::options(&commands, &id).await
        }
        .boxed()
    }

    fn apps(
        &self,
        _request: PluginAppListRequest,
        _accounts: Vec<RegisteredAccount>,
    ) -> BoxFuture<'_, Result<PluginAppListResponse, DriverError>> {
        async { Ok(PluginAppListResponse { apps: Vec::new() }) }.boxed()
    }

    fn refresh(
        &self,
        accounts: Vec<RegisteredAccount>,
        configured: Option<(PluginToken, PluginOptionValues)>,
        guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            accounts::follow(self, accounts, guest.as_deref(), configured).await?;
            self.refresh_packs(true).await
        }
        .boxed()
    }
}
