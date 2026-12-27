//! One listing per provider. Search and scrolling reuse it even if the first caller stops waiting.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::plugin::{
    PLUGIN_CATALOG_PAGE_LIMIT_MAX, PluginCatalogLimit, PluginCatalogListRequest,
    PluginCatalogListResponse, PluginInstalledListRequest, PluginInstalledListResponse,
    PluginSection,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::plugin::{
    InstalledPlugins, PLUGIN_BROWSE_IDLE, PluginInventory, PluginListing, catalog_entry,
    plugin_failure,
};
use tokio::sync::{MappedMutexGuard, MutexGuard};
use tokio::time::{Instant, sleep_until};
use tokio_util::task::AbortOnDropHandle;

use super::{PluginLibrary, plugins};

/// The current provider listing and a single timer that releases it when browsing stops.
pub(super) struct Catalog {
    pages: Option<Pages>,
    installed: Option<Arc<InstalledPlugins>>,
    expires: Instant,
    _expiry: AbortOnDropHandle<()>,
}

struct Pages {
    listing: PluginListing,
    matches: Option<Matches>,
}

// Only the last query keeps its row positions. Jumping to another page takes no further scan.
struct Matches {
    query: String,
    rows: Vec<usize>,
    markets: Vec<usize>,
    workspace: usize,
    shared_with_me: usize,
}

impl PluginLibrary {
    /// Reads a window of matching rows. A new search reuses any provider read already underway.
    pub async fn catalog(
        self: &Arc<Self>,
        request: PluginCatalogListRequest,
    ) -> Result<PluginCatalogListResponse, HandlerError> {
        let library = Arc::clone(self);
        self.operations
            .run_held(
                request.provider.clone(),
                async move { library.catalog_page(request).await },
                |reply| {
                    if let Err(error) = reply {
                        tracing::warn!(
                            error = error as &(dyn Error + 'static),
                            "Cannot load a catalog after its caller stopped waiting"
                        );
                    }
                },
            )
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    /// Reads the terminal on open, focus or reconnect. Searches can page that same answer
    /// without a second provider read, even when the remote catalog failed.
    pub async fn installed(
        self: &Arc<Self>,
        request: PluginInstalledListRequest,
    ) -> Result<PluginInstalledListResponse, HandlerError> {
        let single = request.provider.is_some();
        let mut terminal = None;
        let mut ids = request.provider.map_or_else(
            || {
                self.providers
                    .drivers()
                    .filter(|(_, driver)| driver.plugins().is_some())
                    .map(|(id, _)| id.clone())
                    .collect()
            },
            |id| vec![id],
        );
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        let (offset, limit) = page_range(request.offset, request.limit);
        let query = request
            .query
            .map_or_default(|value| fold_name(value.as_str().trim()));
        let mut rows = Vec::new();
        let mut total = 0;
        for id in ids {
            let _hold = self.operations.acquire(id.clone()).await;
            let installed = self.inventory(&id, request.reuse.is_some()).await?;
            if single {
                terminal = Some(installed.target.terminal.clone());
            }
            for row in &installed.plugins {
                if !query.is_empty()
                    && !matches_query(
                        &query,
                        PluginSection::Catalog,
                        &[
                            row.name.as_str(),
                            row.display_name.as_str(),
                            row.description.as_str(),
                            row.marketplace.as_str(),
                        ],
                    )
                {
                    continue;
                }
                if total >= offset && rows.len() < limit {
                    rows.push(row.clone());
                }
                total += 1;
            }
        }
        Ok(PluginInstalledListResponse {
            terminal,
            plugins: rows,
            total: SafeInt::from_usize(total),
        })
    }

    async fn inventory(
        self: &Arc<Self>,
        id: &ProviderId,
        reuse: bool,
    ) -> Result<Arc<InstalledPlugins>, HandlerError> {
        let driver = self.providers.lookup(id)?;
        let provider = plugins(&driver)?;
        let mut cache = self.current(id).await;
        if reuse && let Some(rows) = &cache.installed {
            return Ok(Arc::clone(rows));
        }
        // A failed or abandoned fresh read must never leave the previous terminal's
        // installed flags attached to a new listing. Restore unchanged pages on success.
        let prior = cache.installed.take();
        let pages = cache.pages.take();
        drop(cache);
        let inventory = PluginInventory::Browser(provider.browser_guest().await?);
        let mut rows = self.publish(id, provider, inventory, false, None).await?;
        let mut seen = HashSet::new();
        rows.plugins
            .retain(|row| row.installed && seen.insert(row.id.clone()));
        let mut cache = self.current(id).await;
        if prior
            .as_deref()
            .is_some_and(|prior| prior.target == rows.target && prior.plugins == rows.plugins)
        {
            cache.pages = pages;
        }
        let rows = Arc::new(rows);
        cache.installed = Some(Arc::clone(&rows));
        Ok(rows)
    }

    async fn current<'a>(self: &'a Arc<Self>, id: &ProviderId) -> MappedMutexGuard<'a, Catalog> {
        let now = Instant::now();
        let expires = now + PLUGIN_BROWSE_IDLE;
        MutexGuard::map(self.pages.lock().await, |catalogs| {
            if catalogs
                .get(id)
                .is_some_and(|catalog| catalog.expires <= now)
            {
                catalogs.remove(id);
            }
            let catalog = catalogs.entry(id.clone()).or_insert_with(|| Catalog {
                installed: None,
                pages: None,
                expires,
                _expiry: self.expire_catalog(id.clone(), expires),
            });
            catalog.expires = expires;
            catalog
        })
    }

