//! A hidden page at the exact origin, intercepted before the network, gives the utility world
//! access to local storage and `IndexedDB`. No site script or service worker runs during a carry.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::preview::page::{PreviewPageId, PreviewPageRequest};
use sidekicks_contracts::preview::page_host::{
    PreviewPageDebuggerMessageRequest, PreviewPageDebuggerSend,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Connection, Page, Result, field};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Store;
use crate::site_data::cookies::{self, BATCH_SIZE, Copies, Destination, Receipts};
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
    desktop_id: Option<PreviewPageId>,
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
            desktop_id: None,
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
            desktop_id: Some(request.page_id.clone()),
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

    fn preflight(&self, method: &str, params: &Value) -> Result<()> {
        let message = crate::cdp::command(u64::MAX, Some(&self.page.session), method, params)?;
        if let Some(page_id) = &self.desktop_id {
            crate::relay::preflight::<PreviewPageDebuggerSend>(
                &PreviewPageDebuggerMessageRequest {
                    page_id: page_id.clone(),
                    input_id: None,
                    viewport_input: None,
                    message,
                },
            )?;
        }
        Ok(())
    }

    async fn inventory(&self, origin: &SiteOrigin) -> Result<Vec<Database>> {
        self.page
            .commands(None)
            .navigate(origin.as_str(), "domcontentloaded")
            .await?;
        let inventory = self.page.evaluate(DATABASES, json!(origin)).await?;
        databases(inventory)
    }

    fn script(
        origin: &SiteOrigin,
        selected: &[Database],
        saved: Option<&Value>,
    ) -> (String, Value) {
        let expression = format!(
            "async function({{origin, databases, saved}}) {{ const script={STORAGE}; {COPY} }}"
        );
        (
            expression,
            json!({"origin":origin, "databases":selected, "saved":saved}),
        )
    }

    async fn storage(&self, origin: &SiteOrigin, saved: Option<&Value>) -> Result<Value> {
        let selected = self.inventory(origin).await?;
        let (expression, argument) = Self::script(origin, &selected, saved);
        let mut state = self.page.evaluate(&expression, argument).await?;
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

// Cache up to one pipe frame across all origins. A larger transfer re-reads the excess
// from the original browser, checking the digest before each use. No site data goes to disk.
struct Snapshot {
    origin: SiteOrigin,
    digest: [u8; 32],
    cached: Option<Vec<u8>>,
}

impl Snapshot {
    async fn read(&self, source: Option<&Inspector>) -> Result<Value> {
        if let Some(encoded) = &self.cached {
            return Ok(serde_json::from_slice(encoded)?);
        }
        let source = source.ok_or("Missing source browser.")?;
        let saved = source.storage(&self.origin, None).await?;
        let digest: [u8; 32] = Sha256::digest(serde_json::to_vec(&saved)?).into();
        if digest != self.digest {
            return Err("A site's saved data changed during the transfer.".into());
        }
        Ok(saved)
    }
}

#[derive(Default)]
struct Transfer {
    source: Option<Inspector>,
    pending: Vec<Snapshot>,
    visits: Visits,
}

impl Transfer {
    async fn collect(source: Inspector, visits: Visits) -> Result<Self> {
        let mut transfer = Self::default();
        let mut remaining = crate::cdp::PIPE_MESSAGE_LIMIT;
        let secondary = source.page.connection.profile.secondary();
        for (origin, time) in visits {
            let saved = source.storage(&origin, None).await?;
            if let Some(copy) = secondary {
                let baseline = lock(copy);
                if !baseline.changed(&origin, &saved) {
                    // A prior attempt may have completed the write without committing its
                    // ownership row. Retry the row without overwriting newer primary edits.
                    if baseline.pending_owner(&origin) {
                        transfer.visits.push((origin, time));
                    }
                    continue;
                }
            }
            let encoded = serde_json::to_vec(&saved)?;
            let digest = Sha256::digest(&encoded).into();
            let cached = remaining.checked_sub(encoded.len()).map(|left| {
                remaining = left;
                encoded
            });
            transfer.visits.push((origin.clone(), time));
            transfer.pending.push(Snapshot {
                origin,
                digest,
                cached,
            });
        }
        if transfer
            .pending
            .iter()
            .any(|snapshot| snapshot.cached.is_none())
        {
            transfer.source = Some(source);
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
        for snapshot in self.pending.drain(..) {
            let current = target.storage(&snapshot.origin, None).await?;
            let baseline = lock(copy);
            if !baseline.pending_owner(&snapshot.origin)
                && !baseline.changed(&snapshot.origin, &current)
            {
                retained.push(snapshot);
            }
        }
        self.pending = retained;
        Ok(())
    }

    async fn restore(&self, source: &Profile, target: &Inspector) -> Result<()> {
        // Read every target inventory before the first delete. Account for the CDP and
        // execution-context ids, picker filtering, and the escaped desktop envelope.
        for snapshot in &self.pending {
            let selected = target.inventory(&snapshot.origin).await?;
            let saved = snapshot.read(self.source.as_ref()).await?;
            let (script, argument) = Inspector::script(&snapshot.origin, &selected, Some(&saved));
            let params = crate::actions::evaluation(&json!(u64::MAX), &script, &argument);
            target.preflight("Runtime.callFunctionOn", &params)?;
        }
        for snapshot in &self.pending {
            let saved = snapshot.read(self.source.as_ref()).await?;
            let restored = target.storage(&snapshot.origin, Some(&saved)).await?;
            if restored != saved {
                return Err("Chromium couldn't restore the site's saved data.".into());
            }
            // Another origin or cookie batch can fail after this independently verified write.
            let returning = source.secondary();
            if let Some(copy) = returning.or_else(|| target.page.connection.profile.secondary()) {
                lock(copy).remember(
                    snapshot.origin.clone(),
                    snapshot.digest,
                    returning.is_some(),
                );
            }
        }
        Ok(())
    }

    async fn commit(self, store: &Store, source: &Profile, target: &Profile) -> Result<()> {
        store.transferred(&self.visits, source, target).await?;
        if let Some(copy) = source.secondary() {
            let mut baseline = lock(copy);
            for (origin, _) in self.visits {
                baseline.owned(&origin);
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
    let incoming = Destination::Background(source).read().await?;
    let existing = Destination::Background(target).read().await?;
    let transfer = if visits.is_empty() {
        Transfer::default()
    } else {
        let inspector = Inspector::background(source).await?;
        let mut transfer = Transfer::collect(inspector, visits).await?;
        if !transfer.pending.is_empty() {
            let destination = Inspector::background(target).await?;
            if site.is_some() {
                transfer.protect_pending(&destination).await?;
            }
            transfer.restore(&source.profile, &destination).await?;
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
    let mut incoming = Destination::Background(connection).read().await?;
    // The ordinary desktop cookie API requires an explicit SameSite setting. Compare
    // the same values we will write, including when recovering an interrupted batch.
    for cookie in &mut incoming {
        if cookies::electron_cookie(cookie) && cookie["sameSite"].is_null() {
            cookie["sameSite"] = "Lax".into();
        }
    }
    let transfer = if visits.is_empty() {
        Transfer::default()
    } else {
        Transfer::collect(Inspector::background(connection).await?, visits).await?
    };
    let desktop = Inspector::desktop(browser, owner).await?;
    let copies = Copies::reconcile(
        store,
        &connection.profile,
        &Profile::Desktop,
        &mut incoming,
        Destination::Desktop(&desktop.page).read().await?,
    )
    .await?;
    // Set partitioned cookies and expire exact identities through the attached debugger.
    let (ordinary, keyed): (Vec<_>, Vec<_>) =
        incoming.into_iter().partition(cookies::electron_cookie);
    let ordinary = ordinary
        .into_iter()
        .map(super::for_main)
        .collect::<Result<Vec<_>>>()?;
    for batch in keyed.chunks(BATCH_SIZE) {
        desktop.preflight(cookies::DESKTOP_WRITE, &cookies::parameters(batch))?;
    }
    let requests: Vec<_> = ordinary
        .chunks(BATCH_SIZE)
        .map(|batch| PreviewPageCookieUpdateRequest {
            cookies: batch.to_vec(),
        })
        .collect();
    for request in &requests {
        crate::relay::preflight::<PreviewPageCookieUpdate>(request)?;
    }
    transfer.restore(&connection.profile, &desktop).await?;
    Destination::Desktop(&desktop.page)
        .write(&keyed, Receipts::Saved(&copies))
        .await?;
    let link = &browser.inner.relay.link;
    for request in &requests {
        copies
            .electron(&request.cookies, async {
                let result = link
                    .call_checked::<PreviewPageCookieUpdate>(request, || {
                        link.page_lifetime(Some(owner))
                            .map(|_| ())
                            .map_err(Into::into)
                    })
                    .await?;
                if result.written
                    != sidekicks_contracts::wire::integer::SafeInt::from_usize(
                        request.cookies.len(),
                    )
                {
                    return Err("The desktop did not write every cookie.".into());
                }
                Ok(())
            })
            .await?;
    }
    transfer
        .commit(store, &connection.profile, &Profile::Desktop)
        .await?;
    copies.commit().await
}

pub(super) async fn leave<L: PageLink + 'static>(browser: &Browser<L>, owner: u64) -> Result<()> {
    let store = &browser.inner.pages;
    let desktop = Inspector::desktop(browser, owner).await?;
    let mut cookies = Destination::Desktop(&desktop.page).read().await?;
    let visits = store.visits(Some(&Profile::Desktop)).await?;
    let transfer = Transfer::collect(desktop, visits).await?;
    let needed = !cookies.is_empty() || !transfer.pending.is_empty();
    browser
        .inner
        .browsers
        .with_primary(needed, false, |connection| async move {
            let existing = Destination::Background(&connection).read().await?;
            let copies = Copies::reconcile(
                store,
                &Profile::Desktop,
                &connection.profile,
                &mut cookies,
                existing,
            )
            .await?;
            if !transfer.pending.is_empty() {
                transfer
                    .restore(
                        &Profile::Desktop,
                        &Inspector::background(&connection).await?,
                    )
                    .await?;
            }
            browser.inner.relay.link.page_lifetime(Some(owner))?;
            Destination::Background(&connection)
                .write(&cookies, Receipts::Saved(&copies))
                .await?;
            transfer
                .commit(store, &Profile::Desktop, &connection.profile)
                .await?;
            copies.commit().await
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
