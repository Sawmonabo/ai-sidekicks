//! A hidden page at the exact origin, intercepted before the network, gives the utility world
//! access to local storage and `IndexedDB`. No site script or service worker runs during a carry.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::preview::page::{PreviewPageId, PreviewPageRequest};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Connection, Page, Result, field};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Store;
use crate::site_data::{Profile, Visits};

const STORAGE: &str = include_str!("../../../sidekicks-daemon/js/dist/playwright/storageScript.js");

// The pinned whole-profile restore also unregisters workers, removes OPFS contents
// and issues unawaited database deletes. Use its database codec only, after filtering
// both inventories with the same picker identity check. The argument stays structured.
const DATABASES: &str = r"async function(origin) {
    if (location.origin !== origin) throw new Error('Unexpected storage origin');
    return await indexedDB.databases();
}";

const COPY: &str = r"
    if (location.origin !== origin) throw new Error('Unexpected storage origin');

    // The codec otherwise flattens unknown structured clones to ordinary objects.
    // Check nested data before collecting it, including map keys and set elements.
    const eligible = (value, seen) => {
        if (!value || typeof value !== 'object') return;
        if (seen.has(value)) {
            if (seen.get(value)) return;
            throw new Error('Unsupported shared value');
        }
        const plain = Object.getPrototypeOf(value) === Object.prototype;
        const array = Array.isArray(value);
        const map = value instanceof Map;
        const set = value instanceof Set;
        seen.set(value, plain || array || map || set);
        if (plain || array) {
            const names = Object.keys(value);
            if (names.includes('__proto__') || (array &&
                (names.length !== value.length || names.some((name, i) => name !== String(i)))))
                throw new Error('Unsupported record properties');
            for (const name of names) eligible(value[name], seen);
        } else if (map) {
            for (const [key, item] of value) {
                eligible(key, seen);
                eligible(item, seen);
            }
        } else if (set) {
            for (const item of value) eligible(item, seen);
        } else if (ArrayBuffer.isView(value) && !(value instanceof DataView) &&
                   !(typeof Float16Array === 'function' && value instanceof Float16Array) &&
                   !value.byteOffset && value.byteLength === value.buffer.byteLength) {
            eligible(value.buffer, seen);
        } else if (!(value instanceof Date && Number.isFinite(value.getTime())) &&
                   !(value instanceof ArrayBuffer && !value.resizable) &&
                   !(value instanceof RegExp)) {
            throw new Error('Unsupported database value');
        }
    };
    const serialize = script._trySerialize.bind(script);
    script._trySerialize = value => {
        eligible(value, new Map());
        // Force extended serialization even for a trivial subtree with special numbers,
        // aliases or falsy keys. Keep the codec's own reference ids intact.
        const encoded = serialize([value, undefined]).encoded.a[0];
        if (encoded === undefined) throw new Error('Missing database value');
        return {encoded};
    };

    const expected = saved === null ? databases : saved.indexedDB;
    const verify = async entries => {
        const current = new Map((await indexedDB.databases()).map(db => [db.name, db.version]));
        if (entries.some(db => current.get(db.name) !== db.version))
            throw new Error('Database inventory changed');
    };
    await verify(databases);
    if (saved !== null) {
        if (!Array.isArray(saved.localStorage) || !Array.isArray(saved.indexedDB) ||
            saved.localStorage.some(({name, value}) =>
                typeof name !== 'string' || typeof value !== 'string'))
            throw new Error('Incomplete storage snapshot');
        const storage = localStorage;
        for (const db of databases) {
            // A blocked delete may finish later. Never resume writing after reporting failure.
            await new Promise((resolve, reject) => {
                const request = indexedDB.deleteDatabase(db.name);
                request.onsuccess = () => resolve();
                request.onerror = () => reject(request.error);
                request.onblocked = () => reject(new Error('Database in use'));
            });
        }
        for (const db of expected) await script._restoreDB(db);
        await verify(expected);
        storage.clear();
        for (const {name, value} of saved.localStorage) storage.setItem(name, value);
    }

    // A new read transaction also waits for the restored writes to commit.
    const result = await script.collect({indexedDB: false, opfs: false});
    // Storage.key also sees names hidden by native properties or Playwright's coverage filter.
    if (result.localStorage.length !== localStorage.length) {
        result.localStorage = Array.from({length: localStorage.length}, (_, i) => {
            const name = localStorage.key(i);
            return {name, value: localStorage.getItem(name)};
        });
    }
    result.localStorage.sort((a, b) => a.name < b.name ? -1 : a.name > b.name ? 1 : 0);
    result.indexedDB = [];
    for (const db of expected) result.indexedDB.push(await script._collectDB(db));
    result.inventory = await indexedDB.databases();
    return result;