    async fn catalog_page(
        self: &Arc<Self>,
        request: PluginCatalogListRequest,
    ) -> Result<PluginCatalogListResponse, HandlerError> {
        let id = request.provider;
        let (offset, limit) = page_range(request.offset, request.limit);
        let query = request
            .query
            .map_or_default(|value| fold_name(value.as_str().trim()));
        let force = offset == 0 && request.force_refetch.is_some();
        let driver = self.providers.lookup(&id)?;
        let provider = plugins(&driver)?;
        // A watcher may have invalidated both lists, or an idle cache may have expired
        // between pages. Recover the inventory before exposing another catalog page.
        if !self
            .pages
            .lock()
            .await
            .get(&id)
            .is_some_and(|catalog| catalog.expires > Instant::now())
        {
            self.inventory(&id, true).await?;
        }
        let installed = {
            let mut catalog = self.current(&id).await;
            if !force && let Some(pages) = catalog.pages.as_mut() {
                return Ok(pages.page(query, offset, limit));
            }
            catalog.pages = None;
            catalog.installed.clone()
        };
        let mut listing = provider.catalog(force).await?;
        if installed
            .as_deref()
            .is_some_and(|prior| prior.target.terminal != listing.target.terminal)
        {
            self.pages.lock().await.remove(&id);
            return Err(
                plugin_failure("The terminal installation changed. Refresh the catalog.").into(),
            );
        }
        if installed
            .as_deref()
            .is_some_and(|prior| prior.target.account != listing.target.account)
        {
            // Do not combine two users' marketplaces. Keep this installation's local rows.
            listing.plugins.retain(|row| !row.account_scoped);
            listing.warning = sidekicks_contracts::wire::text::NonEmptyText::new(
                "The signed-in account changed or couldn't be checked. Refresh the catalog."
                    .to_owned(),
            );
        }
        let mut pages = Pages::new(listing, installed.as_deref());
        let reply = pages.page(query, offset, limit);
        let mut catalog = self.current(&id).await;
        catalog.installed = installed;
        catalog.pages = Some(pages);
        Ok(reply)
    }

    fn expire_catalog(
        self: &Arc<Self>,
        id: ProviderId,
        mut deadline: Instant,
    ) -> AbortOnDropHandle<()> {
        let library = Arc::downgrade(self);
        AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                sleep_until(deadline).await;
                let Some(library) = library.upgrade() else {
                    return;
                };
                let mut catalogs = library.pages.lock().await;
                let Some(catalog) = catalogs.get(&id) else {
                    return;
                };
                deadline = catalog.expires;
                if deadline <= Instant::now() {
                    catalogs.remove(&id);
                    return;
                }
            }
        }))
    }
}

impl Pages {
    fn new(mut listing: PluginListing, installed: Option<&InstalledPlugins>) -> Self {
        let mut seen = HashSet::new();
        listing.plugins.retain(|row| seen.insert(row.id.clone()));
        if let Some(installed) = installed {
            let same_account = installed.target.account == listing.target.account;
            let installed = installed
                .plugins
                .iter()
                .filter(|row| same_account || !row.account_scoped);
            let current: HashMap<_, _> = installed.clone().map(|row| (&row.id, row)).collect();
            for entry in &mut listing.plugins {
                if let Some(row) = current.get(&entry.id) {
                    let mut latest = catalog_entry((*row).clone(), entry.section, None);
                    latest.carries = entry.carries;
                    if latest.description.is_empty() {
                        latest.description = std::mem::take(&mut entry.description);
                    }
                    *entry = latest;
                } else if entry.installed {
                    entry.installed = false;
                    entry.load_error = None;
                }
            }
            listing.plugins.extend(
                installed
                    .filter(|row| !seen.contains(&row.id))
                    .cloned()
                    .map(|row| catalog_entry(row, PluginSection::Catalog, None)),
            );
        }
        listing.plugins.sort_by_key(|row| match row.section {
            PluginSection::Catalog => 0,
            PluginSection::Workspace => 1,
            PluginSection::SharedWithMe => 2,
        });
        Self {
            listing,
            matches: None,
        }
    }

