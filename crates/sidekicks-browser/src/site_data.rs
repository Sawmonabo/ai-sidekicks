//! Preview's origin index, registrable-domain clears and the handoff between app-owned profiles.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::browser::{
    BrowserCookieClearResponse, BrowserSiteData, BrowserSiteDataClearResponse,
    BrowserSiteDataForgetResponse, BrowserSiteDataListResponse, BrowserSiteRequest,
    BrowserSiteSignInResponse, SiteOrigin,
};
use sidekicks_contracts::preview::page::{PreviewAddress, PreviewPageId};
use sidekicks_contracts::preview::page::{PreviewPageCloseResponse, PreviewZoomFactor};
use sidekicks_contracts::preview::page_host::{
    PreviewCookie, PreviewPageCookieClear, PreviewPageCookieClearRequest, PreviewPageCookieList,
    PreviewPageCookieListRequest, PreviewPageSiteDataCarryResponse, PreviewPageSiteDataClear,
    PreviewPageSiteDataClearRequest, PreviewSignInPageOpen, PreviewSignInPageOpenRequest,
    PreviewSiteDomain,
};
use sidekicks_contracts::wire::BoolLiteral;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cdp::{Connection, Page, Result, SignInTarget, field};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::{Refusal, Store};
use crate::screencast::Viewer;

mod cookies;
mod desktop;
mod frames;
mod secondary;
mod storage;
mod visits;
use cookies::{Destination, Receipts};
use visits::Visits;
pub(crate) use visits::{Profile, Visit, VisitSource};

/// The transport whose profile is current and the sign-ins outside the tab list.
#[derive(Default)]
pub(crate) struct SiteData {
    owner: Mutex<desktop::Host>,
    frames: std::sync::Mutex<Vec<Arc<frames::Document>>>,
    sign_ins: Mutex<HashMap<PreviewPageId, Arc<SignIn>>>,
}

struct SignIn {
    origins: Arc<SignInOrigins>,
    viewer: Option<Viewer>,
    page: Arc<Mutex<Option<Page>>>,
    // Withdraw access immediately. Keep the target for another close attempt
    // and the source for any handoff still waiting on the origin index.
    retiring: Mutex<Option<SignInTarget>>,
    source: SignInSource,
}

enum SignInSource {
    Desktop { owner: u64, partition: ClientUuid },
    Background(Arc<Connection>),
}

impl SignIn {
    fn owner(&self) -> Option<u64> {
        match &self.source {
            SignInSource::Desktop { owner, .. } => Some(*owner),
            SignInSource::Background(_) => None,
        }
    }

    fn active_for(&self, viewer: &Viewer) -> bool {
        !self.origins.closed.is_cancelled() && self.viewer.as_ref() == Some(viewer)
    }
}

// Stop the page when it exceeds the handoff limit. Keep a second bounded
// batch of redirects for clears while the browser processes the close.
const SIGN_IN_ORIGIN_LIMIT: usize = 500;

/// Only committed top-level origins from this sign-in may return storage.
/// Never retain the paths, credentials or queries in redirect URLs.
pub(crate) struct SignInOrigins {
    site: String,
    lifetime: CancellationToken,
    closed: CancellationToken,
    // Redirects after withdrawal still need clearing. Only a commit observed
    // during the original lifetime can authorize returning that origin.
    visited: std::sync::Mutex<HashMap<SiteOrigin, bool>>,
    overflow: CancellationToken,
    incomplete: CancellationToken,
}

impl SignInOrigins {
    /// The browser's reader records an origin synchronously before the next navigation.
    pub(crate) fn observe(&self, address: &str) {
        if let Ok(url) = Url::parse(address)
            && matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| domain(host) == self.site)
            && let Some(origin) = SiteOrigin::new(url.origin().ascii_serialization())
        {
            let mut visited = lock(&self.visited);
            if visited.len() < 2 * SIGN_IN_ORIGIN_LIMIT || visited.contains_key(&origin) {
                visited.entry(origin).or_insert_with(|| {
                    !self.lifetime.is_cancelled() && !self.closed.is_cancelled()
                });
                if visited.len() > SIGN_IN_ORIGIN_LIMIT {
                    self.overflow.cancel();
                }
            } else {
                self.incomplete.cancel();
            }
        }
    }

    fn visits(&self, complete: bool) -> Vec<Visit> {
        lock(&self.visited)
            .iter()
            .map(|(origin, authorized)| Visit {
                origin: origin.clone(),
                first_party: complete && *authorized,
                partition: None,
            })
            .collect()
    }

    fn addresses(&self) -> Vec<String> {
        lock(&self.visited)
            .keys()
            .map(|origin| origin.as_str().to_owned())
            .collect()
    }
}