";

#[derive(Serialize, Deserialize)]
struct Database {
    name: String,
    version: NonZeroU64,
}

fn databases(inventory: Value) -> Result<Vec<Database>> {
    let mut databases: Vec<Database> = serde_json::from_value(inventory)?;
    databases.retain(|db| !crate::choosers::picker::transient_database(&db.name));
    databases.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(databases)
}

struct Inspector {
    page: Page,
    close: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Drop for Inspector {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            close();
        }
    }
}

impl Inspector {
    async fn background(connection: &Arc<Connection>) -> Result<Self> {
        let reply = connection
            .call(None, "Target.createTarget", json!({"url":"about:blank"}))
            .await?;
        let target = field(&reply, "targetId")?.to_owned();
        let page = match connection.attach(target.clone(), None).await {
            Ok(page) => page,
            Err(error) => {
                connection
                    .call(None, "Target.closeTarget", json!({"targetId":target}))
                    .await?;
                return Err(error);
            }
        };
        let connection = Arc::clone(connection);
        let inspector = Self {
            page,
            close: Some(Box::new(move || {
                tokio::spawn(async move {
                    if let Err(error) = connection
                        .call(None, "Target.closeTarget", json!({"targetId":target}))
                        .await
                    {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't close the temporary storage page"
                        );
                    }
                });
            })),
        };
        inspector.intercept().await?;
        Ok(inspector)
    }

    async fn desktop<L: PageLink + 'static>(browser: &Browser<L>, owner: u64) -> Result<Self> {
        let request = PreviewPageRequest {
            session_id: SessionId::try_from(uuid::Uuid::nil())?,
            page_id: PreviewPageId::new(format!("storage-{}", mint_uuid_v7()))
                .expect("a storage page"),
        };
        let (page, _) = browser
            .inner
            .relay
            .open(owner, &request, None, None)
            .await?;
        let browser = browser.clone();
        let inspector = Self {
            page,
            close: Some(Box::new(move || {
                tokio::spawn(async move {
                    if browser.inner.relay.link.transport_id() == Some(owner)
                        && let Err(error) = browser
                            .inner
                            .relay
                            .close(owner, &request, None, None, None)
                            .await
                    {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't close the desktop storage page"
                        );
                    }
                });
            })),
        };
        inspector.intercept().await?;
        Ok(inspector)
    }

    async fn intercept(&self) -> Result<()> {
        self.page
            .send("Network.setBypassServiceWorker", json!({"bypass":true}))
            .await?;
        self.page
            .send("Network.setCacheDisabled", json!({"cacheDisabled":true}))
            .await?;
        self.page
            .send(
                "Fetch.enable",
                json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
            )
            .await?;
        Ok(())
    }

    async fn storage(&self, origin: &SiteOrigin, saved: Option<&Value>) -> Result<Value> {
        self.page
            .commands(None)
            .navigate(origin.as_str(), "domcontentloaded")
            .await?;
        let inventory = self.page.evaluate(DATABASES, json!(origin)).await?;
        let selected = databases(inventory)?;
        let expression = format!(
            "async function({{origin, databases, saved}}) {{ const script={STORAGE}; {COPY} }}"
        );
        let mut state = self
            .page
            .evaluate(
                &expression,
                json!({
                    "origin":origin, "databases":selected, "saved":saved
                }),
            )
            .await?;
        let Some(data) = state.as_object_mut() else {
            return Err("Chromium returned incomplete site data.".into());
        };
        let inventory = data
            .remove("inventory")
            .ok_or("Missing database inventory.")?;
        let mut actual: HashMap<_, _> = databases(inventory)?
            .into_iter()
            .map(|db| (db.name, db.version.get()))
            .collect();
        let expected = state["indexedDB"]
            .as_array()
            .ok_or("Missing database contents.")?;
        if !state["localStorage"].is_array() || expected.len() != actual.len() {
            return Err("Chromium returned incomplete site data.".into());
        }
        for db in expected {
            let version = actual
                .remove(field(db, "name")?)
                .ok_or("Missing database.")?;
            if !db["stores"].is_array() || db["version"] != version {
                return Err("A site's database changed during the transfer.".into());
            }
        }
        Ok(state)
    }
}

