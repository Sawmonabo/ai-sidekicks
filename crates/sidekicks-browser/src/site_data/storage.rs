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

    // The pinned codec selects the encoded branch for falsy primitives, even when
    // its serializer used the trivial branch. Preserve zero keys and empty values.
    const serialize = script._trySerialize.bind(script);
    script._trySerialize = value => {
        if (value === null) return {encoded: {v: 'null'}};
        if (Object.is(value, -0)) return {encoded: {v: '-0'}};
        if (typeof value === 'number' && !Number.isFinite(value))
            return {encoded: {v: String(value)}};
        if (value === false || value === 0 || value === '') return {encoded: value};
        return serialize(value);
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
        let page = connection.attach(target.clone(), None).await?;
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

async fn transfer(
    store: &Store,
    source: &Inspector,
    target: &Inspector,
    visits: &Visits,
) -> Result<()> {
    for (origin, _) in visits {
        let saved = source.storage(origin, None).await?;
        let restored = target.storage(origin, Some(&saved)).await?;
        if restored != saved {
            return Err("Chromium couldn't restore the site's saved data.".into());
        }
    }
    store
        .transferred(
            visits,
            &source.page.connection.profile,
            &target.page.connection.profile,
        )
        .await
}

pub(super) async fn between_modes(
    store: &Store,
    source: &Arc<Connection>,
    target: &Arc<Connection>,
    visits: &Visits,
) -> Result<()> {
    if visits.is_empty() {
        return Ok(());
    }
    let source = Inspector::background(source).await?;
    let target = Inspector::background(target).await?;
    transfer(store, &source, &target, visits).await
}

pub(super) async fn desktop<L: PageLink + 'static>(
    browser: &Browser<L>,
    owner: u64,
    connection: &Arc<Connection>,
    entering: bool,
    partitioned: Vec<Value>,
) -> Result<()> {
    let store = &browser.inner.pages;
    let profile = if entering {
        &connection.profile
    } else {
        &Profile::Desktop
    };
    let visits = store.visits(Some(profile), None).await?;
    if entering && visits.is_empty() && partitioned.is_empty() {
        return Ok(());
    }
    let desktop = Inspector::desktop(browser, owner).await?;
    if entering {
        if !partitioned.is_empty() {
            desktop
                .page
                .send("Network.setCookies", json!({"cookies":partitioned}))
                .await?;
        }
    } else {
        let mut reply = desktop
            .page
            .send("Network.getAllCookies", json!({}))
            .await?;
        let Value::Array(cookies) = reply["cookies"].take() else {
            return Err("Missing browser cookies.".into());
        };
        super::write(
            connection,
            cookies
                .into_iter()
                .filter(|cookie| !cookie["partitionKey"].is_null())
                .collect(),
        )
        .await?;
    }
    if visits.is_empty() {
        return Ok(());
    }
    let background = Inspector::background(connection).await?;
    if entering {
        transfer(store, &background, &desktop, &visits).await
    } else {
        transfer(store, &desktop, &background, &visits).await
    }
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
