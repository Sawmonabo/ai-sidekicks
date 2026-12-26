//! The installation the terminal and the app share. A provider serializes changes with reads
//! of its installation, so a half-configured plugin never enters either library.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plugin::{
    PluginAppListRequest, PluginAppListResponse, PluginInstallRequest, PluginInstallResponse,
    PluginInstalledListRequest, PluginInstalledListResponse, PluginMarketplaceAddRequest,
    PluginMarketplaceAddResponse, PluginMarketplaceRemoveRequest, PluginMarketplaceRemoveResponse,
    PluginOptionValues, PluginOptionsResponse, PluginOptionsUpdateRequest, PluginReadResponse,
    PluginRef, PluginSummary, PluginToken, PluginUninstallResponse,
};
use sidekicks_contracts::provider::account::record::{
    ProviderAccount, ProviderAccountNotification as Notification, ProviderSignInOutcome,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::True;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::account::registry::publication::AccountUpdate;
use sidekicks_provider::driver::contract::ProviderDriver;
pub use sidekicks_provider::driver::plugin::PluginRoot;
use sidekicks_provider::driver::plugin::{
    PluginInventory, ProviderPlugins, marketplace_source, plugin_failure,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::keyed_lock::KeyedLock;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::definition::watch::{RegistryFileWatch, RegistryNotice, RegistryRoot};

mod catalog;
pub(crate) mod distribution;

/// The daemon's provider catalog and the installed files published to saved agents and skills.
pub struct PluginLibrary {
    providers: Arc<ProviderRegistry>,
    accounts: Arc<ProviderAccountRegistry>,
    roots: watch::Sender<Arc<Vec<PluginRoot>>>,
    operations: Arc<KeyedLock<ProviderId>>,
    pages: Mutex<HashMap<ProviderId, catalog::Catalog>>,
    revisions: Mutex<HashMap<ProviderId, u64>>,
}

fn plugins(driver: &Arc<dyn ProviderDriver>) -> Result<&dyn ProviderPlugins, HandlerError> {
    driver.plugins().ok_or_else(|| {
        DomainError::new(
            "This provider does not offer plugins.",
            RefusalCode::ProviderCapabilityUnsupported,
        )
        .into()
    })
}

impl PluginLibrary {
    /// Starts file-based refreshes. Browsing is the only operation that fetches a catalog.
    pub async fn start(
        providers: Arc<ProviderRegistry>,
        accounts: Arc<ProviderAccountRegistry>,
        account_updates: broadcast::Receiver<AccountUpdate>,
        stop: CancellationToken,
    ) -> Result<Arc<Self>, HandlerError> {
        let library = Arc::new(Self {
            providers,
            accounts,
            operations: Arc::default(),
            roots: watch::channel(Arc::new(Vec::new())).0,
            pages: Mutex::default(),
            revisions: Mutex::default(),
        });
        for (id, driver) in library.providers.drivers() {
            let Some(provider) = driver.plugins() else {
                continue;
            };
            let watch = |paths: &[PathBuf]| {
                RegistryFileWatch::route_roots(
                    paths
                        .iter()
                        .map(|path| RegistryRoot {
                            path: path.clone(),
                            is_created_when_missing: false,
                        })
                        .collect(),
                    true,
                )
            };
            let mut login = provider.watch_login();
            let mut paths = provider.watch_paths(None);
            let mut routing = watch(&paths)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            let driver = Arc::downgrade(driver);
            let mut notices = account_updates.resubscribe();
            let mut known: HashMap<_, _> = library
                .accounts
                .list(Some(id.clone()))
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
                .into_iter()
                .map(|account| (account.account_id, account.credential_generation))
                .collect();
            let library = Arc::downgrade(&library);
            let id = id.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                stop.run_until_cancelled(async move {
                    let mut force = false;
                    loop {
                        {
                            let Some(library) = library.upgrade() else {
                                break;
                            };
                            if let Err(error) = library.refresh(&id, force).await {
                                tracing::warn!(
                                    %error,
                                    provider = id.as_str(),
                                    "Cannot refresh installed plugins"
                                );
                            }
                        }
                        force = loop {
                            tokio::select! {
                                changed = async {
                                    match &mut login {
                                        Some(login) => login.changed().await,
                                        None => std::future::pending().await,
                                    }
                                } => {
                                    if !changed {
                                        login = None;
                                        continue;
                                    }
                                    let Some(driver) = driver.upgrade() else { return };
                                    let Some(provider) = driver.plugins() else { return };
                                    let next = provider.watch_paths(None);
                                    if next == paths {
                                        continue;
                                    }
                                    // Arm before reading the new home. Its files may
                                    // have the same revisions at different locations.
                                    match watch(&next).await {
                                        Ok(replacement) => {
                                            routing = replacement;
                                            paths = next;
                                        }
                                        Err(error) => tracing::error!(
                                            error = &error as &dyn std::error::Error,
                                            "Cannot watch the new plugin installation"
                                        ),
                                    }
                                    break true;
                                }
                                notice = routing.1.recv() => match notice {
                                    None => return,
                                    Some(RegistryNotice::Failed(error)) => {
                                        tracing::error!(
                                            %error, "The plugin installation watch stopped"
                                        );
                                        return;
                                    }
                                    Some(RegistryNotice::Changed(_)
                                        | RegistryNotice::Incomplete) => break false,
                                },
                                row = notices.recv() => match row
                                    .map(AccountUpdate::into_notification)
                                {
                                    Ok(Some(Notification::AccountChanged { account })) => {
                                        let (provider,account,generation) = match account {
                                            ProviderAccount::Observed(entry) => (
                                                entry.provider,
                                                entry.account_id,
                                                entry.credential_generation,
                                            ),
                                            ProviderAccount::Undecided(entry) => (
                                                entry.provider,
                                                entry.account_id,
                                                entry.credential_generation,
                                            ),
                                        };
                                        if provider == id
                                            && known.insert(account, generation) != Some(generation)
                                        {
                                            break true;
                                        }
                                    }
                                    Ok(Some(Notification::AccountRemoved { account_id })) => {
                                        known.remove(&account_id);
                                    }
                                    Ok(Some(Notification::SignInCompleted {
                                        account_id,outcome:ProviderSignInOutcome::Succeeded,..
                                    })) if known.contains_key(&account_id) => break true,
                                    Ok(Some(_)) => {}
                                    Ok(None) | Err(RecvError::Lagged(_)) => break true,
                                    Err(RecvError::Closed) => return,
                                }
                            }
                        };
                    }
                })
                .await;
            });
        }
        Ok(library)
    }

    /// The latest complete set of readable installation paths.
    pub fn roots(&self) -> Arc<Vec<PluginRoot>> {
        Arc::clone(&self.roots.borrow())
    }

    /// Changes replace the previous set, so a slow reader only needs the latest one.
    pub fn watch(&self) -> watch::Receiver<Arc<Vec<PluginRoot>>> {
        self.roots.subscribe()
    }

    async fn refresh(&self, id: &ProviderId, force: bool) -> Result<(), HandlerError> {
        let _hold = self.operations.acquire(id.clone()).await;
        let driver = self.providers.lookup(id)?;
        let provider = plugins(&driver)?;
        let reading = provider.revision(None).await;
        let previous = self.revisions.lock().await.get(id).copied();
        if let Ok(revision) = &reading
            && ((force && revision.is_some()) || *revision != previous)
        {
            self.publish(id, provider, PluginInventory::Watched(None), true, None)
                .await?;
        } else if let Some(refresh) = provider.watched_settings(None) {
            // A missing or malformed file can change restrictions even when
            // it cannot establish a new plugin selection.
            refresh.await;
        }
        reading.map(|_| ()).map_err(Into::into)
    }

    async fn publish(
        &self,
        id: &ProviderId,
        driver: &dyn ProviderPlugins,
        inventory: PluginInventory,
        changed: bool,
        configured: Option<(PluginToken, PluginOptionValues)>,
    ) -> Result<Vec<PluginSummary>, HandlerError> {
        if changed {
            self.pages.lock().await.remove(id);
        }
        let native = inventory.guest().is_none();
        let revision = if changed && native {
            driver.revision(None).await?
        } else {
            None
        };
        let delivery = if changed {
            let accounts = self
                .accounts
                .list(Some(id.clone()))
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            driver
                .refresh(accounts, configured, inventory.guest().cloned())
                .await
        } else {
            Ok(())
        };
        let installed = driver.installed(inventory).await?;
        if !native {
            // Each distribution's file watcher publishes its own paths to the libraries.
            delivery?;
            return Ok(installed.plugins);
        }
        self.roots.send_if_modified(|current| {
            if !changed
                && current
                    .iter()
                    .filter(|root| &root.provider == id)
                    .eq(&installed.roots)
            {
                return false;
            }
            let roots = Arc::make_mut(current);
            roots.retain(|root| &root.provider != id);
            roots.extend(installed.roots);
            true
        });
        delivery?;
        if changed {
            let mut revisions = self.revisions.lock().await;
            if let Some(current) = revision {
                revisions.insert(id.clone(), current);
            } else {
                revisions.remove(id);
            }
        }
        Ok(installed.plugins)
    }

    /// One plugin's source and inventory, including its option schema before installation.
    pub async fn read(&self, request: PluginRef) -> Result<PluginReadResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let _hold = self.operations.acquire(request.provider).await;
        Ok(plugins(&driver)?.read(request.id).await?)
    }

    /// Reads the provider's installed state, including changes made in a terminal.
    pub async fn installed(
        &self,
        request: PluginInstalledListRequest,
    ) -> Result<PluginInstalledListResponse, HandlerError> {
        let mut rows = Vec::new();
        let ids = request.provider.map_or_else(
            || {
                self.providers
                    .drivers()
                    .filter(|(_, driver)| driver.plugins().is_some())
                    .map(|(id, _)| id.clone())
                    .collect()
            },
            |id| vec![id],
        );
        for id in ids {
            let driver = self.providers.lookup(&id)?;
            let _hold = self.operations.acquire(id.clone()).await;
            let provider = plugins(&driver)?;
            let inventory = PluginInventory::Browser(provider.browser_guest().await?);
            rows.extend(self.publish(&id, provider, inventory, false, None).await?);
        }
        Ok(PluginInstalledListResponse { plugins: rows })
    }

    /// Configures and publishes an installation under the same hold, then returns the actual row.
    pub async fn install(
        &self,
        request: PluginInstallRequest,
    ) -> Result<PluginInstallResponse, HandlerError> {
        let id = request.provider.clone();
        let selected = request.id.clone();
        let driver = self.providers.lookup(&id)?;
        let provider = plugins(&driver)?;
        let _hold = self.operations.acquire(id.clone()).await;
        let configured = request
            .options
            .clone()
            .map(|options| (selected.clone(), options));
        let guest = provider.browser_guest().await?;
        provider.install(request, guest.clone()).await?;
        let plugin = self
            .publish(
                &id,
                provider,
                PluginInventory::Browser(guest),
                true,
                configured,
            )
            .await?
            .into_iter()
            .find(|plugin| plugin.id == selected)
            .ok_or_else(|| plugin_failure("The provider did not list the installed plugin."))?;
        Ok(PluginInstallResponse { plugin })
    }

    /// Removes a plugin and publishes the remaining installations.
    pub async fn uninstall(
        &self,
        request: PluginRef,
    ) -> Result<PluginUninstallResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let provider = plugins(&driver)?;
        let _hold = self.operations.acquire(request.provider.clone()).await;
        let guest = provider.browser_guest().await?;
        provider.uninstall(request.id, guest.clone()).await?;
        self.publish(
            &request.provider,
            provider,
            PluginInventory::Browser(guest),
            true,
            None,
        )
        .await?;
        Ok(PluginUninstallResponse {
            uninstalled: True::default(),
        })
    }

    /// Reads editable option fields without their values.
    pub async fn read_options(
        &self,
        request: PluginRef,
    ) -> Result<PluginOptionsResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let _hold = self.operations.acquire(request.provider).await;
        Ok(plugins(&driver)?.options(request.id, None).await?)
    }

    /// Saves changed answers and refreshes the sessions which use them.
    pub async fn update_options(
        &self,
        request: PluginOptionsUpdateRequest,
    ) -> Result<PluginOptionsResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let provider = plugins(&driver)?;
        let _hold = self.operations.acquire(request.provider.clone()).await;
        let options = provider
            .options(request.id.clone(), Some(request.values.clone()))
            .await?;
        self.publish(
            &request.provider,
            provider,
            PluginInventory::Browser(provider.browser_guest().await?),
            true,
            Some((request.id, request.values)),
        )
        .await?;
        Ok(options)
    }

    /// Adds a marketplace using the provider's repository syntax or a native folder pick.
    pub async fn add_marketplace(
        &self,
        request: PluginMarketplaceAddRequest,
    ) -> Result<PluginMarketplaceAddResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let provider = plugins(&driver)?;
        let _hold = self.operations.acquire(request.provider.clone()).await;
        let guest = provider.browser_guest().await?;
        let mut source = marketplace_source(request.source)?;
        if let Some(guest) = &guest
            && std::path::Path::new(&source).is_absolute()
        {
            source = crate::wsl::picked(&source, Some(&guest.place))
                .ok_or_else(|| plugin_failure("Choose a folder in the provider's distribution."))?
                .to_string_lossy()
                .into_owned();
        }
        let name = provider.add_marketplace(source, guest.clone()).await?;
        self.publish(
            &request.provider,
            provider,
            PluginInventory::Browser(guest),
            true,
            None,
        )
        .await?;
        Ok(PluginMarketplaceAddResponse { name })
    }

    /// Removes a marketplace and refreshes everything that depended on it.
    pub async fn remove_marketplace(
        &self,
        request: PluginMarketplaceRemoveRequest,
    ) -> Result<PluginMarketplaceRemoveResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let provider = plugins(&driver)?;
        let _hold = self.operations.acquire(request.provider.clone()).await;
        let guest = provider.browser_guest().await?;
        provider
            .remove_marketplace(request.name, guest.clone())
            .await?;
        self.publish(
            &request.provider,
            provider,
            PluginInventory::Browser(guest),
            true,
            None,
        )
        .await?;
        Ok(PluginMarketplaceRemoveResponse {
            removed: True::default(),
        })
    }

    /// Resolves every link against the corresponding provider account.
    pub async fn apps(
        &self,
        request: PluginAppListRequest,
    ) -> Result<PluginAppListResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let accounts = self
            .accounts
            .list(Some(request.provider.clone()))
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let _hold = self.operations.acquire(request.provider.clone()).await;
        Ok(plugins(&driver)?.apps(request, accounts).await?)
    }
}