// Preflight the complete source before touching a destination. Keep at most one pipe
// frame of encoded snapshots in memory. No database contents are written to the daemon store.
#[derive(Default)]
struct Transfer {
    pending: Vec<(SiteOrigin, Vec<u8>)>,
    visits: Visits,
}

impl Transfer {
    async fn collect(source: &Inspector, visits: Visits) -> Result<Self> {
        let mut transfer = Self::default();
        let mut remaining = crate::cdp::PIPE_MESSAGE_LIMIT;
        let secondary = source.page.connection.profile.secondary();
        for (origin, time) in visits {
            let saved = source.storage(&origin, None).await?;
            if secondary.is_some_and(|copy| !lock(copy).changed(&origin, &saved)) {
                continue;
            }
            let encoded = serde_json::to_vec(&saved)?;
            remaining = remaining
                .checked_sub(encoded.len())
                .ok_or("The browser storage transfer is too large.")?;
            transfer.visits.push((origin.clone(), time));
            transfer.pending.push((origin, encoded));
        }
        Ok(transfer)
    }

    // On a reused sandbox a sign-in may encounter another tab's pending changes.
    // Never seed over them or adopt the incoming value as their baseline.
    async fn protect_pending(&mut self, target: &Inspector) -> Result<()> {
        let Some(copy) = target.page.connection.profile.secondary() else {
            return Ok(());
        };
        if lock(copy).stale {
            return Ok(());
        }
        let mut retained = Vec::new();
        for (origin, encoded) in self.pending.drain(..) {
            let current = target.storage(&origin, None).await?;
            if !lock(copy).changed(&origin, &current) {
                retained.push((origin, encoded));
            }
        }
        self.pending = retained;
        Ok(())
    }

    async fn restore(&self, target: &Inspector) -> Result<()> {
        for (origin, encoded) in &self.pending {
            let saved = serde_json::from_slice(encoded)?;
            let restored = target.storage(origin, Some(&saved)).await?;
            if restored != saved {
                return Err("Chromium couldn't restore the site's saved data.".into());
            }
        }
        Ok(())
    }

    async fn commit(self, store: &Store, source: &Profile, target: &Profile) -> Result<()> {
        store.transferred(&self.visits, source, target).await?;
        if let Some(copy) = source.secondary().or_else(|| target.secondary()) {
            let mut baseline = lock(copy);
            for (origin, encoded) in self.pending {
                baseline.remember(origin, &encoded);
            }
        }
        Ok(())
    }
}

pub(super) async fn between_modes(
    store: &Store,
    source: &Arc<Connection>,
    target: &Arc<Connection>,
    visits: Visits,
    site: Option<&str>,
) -> Result<()> {
    let incoming = super::cookies(source).await?;
    let existing = super::cookies(target).await?;
    let transfer = if visits.is_empty() {
        Transfer::default()
    } else {
        let inspector = Inspector::background(source).await?;
        let mut transfer = Transfer::collect(&inspector, visits).await?;
        if !transfer.pending.is_empty() {
            let destination = Inspector::background(target).await?;
            if site.is_some() {
                transfer.protect_pending(&destination).await?;
            }
            transfer.restore(&destination).await?;
        }
        transfer
    };
    super::secondary::cookies(&source.profile, target, site, incoming, existing).await?;
    transfer
        .commit(store, &source.profile, &target.profile)
        .await
}