    fn page(&mut self, query: String, offset: usize, limit: usize) -> PluginCatalogListResponse {
        self.matches.take_if(|matches| matches.query != query);
        let matches = self
            .matches
            .get_or_insert_with(|| Matches::new(&self.listing, query));
        let plugins = matches
            .rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|&index| self.listing.plugins[index].clone())
            .collect();
        PluginCatalogListResponse {
            terminal: self.listing.target.terminal.clone(),
            warning: self.listing.warning.clone(),
            plugins,
            marketplaces: matches
                .markets
                .iter()
                .skip(offset)
                .take(limit)
                .map(|&index| self.listing.marketplaces[index].clone())
                .collect(),
            total: SafeInt::from_usize(matches.rows.len()),
            workspace_total: SafeInt::from_usize(matches.workspace),
            shared_with_me_total: SafeInt::from_usize(matches.shared_with_me),
            marketplace_total: SafeInt::from_usize(matches.markets.len()),
        }
    }
}

impl Matches {
    fn new(listing: &PluginListing, query: String) -> Self {
        let markets = listing
            .marketplaces
            .iter()
            .enumerate()
            .filter_map(|(index, market)| {
                (query.is_empty() || fold_name(market.name.as_str()).contains(&query))
                    .then_some(index)
            })
            .collect();
        let plugins = &listing.plugins;
        let mut rows = Vec::new();
        let mut workspace = 0;
        let mut shared_with_me = 0;
        for (index, plugin) in plugins.iter().enumerate() {
            if !query.is_empty()
                && !matches_query(
                    &query,
                    plugin.section,
                    &[
                        plugin.name.as_str(),
                        plugin.display_name.as_str(),
                        plugin.description.as_str(),
                        plugin.marketplace.as_str(),
                    ],
                )
            {
                continue;
            }
            rows.push(index);
            match plugin.section {
                PluginSection::Catalog => {}
                PluginSection::Workspace => workspace += 1,
                PluginSection::SharedWithMe => shared_with_me += 1,
            }
        }
        Self {
            query,
            markets,
            rows,
            workspace,
            shared_with_me,
        }
    }
}

fn page_range(offset: Option<SafeInt<0>>, limit: Option<PluginCatalogLimit>) -> (usize, usize) {
    (
        offset.map_or(0, |value| {
            usize::try_from(value.get()).unwrap_or(usize::MAX)
        }),
        limit.map_or(PLUGIN_CATALOG_PAGE_LIMIT_MAX, |value| {
            usize::try_from(value.get()).expect("the catalog page limit fits usize")
        }),
    )
}

fn matches_query(query: &str, section: PluginSection, fields: &[&str]) -> bool {
    let section = match section {
        PluginSection::Catalog => "",
        PluginSection::Workspace => "workspace",
        PluginSection::SharedWithMe => "shared with me",
    };
    section.contains(query) || fields.iter().any(|value| fold_name(value).contains(query))
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::plugin::{PluginCatalogEntry, PluginSection};
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::wire::text::NonEmptyText;
    use sidekicks_provider::driver::plugin::{PluginListing, PluginTarget, token};

    use super::Pages;

    #[test]
    fn page_offsets_and_section_counts_follow_the_whole_catalog_search() {
        let row = |name: &str, section, installed| PluginCatalogEntry {
            id: token(name).expect("id"),
            revision: token(name).expect("revision"),
            provider: ProviderId::new("provider".to_owned()).expect("provider"),
            name: token(name).expect("name"),
            display_name: NonEmptyText::new(name.to_owned()).expect("display name"),
            description: String::new(),
            marketplace: token("market").expect("marketplace"),
            installed,
            account_scoped: false,
            has_options: false,
            load_error: None,
            section,
            carries: None,
        };
        let shared = row("Tools", PluginSection::SharedWithMe, true);
        let mut pages = Pages::new(
            PluginListing {
                target: PluginTarget {
                    terminal: token("terminal").expect("terminal"),
                    account: None,
                },
                warning: None,
                plugins: vec![
                    shared.clone(),
                    row("Themes", PluginSection::Catalog, false),
                    row("Toolbox", PluginSection::Workspace, false),
                    row("Toolkits", PluginSection::Catalog, false),
                    shared.clone(),
                ],
                marketplaces: Vec::new(),
            },
            None,
        );
        let first = pages.page(String::new(), 0, 1);
        assert_eq!(first.total.get(), 4);
        assert_eq!(first.plugins.len(), 1);
        assert_eq!(first.plugins[0].name.as_str(), "Themes");
        assert!(!first.plugins[0].installed);

        let jumped = pages.page("tool".to_owned(), 2, 1);
        assert_eq!(jumped.plugins, [shared.clone()]);
        assert_eq!(jumped.total.get(), 3);
        assert_eq!(jumped.workspace_total.get(), 1);
        assert_eq!(jumped.shared_with_me_total.get(), 1);
        assert!(jumped.plugins[0].installed);
        let back = pages.page("tool".to_owned(), 0, 1);
        assert_eq!(back.plugins[0].name.as_str(), "Toolkits");
        let workspace = pages.page("workspace".to_owned(), 0, 1);
        assert_eq!(workspace.plugins[0].name.as_str(), "Toolbox");
        assert!(!workspace.plugins[0].installed);
        assert_eq!(
            pages.page("shared with me".to_owned(), 0, 1).plugins,
            [shared]
        );
    }
}
