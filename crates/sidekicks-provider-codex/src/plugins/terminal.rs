//! Hold the exact personal service for a listing or a reviewed change. An account
//! change matters only for plugins Codex keeps with the terminal sign-in.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::plugin::{PluginRef, PluginToken};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{
    PluginTarget, ProviderPlugins, plugin_failure, plugin_revision, require_revision,
};
use sidekicks_provider::wsl::GuestHome;

use super::{Detail, Listing, PluginAddress, Selection, accounts, catalog, request};
use crate::app_server_protocol::{
    PLUGIN_INSTALL_METHOD, PLUGIN_INSTALLED_METHOD, PLUGIN_UNINSTALL_METHOD,
};
use crate::auth_status::plugin_account;
use crate::lifecycle::CodexDriver;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::service::registry::personal_folder::read::{PersonalFolder, PersonalFolderRead};
use crate::transport::connection::CodexAppServerConnection;

pub(super) struct Terminal<'driver> {
    driver: &'driver CodexDriver,
    revision: Option<u64>,
    pub(super) held: Arc<HeldServiceOnHome>,
    pub(super) connection: Arc<CodexAppServerConnection>,
    pub(super) target: PluginTarget,
    folder: PersonalFolder,
    purpose: PersonalFolderRead,
}

impl<'driver> Terminal<'driver> {
    pub(super) async fn open(
        driver: &'driver CodexDriver,
        guest: Option<Arc<GuestHome>>,
        purpose: PersonalFolderRead,
        read_account: bool,
    ) -> Result<Self, DriverError> {
        let registry = &driver.registry;
        let mut folder = registry.select_personal_folder(guest.as_ref()).await?;
        let selection = folder.selection(registry, guest.as_deref()).await?;
        let revision = driver.revision(guest.clone()).await?;
        let terminal = plugin_revision((
            &selection,
            guest
                .as_ref()
                .map(|home| (&home.place, &home.user_home, &home.data)),
            revision,
        ))?;
        let held = Arc::new(
            registry
                .hold_selected_personal_service(guest.as_ref(), purpose, &folder)
                .await?,
        );
        let connection = held.service().connection()?;
        let account = if read_account {
            match plugin_account(&connection).await {
                Ok(identity) => identity,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "Could not identify the signed-in account for Codex plugins"
                    );
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            driver,
            revision,
            held,
            connection,
            target: PluginTarget { terminal, account },
            folder,
            purpose,
        })
    }

    pub(super) async fn verify(&mut self) -> Result<(), DriverError> {
        self.folder
            .verify(self.held.service(), self.purpose)
            .await?;
        if !Arc::ptr_eq(&self.connection, &self.held.service().connection()?) {
            return Err(plugin_failure(
                "Codex restarted. Refresh the catalog and try again.",
            ));
        }
        Ok(())
    }

    pub(super) async fn installed(&self) -> Result<Listing, DriverError> {
        Ok(request(&*self.connection, PLUGIN_INSTALLED_METHOD, json!({})).await?)
    }

    pub(super) async fn change(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, DriverError> {
        let guest = self.held.service().dependencies().guest.clone();
        if self.revision != self.driver.revision(guest).await? {
            return Err(plugin_failure(
                "The plugin settings changed. Refresh the catalog and try again.",
            ));
        }
        self.verify().await?;
        Ok(request(&*self.connection, method, params).await?)
    }
}

impl CodexDriver {
    /// Reuse the native index while the exact personal service remains live. After expiry
    /// recover the installed address first, including plugins absent from the catalog.
    pub(super) async fn plugin_detail(
        &self,
        id: &PluginToken,
        reviewed: &PluginToken,
    ) -> Result<(Arc<HeldServiceOnHome>, PluginAddress, Detail, PluginTarget), DriverError> {
        let active = self.plugin_catalog.active().and_then(|held| {
            let index = self.plugin_catalog.hold(Arc::clone(&held));
            let (address, target) = index.find(id.as_str())?;
            Some((held, address, target))
        });
        let (held, address, target) = if let Some(selection) = active {
            selection
        } else {
            let mut terminal = Terminal::open(
                self,
                self.browser_guest().await?,
                PersonalFolderRead::Config,
                true,
            )
            .await?;
            let index = self.plugin_catalog.hold(Arc::clone(&terminal.held));
            index.installed(&terminal.installed().await?, &terminal.target);
            if index.find(id.as_str()).is_none() {
                index.catalog(
                    &catalog(&terminal.connection, false).await?,
                    &terminal.target,
                );
            }
            terminal.verify().await?;
            let (address, target) = index
                .find(id.as_str())
                .ok_or_else(|| plugin_failure("Codex no longer lists this plugin."))?;
            (terminal.held, address, target)
        };
        let connection = held.service().connection()?;
        let detail = address.detail(&connection).await?;
        let selection = Selection {
            marketplace: Arc::clone(&address.marketplace),
            plugin: detail.summary.clone(),
        };
        require_revision(reviewed, &selection.revision(&target)?)?;
        Ok((held, address, detail, target))
    }

    pub(super) async fn change_installation(
        &self,
        plugin: PluginRef,
        guest: Option<Arc<GuestHome>>,
        install: bool,
    ) -> Result<(), DriverError> {
        let mut terminal = Terminal::open(self, guest, PersonalFolderRead::Write, false).await?;
        let installed = terminal.installed().await?;
        let mut present = installed
            .selections()
            .filter(|entry| entry.plugin.installed && entry.plugin.id == plugin.id.as_str());
        let current = present.next();
        if present.next().is_some() {
            return Err(plugin_failure(
                "Codex listed more than one installation for this plugin.",
            ));
        }
        let selected = if install {
            if current.is_some() {
                return Err(plugin_failure(
                    "Codex already has this plugin. Refresh the catalog.",
                ));
            }
            let latest = catalog(&terminal.connection, false).await?;
            latest
                .selections()
                .find(|entry| entry.plugin.id == plugin.id.as_str() && !entry.plugin.installed)
        } else {
            current
        }
        .ok_or_else(|| plugin_failure("Codex no longer lists this plugin. Refresh the catalog."))?;
        if accounts::private_marketplace(&selected.marketplace.name) {
            let account = plugin_account(&terminal.connection).await?;
            if account.is_none() {
                return Err(plugin_failure(
                    "Codex couldn't confirm the signed-in account. Refresh the catalog.",
                ));
            }
            terminal.target.account = account;
        }
        require_revision(&plugin.revision, &selected.revision(&terminal.target)?)?;
        if install {
            terminal
                .change(PLUGIN_INSTALL_METHOD, selected.address().params()?)
                .await?;
        } else {
            terminal
                .change(PLUGIN_UNINSTALL_METHOD, json!({"pluginId":plugin.id}))
                .await?;
        }
        Ok(())
    }
}
