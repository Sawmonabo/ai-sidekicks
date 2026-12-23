//! Claude Code installs into the person's own config folder. Accounts follow its settings,
//! using Claude Code's synchronous install before a session starts.

use std::path::PathBuf;
use std::sync::Arc;

use futures::{FutureExt, future::BoxFuture};
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginInstallRequest, PluginOptionValues,
    PluginOptionsResponse, PluginReadResponse, PluginSection, PluginToken,
};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, PluginInventory, PluginListing, ProviderPlugins, catalog_entry,
    plugin_failure, token,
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
            let commands = Commands::new(&self.sources, None).await?;
            let catalog =
                inventory::read(&commands, self.sources.plugin_folder(), true, None).await?;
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
            let home = self.plugin_home(guest.as_deref());
            let commands = match &guest {
                Some(guest) => Commands::in_distribution(&self.sources, Arc::clone(guest)).await?,
                None => Commands::new(&self.sources, None).await?,
            };
            let mut result = InstalledPlugins::default();
            for row in inventory::read(&commands, home, false, guest).await?.rows {
                result.plugins.push(row.summary);
                result.roots.extend(row.root);
            }
            Ok(result)
        }
        .boxed()
    }

    fn read(&self, id: PluginToken) -> BoxFuture<'_, Result<PluginReadResponse, DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
            let mut row = inventory::read(&commands, self.sources.plugin_folder(), true, None)
                .await?
                .rows
                .into_iter()
                .find(|row| row.summary.id == id)
                .ok_or_else(|| plugin_failure("Claude Code no longer lists this plugin."))?;
            if row.summary.installed && row.summary.has_options && row.summary.load_error.is_none()
            {
                row.details.options = inventory::options(&commands, &id).await?.options;
            }
            Ok(row.details)
        }
        .boxed()
    }

    fn install(
        &self,
        request: PluginInstallRequest,
        _guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
            let catalog =
                inventory::read(&commands, self.sources.plugin_folder(), true, None).await?;
            let selected = catalog
                .rows
                .iter()
                .find(|row| row.summary.id == request.id)
                .ok_or_else(|| plugin_failure("Claude Code no longer lists this plugin."))?;
            let _hold = self.account_legs.own_setup.hold_changes().await;
            if !selected.summary.installed {
                commands
                    .change(&["plugin", "install", argument(&request.id)?, "--json"])
                    .await?;
            }
            if let Some(values) = request.options
                && let Err(error) = commands.configure(&request.id, &values).await
            {
                if !selected.summary.installed {
                    remove(&commands, &request.id).await?;
                }
                return Err(error);
            }
            Ok(())
        }
        .boxed()
    }

    fn uninstall(
        &self,
        id: PluginToken,
        _guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
            remove(&commands, &id).await
        }
        .boxed()
    }

    fn add_marketplace(
        &self,
        source: String,
        _guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<PluginToken, DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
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
        _guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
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
        id: PluginToken,
        values: Option<PluginOptionValues>,
    ) -> BoxFuture<'_, Result<PluginOptionsResponse, DriverError>> {
        async move {
            let commands = Commands::new(&self.sources, None).await?;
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
        _guest: Option<Arc<GuestHome>>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            accounts::follow(self, accounts, configured).await?;
            self.refresh_packs(true).await
        }
        .boxed()
    }
}