pub(super) async fn enter<L: PageLink + 'static>(
    browser: &Browser<L>,
    owner: u64,
    connection: &Arc<Connection>,
) -> Result<()> {
    use sidekicks_contracts::preview::page_host::{
        PreviewPageCookieUpdate, PreviewPageCookieUpdateRequest,
    };

    let store = &browser.inner.pages;
    let visits = store.visits(Some(&connection.profile)).await?;
    let (partitioned, cookies): (Vec<_>, Vec<_>) = super::cookies(connection)
        .await?
        .into_iter()
        .partition(|cookie| !cookie["partitionKey"].is_null());
    let cookies = cookies
        .into_iter()
        .map(super::for_main)
        .collect::<Result<Vec<_>>>()?;
    let transfer = if visits.is_empty() {
        Transfer::default()
    } else {
        Transfer::collect(&Inspector::background(connection).await?, visits).await?
    };
    if !transfer.pending.is_empty() || !partitioned.is_empty() {
        let desktop = Inspector::desktop(browser, owner).await?;
        transfer.restore(&desktop).await?;
        if !partitioned.is_empty() {
            desktop
                .page
                .send("Network.setCookies", json!({"cookies":partitioned}))
                .await?;
        }
    }
    if !cookies.is_empty() {
        let link = &browser.inner.relay.link;
        link.call_checked::<PreviewPageCookieUpdate>(
            &PreviewPageCookieUpdateRequest { cookies },
            || {
                link.page_lifetime(Some(owner))
                    .map(|_| ())
                    .map_err(Into::into)
            },
        )
        .await?;
    }
    transfer
        .commit(store, &connection.profile, &Profile::Desktop)
        .await
}

pub(super) async fn leave<L: PageLink + 'static>(browser: &Browser<L>, owner: u64) -> Result<()> {
    let store = &browser.inner.pages;
    let desktop = Inspector::desktop(browser, owner).await?;
    // Electron's public Cookies projection drops the partition key. Read exactly one
    // inventory from the debugger attached to the Preview partition instead.
    let reply = desktop
        .page
        .send("Network.getAllCookies", json!({}))
        .await?;
    let cookies = super::inventory(reply)?;
    let visits = store.visits(Some(&Profile::Desktop)).await?;
    let transfer = Transfer::collect(&desktop, visits).await?;
    let needed = !cookies.is_empty() || !transfer.pending.is_empty();
    browser
        .inner
        .browsers
        .with_primary(needed, false, async |connection| {
            if !transfer.pending.is_empty() {
                transfer
                    .restore(&Inspector::background(&connection).await?)
                    .await?;
            }
            browser.inner.relay.link.page_lifetime(Some(owner))?;
            connection
                .call(None, "Storage.clearCookies", json!({}))
                .await?;
            super::write(&connection, cookies).await?;
            transfer
                .commit(store, &Profile::Desktop, &connection.profile)
                .await
        })
        .await
}

pub(super) async fn clear(
    connection: &Arc<Connection>,
    origins: &[String],
    partitions: &[String],
) -> Result<()> {
    if origins.is_empty() && partitions.is_empty() {
        return Ok(());
    }
    let inspector = Inspector::background(connection).await?;
    for origin in origins {
        inspector
            .page
            .send(
                "Storage.clearDataForOrigin",
                json!({"origin":origin,"storageTypes":"all"}),
            )
            .await?;
    }
    for key in partitions {
        inspector
            .page
            .send(
                "Storage.clearDataForStorageKey",
                json!({"storageKey":key,"storageTypes":"all"}),
            )
            .await?;
    }
    Ok(())
}

pub(super) async fn usage<L: PageLink + 'static>(
    browser: &Browser<L>,
    visits: &Visits,
    owner: Option<u64>,
    background: Option<&Arc<Connection>>,
) -> Result<Vec<u64>> {
    if visits.is_empty() {
        return Ok(Vec::new());
    }
    let inspector = if let Some(owner) = owner {
        Inspector::desktop(browser, owner).await?
    } else if let Some(connection) = background {
        Inspector::background(connection).await?
    } else {
        return Ok(vec![0; visits.len()]);
    };
    let mut sizes = Vec::with_capacity(visits.len());
    for (origin, _) in visits {
        let answer = inspector
            .page
            .send("Storage.getUsageAndQuota", json!({"origin":origin}))
            .await?;
        let bytes = answer["usage"]
            .as_u64()
            .ok_or("Chromium returned no storage reading.")?;
        sizes.push(bytes);
    }
    Ok(sizes)
}
