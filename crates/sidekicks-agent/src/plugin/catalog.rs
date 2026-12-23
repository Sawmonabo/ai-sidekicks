//! One listing per provider. Search and scrolling reuse it even if the first caller stops waiting.

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::plugin::{
    PLUGIN_CATALOG_PAGE_LIMIT_MAX, PluginCatalogEntry, PluginCatalogListRequest,
    PluginCatalogListResponse, PluginSection, PluginToken,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::plugin::{PLUGIN_BROWSE_IDLE, PluginListing};
use tokio::time::{Instant, sleep_until};
use tokio_util::task::AbortOnDropHandle;

use super::{PluginLibrary, plugins};

/// The current provider listing and a single timer that releases it when browsing stops.
pub(super) struct Catalog {
    pages: Pages,
    expires: Instant,
    _expiry: AbortOnDropHandle<()>,
}

struct Pages {
    listing: PluginListing,
    installed: Vec<PluginToken>,
    matches: Option<Matches>,
}

// Only the last query keeps its row positions. Jumping to another page takes no further scan.
struct Matches {
    query: String,
    rows: Vec<usize>,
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

    async fn catalog_page(
        self: &Arc<Self>,
        request: PluginCatalogListRequest,
    ) -> Result<PluginCatalogListResponse, HandlerError> {
        let id = request.provider;
        let offset = request.offset.map_or(0, |value| {
            usize::try_from(value.get()).unwrap_or(usize::MAX)
        });
        let limit = request
            .limit
            .map_or(PLUGIN_CATALOG_PAGE_LIMIT_MAX, |value| {
                usize::try_from(value.get()).expect("the catalog page limit fits usize")
            });
        let query = request
            .query
            .map_or_default(|value| fold_name(value.as_str().trim()));
        let force = offset == 0 && request.force_refetch.is_some();
        {
            let mut catalogs = self.pages.lock().await;
            if !force
                && let Some(catalog) = catalogs.get_mut(&id)
                && catalog.expires > Instant::now()
            {
                catalog.expires = Instant::now() + PLUGIN_BROWSE_IDLE;
                return Ok(catalog.pages.page(query, offset, limit));
            }
            catalogs.remove(&id);
        }
        let driver = self.providers.lookup(&id)?;
        let listing = plugins(&driver)?.catalog(force).await?;
        let mut pages = Pages::new(listing);
        let reply = pages.page(query, offset, limit);
        let expires = Instant::now() + PLUGIN_BROWSE_IDLE;
        let catalog = Catalog {
            pages,
            expires,
            _expiry: self.expire_catalog(id.clone(), expires),
        };
        self.pages.lock().await.insert(id, catalog);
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
    fn new(mut listing: PluginListing) -> Self {
        let mut seen = HashSet::new();
        listing.plugins.retain(|row| seen.insert(row.id.clone()));
        listing.plugins.sort_by_key(|row| match row.section {
            PluginSection::Catalog => 0,
            PluginSection::Workspace => 1,
            PluginSection::SharedWithMe => 2,
        });
        let mut installed: Vec<_> = listing
            .plugins
            .iter()
            .filter(|row| row.installed)
            .map(|row| row.id.clone())
            .collect();
        installed.sort_unstable_by(|left, right| {
            left.as_str()
                .encode_utf16()
                .cmp(right.as_str().encode_utf16())
        });
        Self {
            listing,
            installed,
            matches: None,
        }
    }

    fn page(&mut self, query: String, offset: usize, limit: usize) -> PluginCatalogListResponse {
        self.matches.take_if(|matches| matches.query != query);
        let matches = self
            .matches
            .get_or_insert_with(|| Matches::new(&self.listing.plugins, query));
        let plugins = matches
            .rows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|&index| self.listing.plugins[index].clone())
            .collect();
        PluginCatalogListResponse {
            plugins,
            marketplaces: self.listing.marketplaces.clone(),
            total: SafeInt::from_usize(matches.rows.len()),
            workspace_total: SafeInt::from_usize(matches.workspace),
            shared_with_me_total: SafeInt::from_usize(matches.shared_with_me),
            catalog_ids: (offset == 0).then(|| self.installed.clone()),
        }
    }
}

impl Matches {
    fn new(plugins: &[PluginCatalogEntry], query: String) -> Self {
        let mut rows = Vec::new();
        let mut workspace = 0;
        let mut shared_with_me = 0;
        for (index, plugin) in plugins.iter().enumerate() {
            if !query.is_empty() && !matches_query(plugin, &query) {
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
            rows,
            workspace,
            shared_with_me,
        }
    }
}

fn matches_query(plugin: &PluginCatalogEntry, query: &str) -> bool {
    let section = match plugin.section {
        PluginSection::Catalog => "",
        PluginSection::Workspace => "workspace",
        PluginSection::SharedWithMe => "shared with me",
    };
    section.contains(query)
        || [
            plugin.name.as_str(),
            plugin.display_name.as_str(),
            plugin.description.as_str(),
            plugin.marketplace.as_str(),
        ]
        .iter()
        .any(|value| fold_name(value).contains(query))
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::plugin::{PluginCatalogEntry, PluginSection};
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::wire::text::NonEmptyText;
    use sidekicks_provider::driver::plugin::{PluginListing, token};

    use super::Pages;

    #[test]
    fn page_offsets_and_section_counts_follow_the_whole_catalog_search() {
        let row = |name: &str, section, installed| PluginCatalogEntry {
            id: token(name).expect("id"),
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
        let mut pages = Pages::new(PluginListing {
            plugins: vec![
                shared.clone(),
                row("Themes", PluginSection::Catalog, false),
                row("Toolbox", PluginSection::Workspace, false),
                row("Toolkits", PluginSection::Catalog, false),
                shared.clone(),
            ],
            marketplaces: Vec::new(),
        });
        let first = pages.page(String::new(), 0, 1);
        assert_eq!(first.total.get(), 4);
        assert_eq!(first.plugins.len(), 1);
        assert_eq!(first.plugins[0].name.as_str(), "Themes");
        assert_eq!(first.catalog_ids, Some(vec![shared.id.clone()]));

        let jumped = pages.page("tool".to_owned(), 2, 1);
        assert_eq!(jumped.plugins, [shared.clone()]);
        assert_eq!(jumped.total.get(), 3);
        assert_eq!(jumped.workspace_total.get(), 1);
        assert_eq!(jumped.shared_with_me_total.get(), 1);
        assert_eq!(jumped.catalog_ids, None);
        let back = pages.page("tool".to_owned(), 0, 1);
        assert_eq!(back.plugins[0].name.as_str(), "Toolkits");
        let workspace = pages.page("workspace".to_owned(), 0, 1);
        assert_eq!(workspace.plugins[0].name.as_str(), "Toolbox");
        assert_eq!(workspace.catalog_ids, Some(vec![shared.id.clone()]));
        assert_eq!(
            pages.page("shared with me".to_owned(), 0, 1).plugins,
            [shared]
        );
    }
}
