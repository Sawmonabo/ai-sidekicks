//! Keep the terminal service available between a catalog read and the rows a person visits.
//! The index retains only the addresses Codex gave us, never manifests or plugin details.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::plugin::PluginMarketplace;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{
    PLUGIN_BROWSE_IDLE, PluginListing, PluginTarget, catalog_entry, plugin_revision, token,
};
use sidekicks_provider::driver::session_pack::MARKETPLACE_PREFIX;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{Listing, PluginAddress};
use crate::service::registry::account_home_read::HeldServiceOnHome;

/// One browser per driver. A different terminal service never inherits its predecessor's paths.
#[derive(Default)]
pub(crate) struct PluginCatalog(Mutex<Option<Browse>>);

struct Browse {
    service: Weak<HeldServiceOnHome>,
    index: Weak<PluginIndex>,
    used: watch::Sender<()>,
}

/// Installed plugins may no longer appear in the catalog. Each listing replaces its own keys.
#[derive(Default)]
pub(super) struct PluginIndex {
    installed: Mutex<Option<Addresses>>,
    catalog: Mutex<Option<Addresses>>,
}

struct Addresses {
    target: PluginTarget,
    rows: HashMap<String, PluginAddress>,
}

impl PluginCatalog {
    pub(super) fn active(&self) -> Option<Arc<HeldServiceOnHome>> {
        let service = lock(&self.0).as_ref()?.service.upgrade()?;
        service.service().is_serving().then_some(service)
    }

    pub(super) fn invalidate(&self) {
        if let Some(index) = lock(&self.0)
            .as_ref()
            .and_then(|browse| browse.index.upgrade())
        {
            *lock(&index.installed) = None;
            *lock(&index.catalog) = None;
        }
    }

    pub(super) fn hold(&self, held: Arc<HeldServiceOnHome>) -> Arc<PluginIndex> {
        let mut current = lock(&self.0);
        if let Some(browse) = current.as_ref()
            && let Some(active) = browse.service.upgrade()
            && Arc::ptr_eq(active.service(), held.service())
            && let Some(index) = browse.index.upgrade()
            && browse.used.send(()).is_ok()
        {
            return index;
        }
        let index = Arc::new(PluginIndex::default());
        let (used, mut reads) = watch::channel(());
        *current = Some(Browse {
            service: Arc::downgrade(&held),
            index: Arc::downgrade(&index),
            used,
        });
        let keep = Arc::clone(&index);
        let tasks = held.service().dependencies().tasks.clone();
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    () = held.service().when_shut_down() => break,
                    () = tokio::time::sleep(PLUGIN_BROWSE_IDLE) => break,
                    changed = reads.changed() => if changed.is_err() { break; },
                }
            }
            drop(keep);
        });
        index
    }
}

impl PluginIndex {
    pub(super) fn find(&self, id: &str) -> Option<(PluginAddress, PluginTarget)> {
        for map in [&self.installed, &self.catalog] {
            if let Some(addresses) = lock(map).as_ref()
                && let Some(address) = addresses.rows.get(id)
            {
                return Some((address.clone(), addresses.target.clone()));
            }
        }
        None
    }

    pub(super) fn installed(&self, listing: &Listing, target: &PluginTarget) {
        *lock(&self.installed) = Some(listing.addresses(target));
    }

    pub(super) fn catalog(&self, listing: &Listing, target: &PluginTarget) {
        *lock(&self.catalog) = Some(listing.addresses(target));
    }
}

impl Listing {
    fn addresses(&self, target: &PluginTarget) -> Addresses {
        let mut addresses = HashMap::new();
        for market in &self.marketplaces {
            if market.name.starts_with(MARKETPLACE_PREFIX) {
                continue;
            }
            let marketplace = market.location();
            for plugin in &market.plugins {
                addresses
                    .entry(plugin.id.clone())
                    .or_insert_with(|| PluginAddress::new(Arc::clone(&marketplace), plugin));
            }
        }
        Addresses {
            rows: addresses,
            target: target.clone(),
        }
    }