/// The reason for copying data between background profiles.
pub(crate) enum Carry<'a> {
    /// A secondary browser opens or retires.
    Sandbox,
    /// Reuse saved origins on the selected site.
    BeginSignIn(&'a str),
    /// Accept only origins involved in this particular sign-in.
    FinishSignIn(&'a SignInOrigins),
}

impl SiteData {
    /// Only active sign-ins for the authenticated connection may own a temporary upload.
    pub(crate) async fn sign_ins_of(&self, viewer: &Viewer) -> Vec<Arc<Mutex<Option<Page>>>> {
        self.sign_ins
            .lock()
            .await
            .values()
            .filter(|entry| entry.active_for(viewer))
            .map(|entry| Arc::clone(&entry.page))
            .collect()
    }

    /// Never look up a sessionless view by page id alone.
    pub(crate) async fn sign_in(
        &self,
        id: &PreviewPageId,
        viewer: &Viewer,
    ) -> Result<Arc<Mutex<Option<Page>>>> {
        self.sign_ins
            .lock()
            .await
            .get(id)
            .filter(|entry| entry.active_for(viewer))
            .map(|entry| Arc::clone(&entry.page))
            .ok_or_else(|| Refusal::NoPage.into())
    }
}

/// Match Chromium’s site boundary, including literal hosts without a registry.
pub(crate) fn domain(host: &str) -> &str {
    let host = host.trim_start_matches('.');
    if host.parse::<std::net::Ipv4Addr>().is_ok() || host.contains(':') {
        return host;
    }
    psl::domain_str(host).unwrap_or(host)
}

fn site(origin: &SiteOrigin) -> Result<String> {
    let url = Url::parse(origin.as_str())?;
    Ok(domain(url.host_str().ok_or("Missing site host.")?).to_owned())
}

fn inventory(mut reply: Value) -> Result<Vec<Value>> {
    let Value::Array(cookies) = reply["cookies"].take() else {
        return Err("Missing browser cookies.".into());
    };
    let mut identities = HashSet::new();
    for cookie in &cookies {
        field(cookie, "domain")?;
        field(cookie, "name")?;
        field(cookie, "path")?;
        field(cookie, "value")?;
        if !cookie["expires"].is_number()
            || !cookie["secure"].is_boolean()
            || !cookie["httpOnly"].is_boolean()
        {
            return Err("Chromium returned an incomplete cookie.".into());
        }
        // Chromium also marks nonce-based partitions without a serializable key as false.
        if cookie.get("partitionKeyOpaque").is_some_and(|opaque| {
            opaque.as_bool() != Some(false) || cookie.get("partitionKey").is_none()
        }) || cookie.get("partitionKey").is_some()
            && (cookie["partitionKey"]["topLevelSite"]
                .as_str()
                .is_none_or(str::is_empty)
                || !cookie["partitionKey"]["hasCrossSiteAncestor"].is_boolean())
        {
            return Err("The browser returned an unreadable cookie partition.".into());
        }
        if !identities.insert(cookies::identity(cookie)) {
            return Err("Chromium returned ambiguous cookie identities.".into());
        }
    }
    Ok(cookies)
}

/// Copies cookies and origin storage at a sandbox-mode handoff.
pub(crate) async fn carry(
    source: &Arc<Connection>,
    target: &Arc<Connection>,
    store: &Store,
    scope: Carry<'_>,
) -> Result<()> {
    let mut visits = store.visits(Some(&source.profile)).await?;
    let site_filter = match scope {
        Carry::Sandbox => None,
        Carry::BeginSignIn(host) => {
            visits.retain(|(origin, _)| site(origin).is_ok_and(|visited| visited == host));
            Some(host)
        }
        Carry::FinishSignIn(origins) => {
            let visited = lock(&origins.visited);
            visits.retain(|(origin, _)| visited.get(origin) == Some(&true));
            Some(origins.site.as_str())
        }
    };
    storage::between_modes(store, source, target, visits, site_filter).await
}

fn for_main(mut cookie: Value) -> Result<PreviewCookie> {
    let fields = cookie.as_object_mut().ok_or("Invalid cookie record.")?;
    fields.retain(|key, _| {
        matches!(
            key.as_str(),
            "name" | "value" | "domain" | "path" | "expires" | "httpOnly" | "secure" | "sameSite"
        )
    });
    Ok(serde_json::from_value(cookie)?)
}

#[derive(Serialize, Deserialize)]
enum Clear {
    Cookies { domain: PreviewSiteDomain },
    Forget { origins: Vec<PreviewAddress> },
    All,
}

impl Store {
    async fn remember_clear(&self, clear: &Clear) -> Result<()> {
        let mut statements = Vec::new();
        if matches!(clear, Clear::All) {
            statements.push(statement("DELETE FROM preview_pending_clears"));
        }
        statements.push(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT OR IGNORE INTO preview_pending_clears(clear_json) VALUES(@clear)",
            ),
            bindings: StatementBindings::Named(vec![text_binding(
                "@clear",
                &serde_json::to_string(clear)?,
            )]),
            expected_row_count: None,
        });
        self.writer.write(statements).await?;
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Clear>> {
        self.pool
            .read(ReadLength::Short, |connection| -> Result<_> {
                let mut statement = connection
                    .prepare("SELECT clear_json FROM preview_pending_clears ORDER BY rowid")?;
                let mut rows = statement.query([])?;
                let mut pending = Vec::new();
                while let Some(row) = rows.next()? {
                    pending.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
                }
                Ok(pending)
            })
            .await
    }
}

