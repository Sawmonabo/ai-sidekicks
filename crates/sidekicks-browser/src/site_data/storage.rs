//! A hidden page at the exact origin, intercepted before the network, gives the utility world
//! access to local storage and `IndexedDB`. No site script or service worker runs during a carry.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::preview::page::{PreviewPageId, PreviewPageRequest};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;

use crate::cdp::{Connection, Page, Result, field};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Store;

use super::Visits;

const STORAGE: &str = include_str!("../../../sidekicks-daemon/js/dist/playwright/storageScript.js");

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

    async fn storage(&self, origin: &str, restore: Option<Value>) -> Result<Value> {
        self.page
            .commands(None)
            .navigate(origin, "domcontentloaded")
            .await?;
        let expression = format!(
            "async function(state){{ const script={STORAGE}; return state===null ?
            await script.collect({{indexedDB:true,opfs:false}}) : await script.restore(state); }}"
        );
        self.page
            .evaluate(&expression, restore.unwrap_or(Value::Null))
            .await
    }
}

async fn transfer(source: &Inspector, target: &Inspector, visits: &Visits) -> Result<()> {
    for (origin, _) in visits {
        let origin = origin.as_str();
        let mut saved = source.storage(origin, None).await?;
        if let Some(databases) = saved["indexedDB"].as_array_mut() {
            databases.retain(|db| {
                !db["name"]
                    .as_str()
                    .is_some_and(crate::choosers::picker::transient_database)
            });
        }
        if saved["localStorage"].as_array().is_none_or(Vec::is_empty)
            && saved["indexedDB"].as_array().is_none_or(Vec::is_empty)
        {
            continue;
        }
        saved["origin"] = origin.into();
        target.storage(origin, Some(saved)).await?;
    }
    Ok(())
}

pub(super) async fn between_modes(
    source: &Arc<Connection>,
    target: &Arc<Connection>,
    store: &Store,
) -> Result<()> {
    let visits = store.visits().await?;
    if visits.is_empty() {
        return Ok(());
    }
    let source = Inspector::background(source).await?;
    let target = Inspector::background(target).await?;
    transfer(&source, &target, &visits).await
}

pub(super) async fn desktop<L: PageLink + 'static>(
    browser: &Browser<L>,
    owner: u64,
    connection: &Arc<Connection>,
    entering: bool,
    partitioned: Vec<Value>,
) -> Result<()> {
    let visits = browser.inner.pages.visits().await?;
    if visits.is_empty() && partitioned.is_empty() {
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
        if let Value::Array(cookies) = reply["cookies"].take() {
            super::write(
                connection,
                cookies
                    .into_iter()
                    .filter(|cookie| !cookie["partitionKey"].is_null())
                    .collect(),
            )
            .await?;
        }
    }
    if visits.is_empty() {
        return Ok(());
    }
    let background = Inspector::background(connection).await?;
    if entering {
        transfer(&background, &desktop, &visits).await
    } else {
        transfer(&desktop, &background, &visits).await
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