    pub(super) fn into_catalog(
        mut self,
        target: PluginTarget,
    ) -> Result<PluginListing, DriverError> {
        let warning = self.warning.take();
        let mut seen = std::collections::HashSet::new();
        let marketplaces = self
            .marketplaces
            .iter()
            .filter(|market| {
                !market.name.starts_with(MARKETPLACE_PREFIX) && seen.insert(market.name.clone())
            })
            .map(|market| {
                Ok(PluginMarketplace {
                    revision: plugin_revision((&target.terminal, &market.name, &market.path))?,
                    name: token(&market.name)?,
                    removable: market.path.is_some() && market.name != "openai-curated",
                })
            })
            .collect::<Result<_, DriverError>>()?;
        let plugins = self
            .selections()
            .map(|entry| {
                Ok(catalog_entry(
                    entry.summary(&target)?,
                    entry.section(),
                    None,
                ))
            })
            .collect::<Result<_, DriverError>>()?;
        Ok(PluginListing {
            target,
            warning,
            plugins,
            marketplaces,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use sidekicks_provider::driver::plugin::{PLUGIN_BROWSE_IDLE, ProviderPlugins};

    use crate::app_server_protocol::{ACCOUNT_READ_METHOD, PLUGIN_LIST_METHOD, PLUGIN_READ_METHOD};
    use crate::lifecycle::CodexDriver;
    use crate::service::registry::CodexServiceRegistry;
    use crate::service::supervisor::test_service::start_scripted_terminal_service;
    use crate::session::test_fixture::codex_test_driver_services;

    #[tokio::test]
    async fn catalog_reads_only_the_requested_row_and_releases_the_index_when_idle() {
        let mut scripted = start_scripted_terminal_service();
        std::fs::create_dir_all(&scripted.service.home().codex_home).expect("terminal home");
        let mut driver = CodexDriver::new(&codex_test_driver_services());
        driver.registry = CodexServiceRegistry::holding(&scripted);
        let plugins = (0..314)
            .map(|number| {
                json!({
                    "id":format!("id-{number}"),"name":format!("plugin-{number}"),
                    "remotePluginId":format!("remote-{number}"),
                    "source":{"type":"remote"},"installed":false,"enabled":false
                })
            })
            .collect::<Vec<_>>();
        let catalog = async {
            let account = scripted.next_request(ACCOUNT_READ_METHOD).await;
            scripted.script.answer(&account, &json!({"account":null}));
            let local = scripted.next_request(PLUGIN_LIST_METHOD).await;
            scripted.script.answer(&local, &json!({"marketplaces":[]}));
            let sent = scripted.next_request(PLUGIN_LIST_METHOD).await;
            assert_eq!(sent["params"]["forceRefetch"], false);
            scripted.script.answer(
                &sent,
                &json!({
                    "marketplaces":[{"name":"workspace-directory","plugins":plugins}]
                }),
            );
        };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(driver.catalog(false), catalog)
        })
        .await
        .expect("the catalog returns before any plugin details are available");
        let rows = reply.expect("catalog").plugins;
        assert_eq!(rows.len(), plugins.len());
        assert!(rows.iter().all(|row| row.carries.is_none()));
        let detail = async {
            let sent = scripted.next_request(PLUGIN_READ_METHOD).await;
            assert_eq!(sent["params"]["pluginName"], "remote-142");
            assert_eq!(
                sent["params"]["remoteMarketplaceName"],
                "workspace-directory"
            );
            scripted.script.answer(
                &sent,
                &json!({"plugin":{
                    "summary":plugins[142],"skills":[{"name":"Extract"}],
                    "hooks":[],"apps":[],"mcpServers":[]
                }}),
            );
        };
        let (reply, ()) = tokio::join!(
            driver.read(sidekicks_contracts::plugin::PluginRef {
                provider: rows[142].provider.clone(),
                id: rows[142].id.clone(),
                revision: rows[142].revision.clone()
            }),
            detail
        );
        assert_eq!(
            reply.expect("visible row").items.skills[0].name.as_str(),
            "Extract"
        );
        let index = {
            let current = sidekicks_std::mutex_lock::lock(&driver.plugin_catalog.0);
            current.as_ref().expect("browser is active").index.clone()
        };
        assert!(index.upgrade().is_some());
        tokio::time::pause();
        tokio::time::sleep(PLUGIN_BROWSE_IDLE + Duration::from_millis(1)).await;
        assert!(index.upgrade().is_none());
    }
}