fn statement(sql: &'static str) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(Vec::new()),
        expected_row_count: None,
    }
}

impl<L: PageLink + 'static> Browser<L> {
    async fn clear_desktop(&self, clear: &Clear) -> Result<()> {
        let link = &self.inner.relay.link;
        match clear {
            Clear::Cookies { domain } => {
                link.call::<PreviewPageCookieClear>(&PreviewPageCookieClearRequest {
                    domain: domain.clone(),
                })
                .await?;
            }
            Clear::Forget { origins } => {
                let origins = BoundedVec::new(origins.clone()).ok_or("Missing origins.")?;
                link.call::<PreviewPageSiteDataClear>(&PreviewPageSiteDataClearRequest {
                    origins: Some(origins),
                })
                .await?;
            }
            Clear::All => {
                link.call::<PreviewPageSiteDataClear>(&PreviewPageSiteDataClearRequest {
                    origins: None,
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn desktop_cookies(&self) -> Result<Vec<PreviewCookie>> {
        Ok(self
            .inner
            .relay
            .link
            .call::<PreviewPageCookieList>(&PreviewPageCookieListRequest { domain: None })
            .await?
            .cookies)
    }

    // A host save can take the owner lock ahead of the sign-in's independent close.
    // Only the dedicated top-level tracker can make these origins eligible for export.
    async fn record_sign_ins(&self, owner: Option<u64>, stopping: bool) -> Result<()> {
        let entries = self
            .inner
            .data
            .sign_ins
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| entry.owner() == owner)
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect::<Vec<_>>();
        let mut desktop = Vec::new();
        for (id, entry) in entries {
            // Access can already be withdrawn while the durable visit is still pending.
            if entry.origins.closed.is_cancelled() {
                self.finish_sign_in(entry.viewer.as_ref(), &id, stopping)
                    .await?;
                continue;
            }
            let visits = entry.origins.visits(true);
            if entry.origins.overflow.is_cancelled() {
                return Err("The sign-in page visited too many origins.".into());
            }
            if let SignInSource::Background(source) = &entry.source {
                self.inner.browsers.visit(source, &visits).await?;
            } else {
                desktop.extend(visits);
            }
        }
        self.inner
            .pages
            .visit(VisitSource::Current(&Profile::Desktop), &desktop)
            .await
    }

    /// Preserve the same desktop's authority if a prepared quit is later canceled.
    pub async fn carry(&self, owner: u64) -> Result<PreviewPageSiteDataCarryResponse> {
        let held = self.inner.data.owner.lock().await;
        self.inner.relay.link.page_lifetime(Some(owner))?;
        // Main asks even when Preview has never used this partition.
        if held.active == Some(owner) {
            self.reconcile_frames(&held).await?;
            self.record_sign_ins(Some(owner), false).await?;
            storage::leave(self, owner).await?;
        }
        Ok(PreviewPageSiteDataCarryResponse {
            carried: BoolLiteral,
        })
    }

    async fn clear_sites(&self, origin: Option<&SiteOrigin>, cookies_only: bool) -> Result<()> {
        let host = self.inner.data.owner.lock().await;
        if !cookies_only {
            self.reconcile_frames(&host).await?;
        }
        let domain = origin.map(site).transpose()?;
        let mut origins = Vec::new();
        for (visited, _) in self.inner.pages.visits(None).await? {
            if domain.is_none() || domain.as_ref() == Some(&site(&visited)?) {
                origins.push(visited.as_str().to_owned());
            }
        }
        // A redirect may have committed since the sign-in page opened. Clear it
        // before its local storage can return from a secondary profile.
        let sign_ins: Vec<_> = self
            .inner
            .data
            .sign_ins
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| domain.is_none() || domain.as_ref() == Some(&entry.origins.site))
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect();
        for (id, entry) in &sign_ins {
            if !cookies_only && entry.origins.closed.is_cancelled() {
                // Retire a target whose earlier close failed before it can
                // replace the very data this clear is removing.
                self.close_sign_in_target(id, entry).await?;
            }
            origins.extend(entry.origins.addresses());
        }
        origins.sort_unstable();
        origins.dedup();
        if let Some(origin) = origin
            && !origins.iter().any(|value| value == origin.as_str())
        {
            origins.push(origin.as_str().to_owned());
        }
        let clear = if let Some(domain) = &domain {
            if cookies_only {
                Clear::Cookies {
                    domain: PreviewSiteDomain::new(domain.clone()).ok_or("Invalid site domain.")?,
                }
            } else {
                Clear::Forget {
                    origins: origins
                        .iter()
                        .cloned()
                        .map(PreviewAddress::new)
                        .collect::<Option<_>>()
                        .ok_or("Invalid saved origin.")?,
                }
            }
        } else {
            Clear::All
        };
        if self.inner.relay.link.transport_id().is_some() {
            self.clear_desktop(&clear).await?;
        } else {
            self.inner.pages.remember_clear(&clear).await?;
        }
        let partitions = if cookies_only {
            Vec::new()
        } else {
            self.inner.pages.partitions(&origins).await?
        };
        let site = domain.as_deref();
        let origins = origins.as_slice();
        let partitions = partitions.as_slice();
        self.inner
            .browsers
            .each_profile(|connection| async move {
                if let Some(site) = site {
                    let mut expired = Vec::new();
                    for mut cookie in Destination::Background(&connection).read().await? {
                        if self::domain(field(&cookie, "domain")?) == site {
                            cookie["expires"] = 0.into();
                            expired.push(cookie);
                        }
                    }
                    Destination::Background(&connection)
                        .write(&expired, Receipts::Clear)
                        .await?;
                } else {
                    connection
                        .call(None, "Storage.clearCookies", json!({}))
                        .await?;
                }
                if !cookies_only {
                    storage::clear(&connection, origins, partitions).await?;
                }
                if let Some(copy) = connection.profile.secondary() {
                    lock(copy).cleared(if cookies_only { &[] } else { origins }, site);
                }
                Ok(())
            })
            .await?;
        self.inner.pages.forget_cookie_copies(site).await?;
        if !cookies_only {
            // A target may have redirected while its storage was being cleared.
            // Leave the index intact for a retry if any part is unaccounted for.
            let cleared: HashSet<_> = origins.iter().map(String::as_str).collect();
            for entry in self.inner.data.sign_ins.lock().await.values() {
                if domain.is_some() && domain.as_ref() != Some(&entry.origins.site) {
                    continue;
                }
                let visited = lock(&entry.origins.visited);
                if entry.origins.incomplete.is_cancelled()
                    || visited
                        .keys()
                        .any(|origin| !cleared.contains(origin.as_str()))
                {
                    return Err("Could not clear all sign-in data.".into());
                }
            }
            self.retain_open(&cleared);
            self.inner
                .pages
                .writer
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM preview_origins WHERE origin IN \
                    (SELECT value FROM json_each(@origins))",
                    ),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@origins",
                        &serde_json::to_string(origins)?,
                    )]),
                    expected_row_count: None,
                }])
                .await?;
            self.reconcile_frames(&host).await?;
            let mut entries = self.inner.data.sign_ins.lock().await;
            for (id, entry) in sign_ins {
                if entry.origins.closed.is_cancelled() {
                    entries.remove(&id);
                }
            }
        }
        Ok(())
    }

    /// Clears just the site's cookies, including cookies on its parent domain.
    pub async fn clear_cookies(
        &self,
        request: BrowserSiteRequest,
    ) -> Result<BrowserCookieClearResponse> {
        self.clear_sites(Some(&request.origin), true).await?;
        Ok(BrowserCookieClearResponse {
            origin: request.origin,
            cleared: BoolLiteral,
        })
    }

    /// Clears one registrable domain's data on both hosts.
    pub async fn forget(
        &self,
        request: BrowserSiteRequest,
    ) -> Result<BrowserSiteDataForgetResponse> {
        self.clear_sites(Some(&request.origin), false).await?;
        Ok(BrowserSiteDataForgetResponse {
            origin: request.origin,
            forgotten: BoolLiteral,
        })
    }

    /// Clears the machine's entire Preview site data set.
    pub async fn clear(&self) -> Result<BrowserSiteDataClearResponse> {
        self.clear_sites(None, false).await?;
        Ok(BrowserSiteDataClearResponse {
            cleared: BoolLiteral,
        })
    }

    /// Lists origins that retain data, grouped by registrable domain.
    pub async fn sites(&self) -> Result<BrowserSiteDataListResponse> {
        let owner = self.inner.relay.link.transport_id();
        let mut by_domain = BTreeMap::<String, BrowserSiteData>::new();
        let mut inspector = None;
        let cookies = if let Some(owner) = owner {
            self.desktop(owner).await?;
            self.desktop_cookies()
                .await?
                .iter()
                .map(serde_json::to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else if let Some(connection) = self.inner.browsers.primary(false).await? {
            let cookies = Destination::Background(&connection).read().await?;
            inspector = Some(connection);
            cookies
        } else {
            Vec::new()
        };
        self.reconcile_frames(&*self.inner.data.owner.lock().await)
            .await?;
        let visits = self.inner.pages.visits(None).await?;
        let sizes = storage::usage(self, &visits, owner, inspector.as_ref()).await?;
        for ((origin, last_used_at), bytes) in visits.into_iter().zip(sizes) {
            let entry = by_domain.entry(site(&origin)?).or_insert(BrowserSiteData {
                origin,
                size_bytes: SafeInt::ZERO,
                last_used_at,
                has_cookies: false,
            });
            entry.size_bytes = SafeInt::new(entry.size_bytes.get().saturating_add(bytes))
                .ok_or("Site data is too large.")?;
        }
        for cookie in cookies {
            let host = field(&cookie, "domain")?.trim_start_matches('.');
            let scheme = if cookie["secure"] == true {
                "https"
            } else {
                "http"
            };
            if let Some(origin) = SiteOrigin::new(format!("{scheme}://{host}")) {
                by_domain
                    .entry(domain(host).to_owned())
                    .or_insert_with(|| BrowserSiteData {
                        origin,
                        size_bytes: SafeInt::ZERO,
                        last_used_at: WireInstant::now(),
                        has_cookies: true,
                    })
                    .has_cookies = true;
            }
        }
        let sites = by_domain
            .into_values()
            .filter(|entry| entry.has_cookies || entry.size_bytes != SafeInt::ZERO)
            .collect();
        Ok(BrowserSiteDataListResponse { sites })
    }

    /// Opens a sign-in page on the shared profile, outside any session.
    pub async fn sign_in(
        &self,
        request: BrowserSiteRequest,
        viewer: Option<Viewer>,
        caller: CancellationToken,
    ) -> Result<BrowserSiteSignInResponse> {
        let page_id = crate::pages::new_id();
        let overflow = CancellationToken::new();
        let site = site(&request.origin)?;
        let relay = &self.inner.relay;
        let owner = relay.link.transport_id();
        let partition = if let Some(owner) = owner {
            Some(self.desktop(owner).await?)
        } else {
            None
        };
        let _held = self.inner.data.owner.lock().await;
        let lifetime = relay.link.page_lifetime(owner)?;
        let closed = CancellationToken::new();
        let origins = Arc::new(SignInOrigins {
            site,
            lifetime: lifetime.clone(),
            closed: closed.clone(),
            visited: std::sync::Mutex::default(),
            overflow: overflow.clone(),
            incomplete: CancellationToken::new(),
        });
        let page = if let Some(owner) = owner {
            relay
                .link
                .call_checked::<PreviewSignInPageOpen>(
                    &PreviewSignInPageOpenRequest {
                        page_id: page_id.clone(),
                        origin: request.origin.clone(),
                        streamed: viewer.is_some(),
                    },
                    || {
                        if lifetime.is_cancelled() || caller.is_cancelled() {
                            return Err(Refusal::NoPage.into());
                        }
                        Ok(())
                    },
                )
                .await?;
            match relay.attach_sign_in(owner, &page_id).await {
                Ok(page) => page,
                Err(error) => {
                    relay.close_sign_in(owner, page_id).await?;
                    return Err(error);
                }
            }
        } else {
            let connection = self.inner.browsers.sign_in(&origins.site).await?;
            let target = connection
                .call(None, "Target.createTarget", json!({"url":"about:blank"}))
                .await?;
            let target = field(&target, "targetId")?.to_owned();
            let mut page = match connection.attach(target.clone(), None).await {
                Ok(page) => page,
                Err(error) => {
                    connection
                        .call(None, "Target.closeTarget", json!({"targetId":target}))
                        .await?;
                    return Err(error);
                }
            };
            page.headless = Some(crate::host::viewport::Headless::default());
            page
        };
        page.snapshots().track_sign_in(&page.session);
        self.watch_origins(page.events(), page.changes(), partition.clone());
        page.input_owner()
            .files
            .attach(self.staging(), None, &page_id);
        let debugger = page.connection.lifetime();
        let source = match owner.zip(partition) {
            Some((owner, partition)) => SignInSource::Desktop { owner, partition },
            None => SignInSource::Background(Arc::clone(&page.connection)),
        };
        let entry = Arc::new(Mutex::new(Some(page)));
        let held = entry.lock().await;
        self.inner.data.sign_ins.lock().await.insert(
            page_id.clone(),
            Arc::new(SignIn {
                origins: Arc::clone(&origins),
                viewer: viewer.clone(),
                page: Arc::clone(&entry),
                retiring: Mutex::new(None),
                source,
            }),
        );
        let ready = async {
            let page = held.as_ref().ok_or(Refusal::NoPage)?;
            page.observe_sign_in(&origins)?;
            let commands = page.commands(None);
            commands
                .prepare_display(PreviewZoomFactor::new(1.0).expect("normal zoom"))
                .await?;
            if lifetime.is_cancelled() || caller.is_cancelled() {
                return Err(Refusal::NoPage.into());
            }
            commands.navigate(request.origin.as_str(), "").await
        }
        .await;
        drop(held);
        if let Err(error) = ready {
            self.finish_sign_in(viewer.as_ref(), &page_id, false)
                .await?;
            return Err(error);
        }
        let id = page_id.clone();
        let browser = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                ()=closed.cancelled()=>return,
                ()=overflow.cancelled()=>{},
                ()=caller.cancelled()=>{},
                ()=lifetime.cancelled()=>{},
                ()=debugger.cancelled()=>{},
            }
            if let Err(error) = browser.close_sign_in(viewer.as_ref(), &id).await {
                tracing::debug!(
                    error = error.as_ref(),
                    "Closing a disconnected sign-in page"
                );
            }
        });
        Ok(BrowserSiteSignInResponse { page_id })
    }

    /// Closing another caller's id has the same observable result as an absent id.
    pub async fn close_sign_in(
        &self,
        viewer: Option<&Viewer>,
        id: &PreviewPageId,
    ) -> Result<PreviewPageCloseResponse> {
        let _held = self.inner.data.owner.lock().await;
        self.finish_sign_in(viewer, id, false).await
    }

    async fn finish_sign_in(
        &self,
        viewer: Option<&Viewer>,
        id: &PreviewPageId,
        stopping: bool,
    ) -> Result<PreviewPageCloseResponse> {
        let entry = self
            .inner
            .data
            .sign_ins
            .lock()
            .await
            .get(id)
            .filter(|entry| entry.viewer.as_ref() == viewer)
            .cloned();
        if let Some(entry) = entry {
            entry.origins.closed.cancel();
            let close = self.close_sign_in_target(id, &entry).await;
            // A failed close can still have committed redirects. Keep accounting
            // live until both the close and the durable visit have succeeded.
            let complete = close.is_ok() && !entry.origins.overflow.is_cancelled();
            let visits = entry.origins.visits(complete);
            match &entry.source {
                SignInSource::Background(source) => {
                    self.inner.browsers.visit(source, &visits).await?;
                }
                SignInSource::Desktop { partition, .. } => {
                    let desktop = Profile::Desktop;
                    let source = if entry.origins.lifetime.is_cancelled() {
                        VisitSource::DesktopCopy(partition)
                    } else {
                        VisitSource::Current(&desktop)
                    };
                    self.inner.pages.visit(source, &visits).await?;
                }
            }
            close?;
            if entry.origins.incomplete.is_cancelled() {
                return Err("The sign-in page visited too many origins.".into());
            }
            // Shutdown admits no new operations. Its full profile settlement
            // follows this durable write under the same owner lock.
            if !stopping
                && !entry.origins.overflow.is_cancelled()
                && let SignInSource::Background(source) = &entry.source
                && !source.closed()
            {
                self.inner
                    .browsers
                    .finish_sign_in(source, &entry.origins)
                    .await?;
            }
            self.inner.data.sign_ins.lock().await.remove(id);
            if entry.origins.overflow.is_cancelled() {
                return Err("The sign-in page visited too many origins.".into());
            }
        }
        Ok(PreviewPageCloseResponse {
            closed: BoolLiteral::default(),
        })
    }

    async fn close_sign_in_target(&self, id: &PreviewPageId, entry: &SignIn) -> Result<()> {
        let mut retiring = entry.retiring.lock().await;
        let page = entry.page.lock().await.take();
        if let Some(page) = page {
            *retiring = Some(page.retire_sign_in());
            crate::choosers::picker::release(&page).await;
        }
        let cleanup = self.staging().end_sign_in(id).await;
        if let Some(page) = retiring.as_ref() {
            if let Some(owner) = entry.owner() {
                if self.inner.relay.link.transport_id() == Some(owner) {
                    self.inner.relay.close_sign_in(owner, id.clone()).await?;
                }
            } else if !page.connection.closed() {
                let close = page
                    .connection
                    .call(None, "Target.closeTarget", json!({"targetId":page.target}))
                    .await;
                if !close.as_ref().is_ok_and(|reply| reply["success"] == true) {
                    // A lost reply may mean a retry finds the target already gone.
                    let targets = page
                        .connection
                        .call(None, "Target.getTargets", json!({}))
                        .await?;
                    let remaining = targets["targetInfos"]
                        .as_array()
                        .ok_or("Missing browser targets.")?;
                    if remaining.iter().any(|target| {
                        target["targetId"]
                            .as_str()
                            .is_none_or(|id| id == page.target.as_str())
                    }) {
                        close?;
                        return Err("The sign-in page did not close.".into());
                    }
                }
            }
            retiring.take();
        }
        cleanup
    }
}
