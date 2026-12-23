//! Resolve once per operation. A workflow keeps its tab id when a run resumes or its host
//! changes. Session tabs and their updates are shared with Preview.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sidekicks_contracts::browser::{BrowserChromiumFetchResponse, BrowserChromiumReadResponse};
use sidekicks_contracts::preview::page::{
    PreviewNavigationTarget, PreviewPage, PreviewPageActivateResponse, PreviewPageCloseResponse,
    PreviewPageId, PreviewPageListFrame, PreviewPageLoadState, PreviewPageNavigateRequest,
    PreviewPageNavigateResponse, PreviewPageOpenRequest, PreviewPageOpenResponse,
    PreviewPageReorderRequest, PreviewPageReorderResponse, PreviewPageRequest, PreviewPageTarget,
    PreviewPageZoomUpdateRequest, PreviewPageZoomUpdateResponse,
};
use sidekicks_contracts::preview::page_host::{
    PreviewPageDebuggerMessageRequest, PreviewPageTargetReportRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::BoolLiteral;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workflow::engine::ports::browser::{PageAction, WorkflowBrowser, WorkflowPage};
use tokio::sync::watch;
use tokio::time::Instant;
use url::Url;

use crate::cdp::{Page, Result, field};
use crate::dev_servers::{Discovery, Tracked, moved_from};
use crate::headless::{Browsers, Launch};
use crate::page_link::PageLink;
use crate::pages::{self, LivePage, Refusal, Session, Store};
use crate::relay::Relay;

/// A machine's Preview pages and their native and headless hosts.
pub struct Browser<L> {
    /// Runtime shared across all handles, including workflow pages.
    pub(crate) inner: Arc<Runtime<L>>,
}

/// One set of page services per machine.
pub(crate) struct Runtime<L> {
    /// One listener scan across project views and open browser pages.
    pub(crate) discovery: Discovery,
    /// Headless memory pressure and idle release.
    pub(crate) release: crate::pages::release::Release,
    /// The machine tool-change signal and storage root.
    pub(crate) tools: crate::tools::AgentTools,
    /// Host handoff and sign-in pages outside sessions.
    pub(crate) data: crate::site_data::SiteData,
    /// Session page records and active targets.
    pub(crate) pages: Arc<Store>,
    /// The current desktop connection.
    pub(crate) relay: Relay<L>,
    /// Background processes keyed by sandbox mode.
    pub(crate) browsers: Arc<Browsers>,
}

impl<L> Clone for Browser<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

type LivePages = HashMap<PreviewPageId, LivePage>;

/// Which caller owns a navigation and how it handles a failed page.
#[derive(Clone, Copy)]
pub(crate) enum OpenPage<'a> {
    /// The pane displays a failed tab with its own retry action.
    Preview(Option<Port>),
    /// An agent waits for the load event and receives a navigation failure directly.
    Tool,
    /// A workflow pins its sandbox and chooses the load milestone.
    Workflow {
        /// The navigation milestone requested by the step.
        wait: &'a str,
        /// Whether the workflow requires a sandboxed browser.
        sandboxed: bool,
    },
}

impl<L: PageLink + 'static> Browser<L> {
    /// Keeps the page directory and both browser modes on the daemon's shared services.
    pub fn new(
        link: Arc<L>,
        launch: Launch,
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
    ) -> Self {
        let tools = crate::tools::AgentTools::new(
            launch
                .folder
                .parent()
                .expect("browser data folder")
                .to_owned(),
        );
        let release = crate::pages::release::Release::new(launch.headroom, launch.stop.clone());
        let pages = Arc::new(Store::new(pool, writer));
        let discovery = Discovery::new(launch.spawner.clone(), launch.stop.clone());
        let browsers = Browsers::new(launch, Arc::clone(&pages));
        let inner = Arc::new(Runtime {
            discovery,
            release,
            tools,
            data: crate::site_data::SiteData::default(),
            pages,
            relay: Relay::new(link),
            browsers,
        });
        let browser = Self { inner };
        browser.release_inactive_pages();
        browser
    }

    /// Connects the browser's fetch progress to session notices before starting workflows.
    pub fn attach_log(
        &self,
        appender: Arc<sidekicks_store::events::session::appender::SessionEventAppender>,
    ) {
        self.inner.browsers.appender.get_or_init(|| appender);
    }

    /// Reads the browser currently serving Preview.
    pub async fn chromium(&self) -> Result<BrowserChromiumReadResponse> {
        if self.inner.relay.link.transport_id().is_some() {
            let reading = self
                .inner
                .relay
                .link
                .call::<sidekicks_contracts::preview::page_host::PreviewPageChromiumRead>(
                    &sidekicks_contracts::method_descriptor::EmptyPayload {},
                )
                .await?;
            return Ok(BrowserChromiumReadResponse::Installed(reading));
        }
        self.inner.browsers.reading().await
    }

    /// Installs the verified background browser, joining a concurrent fetch.
    pub async fn fetch(&self) -> Result<BrowserChromiumFetchResponse> {
        self.inner.browsers.fetch(None).await?;
        Ok(BrowserChromiumFetchResponse {
            started: BoolLiteral,
        })
    }

    /// Subscribes to a session's latest committed page list.
    pub async fn subscribe(&self, id: SessionId) -> Result<watch::Receiver<PreviewPageListFrame>> {
        let session = self.inner.pages.session(id).await?;
        Ok(session.updates.subscribe())
    }

    /// Reattaches a surviving desktop view without reloading its document.
    pub async fn target(&self, owner: u64, request: PreviewPageTargetReportRequest) -> Result<()> {
        let id = request.page_id.clone();
        self.inner.relay.target(owner, request);
        if let Some(session_id) = self.inner.pages.owner(id.clone()).await? {
            let browser = self.clone();
            tokio::spawn(async move {
                if let Err(error) = browser.rejoin(session_id, &id, owner).await {
                    tracing::warn!(error = error.as_ref(), "Couldn't rejoin a Preview tab");
                }
            });
        }
        Ok(())
    }

    async fn rejoin(&self, id: SessionId, page_id: &PreviewPageId, owner: u64) -> Result<()> {
        let session = self.inner.pages.session(id).await?;
        let mut live = session.live.lock().await;
        if self.inner.relay.link.transport_id() != Some(owner) {
            return Ok(());
        }
        let mut frame = session.list();
        let at = pages::index(&frame, page_id)?;
        let page = self
            .ensure(&session, &mut live, &frame.pages[at], None, false)
            .await?;
        page.refresh(&mut frame.pages[at], None).await?;
        self.inner.pages.save(&session, frame).await
    }

    /// Accepts one event or reply only from the connection owning this page.
    pub fn report(&self, owner: u64, request: &PreviewPageDebuggerMessageRequest) -> Result<()> {
        self.inner.relay.report(owner, request)
    }

    /// Records a press or key on the local machine.
    pub fn local_input(&self, owner: u64, id: &PreviewPageId) {
        self.inner.relay.local_input(owner, id);
    }

    /// Records whether the native view is holding an agent's requested viewport.
    pub fn size(&self, owner: u64, id: &PreviewPageId, held: bool) {
        self.inner.relay.size(owner, id, held);
    }

    /// Opens a new tab and returns the actual address after redirects.
    pub async fn open(&self, request: PreviewPageOpenRequest) -> Result<PreviewPageOpenResponse> {
        let (url, server) = match request.target {
            PreviewPageTarget::Address { address } => (pages::address(address.as_str())?, None),
            PreviewPageTarget::DevServer { port } => (
                pages::address(&format!("http://localhost:{}", port.get()))?,
                Some(port),
            ),
        };
        let id = pages::new_id();
        let page = self
            .load(request.session_id, id, url, OpenPage::Preview(server))
            .await?;
        let released_page_id = if self.inner.relay.link.transport_id().is_none() {
            self.release_one(Some(&page.page_id)).await?.0
        } else {
            None
        };
        Ok(PreviewPageOpenResponse {
            moved_from: moved_from(&page),
            page_id: page.page_id,
            address: page.address,
            released_page_id,
        })
    }

    /// Adds an agent's empty tab, whose internal blank page is never taken as a user address.
    pub(crate) async fn blank(&self, session: &Arc<Session>, id: PreviewPageId) -> Result<()> {
        let mut live = session.live.lock().await;
        let mut frame = session.list();
        let mut tab = pages::opening(id, Url::parse("about:blank")?)?;
        tab.load_state = PreviewPageLoadState::Loaded {};
        self.ensure(session, &mut live, &tab, None, true).await?;
        frame.active_index = pages::active(Some(frame.pages.len()));
        frame.pages.push(tab);
        self.inner.pages.save(session, frame).await
    }

    /// Reuses the named tab or opens it on this host.
    pub(crate) async fn load(
        &self,
        session_id: SessionId,
        id: PreviewPageId,
        url: Url,
        source: OpenPage<'_>,
    ) -> Result<PreviewPage> {
        let (wait, sandboxed, server) = match source {
            OpenPage::Preview(server) => ("load", None, server),
            OpenPage::Tool => ("load", None, None),
            OpenPage::Workflow { wait, sandboxed } => (wait, Some(sandboxed), None),
        };
        let session = self.inner.pages.session(session_id).await?;
        let mut live = session.live.lock().await;
        let mut frame = session.list();
        let destination = self
            .destination(&session, url, server, server.is_some())
            .await?;
        let mut opening = destination.opening(id.clone())?;
        let at = if let Some(at) = frame.pages.iter().position(|page| page.page_id == id) {
            opening.zoom_factor = frame.pages[at].zoom_factor;
            frame.pages[at] = opening;
            at
        } else {
            frame.pages.push(opening);
            frame.pages.len() - 1
        };
        frame.active_index = pages::active(Some(at));
        let page = self
            .ensure(&session, &mut live, &frame.pages[at], sandboxed, true)
            .await?;
        destination.keep(&session, &id, &self.inner.discovery);
        self.inner.pages.save(&session, frame.clone()).await?;
        self.selection_changed(session.id);
        let navigation = destination.navigate(page, wait).await;
        let result = page
            .finish_navigation(&mut frame.pages[at], navigation, None)
            .await;
        self.inner.pages.save(&session, frame).await?;
        if let Err(error) = result {
            if !matches!(source, OpenPage::Preview(_)) {
                return Err(error);
            }
            tracing::debug!(error = error.as_ref(), "Preview couldn't load the page");
        }
        Ok(session.updates.borrow().pages[at].clone())
    }

    /// Makes a tab current, restoring it when its process was released.
    pub async fn activate(
        &self,
        request: PreviewPageRequest,
    ) -> Result<PreviewPageActivateResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let mut live = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        let page = self
            .ensure(&session, &mut live, &frame.pages[at], None, false)
            .await?;
        page.send("Page.bringToFront", json!({})).await?;
        if frame.pages[at].released
            || !matches!(frame.pages[at].load_state, PreviewPageLoadState::Failed {})
        {
            page.refresh(&mut frame.pages[at], None).await?;
        }
        frame.active_index = pages::active(Some(at));
        self.inner.pages.save(&session, frame).await?;
        self.selection_changed(session.id);
        Ok(PreviewPageActivateResponse {
            active_page_id: request.page_id,
        })
    }

    /// Removes the named view and chooses its nearest neighbor when it was active.
    pub async fn close(&self, request: PreviewPageRequest) -> Result<PreviewPageCloseResponse> {
        self.close_tab(request, None).await
    }

    /// A scan may close a tab only if it still follows the same stopped process.
    pub(crate) async fn close_tab(
        &self,
        request: PreviewPageRequest,
        stopped: Option<Tracked>,
    ) -> Result<PreviewPageCloseResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let mut live = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        if stopped.is_some_and(|endpoint| !session.servers.stopped(&frame.pages[at], endpoint)) {
            return Ok(PreviewPageCloseResponse {
                closed: BoolLiteral,
            });
        }
        if let Some(view) = live
            .get(&request.page_id)
            .filter(|view| view.owner.is_none())
        {
            self.dispose(&request, view).await?;
        }
        // A surviving desktop view can rejoin before its old session handle is replaced.
        if self.inner.relay.link.transport_id().is_some() {
            self.inner.relay.close(&request).await?;
        }
        live.remove(&request.page_id);
        frame.pages.remove(at);
        let selection = usize::try_from(frame.active_index.get()).ok();
        frame.active_index = pages::active(selection.and_then(|index| {
            let last = frame.pages.len().checked_sub(1)?;
            Some(if index > at {
                index - 1
            } else {
                index.min(last)
            })
        }));
        self.inner.pages.save(&session, frame).await?;
        self.selection_changed(session.id);
        Ok(PreviewPageCloseResponse {
            closed: BoolLiteral,
        })
    }

    /// Moves a tab, keeping selection on the same page.
    pub async fn reorder(
        &self,
        request: PreviewPageReorderRequest,
    ) -> Result<PreviewPageReorderResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let _held = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        let selection = usize::try_from(frame.active_index.get())
            .ok()
            .and_then(|index| frame.pages.get(index))
            .map(|page| page.page_id.clone());
        let page = frame.pages.remove(at);
        let target = usize::try_from(request.to_index.get())?.min(frame.pages.len());
        frame.pages.insert(target, page);
        let page_ids: Vec<_> = frame
            .pages
            .iter()
            .map(|page| page.page_id.clone())
            .collect();
        frame.active_index = pages::active(
            page_ids
                .iter()
                .position(|id| Some(id) == selection.as_ref()),
        );
        self.inner.pages.save(&session, frame).await?;
        Ok(PreviewPageReorderResponse { page_ids })
    }

    /// Applies a navigation to one page.
    pub async fn navigate(
        &self,
        request: PreviewPageNavigateRequest,
    ) -> Result<PreviewPageNavigateResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let mut live = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        let current = &frame.pages[at];
        let mut history = None;
        let mut reload = false;
        let requested = match &request.to {
            PreviewNavigationTarget::Address { address } => {
                Some(pages::location(current, address.as_str())?)
            }
            PreviewNavigationTarget::Reload {} if current.address.as_str() != "about:blank" => {
                reload = !current.released
                    && matches!(current.load_state, PreviewPageLoadState::Loaded {});
                Some((
                    pages::address(current.address.as_str())?,
                    current.dev_server_port,
                ))
            }
            PreviewNavigationTarget::Back {}
            | PreviewNavigationTarget::Forward {}
            | PreviewNavigationTarget::Reload {} => None,
        };
        let page = self
            .ensure(&session, &mut live, current, None, requested.is_some())
            .await?;
        let target = match &request.to {
            PreviewNavigationTarget::Back {} | PreviewNavigationTarget::Forward {} => {
                let offset = if matches!(request.to, PreviewNavigationTarget::Back {}) {
                    -1
                } else {
                    1
                };
                let (id, url, port) = page.history(offset).await?;
                history = Some(id);
                Some((url, port))
            }
            PreviewNavigationTarget::Address { .. } | PreviewNavigationTarget::Reload {} => {
                requested
            }
        };
        if let Some((url, port)) = target {
            let destination = self.destination(&session, url.clone(), port, false).await?;
            let mut opening = destination.opening(request.page_id.clone())?;
            opening.zoom_factor = current.zoom_factor;
            frame.pages[at] = opening;
            destination.keep(&session, &request.page_id, &self.inner.discovery);
            self.inner.pages.save(&session, frame.clone()).await?;
            let expected = history.filter(|_| destination.reaches(&url));
            let navigation = if let Some(id) = expected {
                page.send("Page.navigateToHistoryEntry", json!({"entryId":id}))
                    .await
                    .map(|_| ())
            } else if reload && destination.reaches(&url) {
                page.send("Page.reload", json!({})).await.map(|_| ())
            } else {
                destination.navigate(page, "load").await
            };
            let result = page
                .finish_navigation(&mut frame.pages[at], navigation, expected)
                .await;
            self.inner.pages.save(&session, frame).await?;
            result?;
        } else {
            page.refresh(&mut frame.pages[at], None).await?;
            self.inner.pages.save(&session, frame).await?;
        }
        let tab = &session.list().pages[at];
        let answer = PreviewPageNavigateResponse {
            page_id: request.page_id,
            address: tab.address.clone(),
            moved_from: moved_from(tab),
            back_depth: tab.back_depth,
            forward_depth: tab.forward_depth,
        };
        Ok(answer)
    }

    /// Updates the tab's zoom. Main applies the value from the committed frame.
    pub async fn zoom(
        &self,
        request: PreviewPageZoomUpdateRequest,
    ) -> Result<PreviewPageZoomUpdateResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let _held = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        frame.pages[at].zoom_factor = request.zoom_factor;
        self.inner.pages.save(&session, frame).await?;
        Ok(PreviewPageZoomUpdateResponse {
            page_id: request.page_id,
            zoom_factor: request.zoom_factor,
        })
    }

    /// Restores a released tab while holding the calling session’s command lock.
    pub(crate) async fn ensure<'a>(
        &self,
        session: &Arc<Session>,
        live: &'a mut LivePages,
        tab: &PreviewPage,
        pin: Option<bool>,
        navigating: bool,
    ) -> Result<&'a Page> {
        let id = &tab.page_id;
        let owner = self.inner.relay.link.transport_id();
        let sandboxed = pin
            .or_else(|| live.get(id).map(|page| page.sandboxed))
            .unwrap_or_else(|| self.inner.browsers.sandboxed());
        let background = if owner.is_none() {
            Some(
                self.inner
                    .browsers
                    .connection(sandboxed, Some(session.id))
                    .await?,
            )
        } else {
            None
        };
        let request = PreviewPageRequest {
            session_id: session.id,
            page_id: id.clone(),
        };
        if let Some(view) = live.get(id)
            && (view.owner != owner
                || view.page.connection.closed()
                || background
                    .as_ref()
                    .is_some_and(|connection| !Arc::ptr_eq(connection, &view.page.connection)))
        {
            self.dispose(&request, view).await?;
            live.remove(id);
        }
        if !live.contains_key(id) {
            let restoring = if navigating || tab.address.as_str() == "about:blank" {
                None
            } else {
                Some(
                    self.destination(
                        session,
                        pages::address(tab.address.as_str())?,
                        tab.dev_server_port,
                        false,
                    )
                    .await?,
                )
            };
            let (page, rejoined) = if let Some(owner) = owner {
                self.desktop(owner).await?;
                self.inner.relay.open(owner, &request).await?
            } else {
                let connection = background.expect("a background browser");
                let reply = connection
                    .call(None, "Target.createTarget", json!({"url":"about:blank"}))
                    .await?;
                let target = field(&reply, "targetId")?.to_owned();
                (connection.attach(target).await?, false)
            };
            page.own_downloads(session);
            self.tool_events(session, &page).await?;
            self.observe(session, id, &page);
            live.insert(
                id.clone(),
                LivePage {
                    page,
                    owner,
                    sandboxed,
                    touched: Instant::now(),
                },
            );
            if owner.is_none() {
                self.inner.release.wake();
            }
            if let Some(destination) = restoring {
                if (!rejoined || destination.url.as_str() != tab.address.as_str())
                    && let Err(error) = destination.navigate(&live[id].page, "load").await
                {
                    self.dispose(&request, &live[id]).await?;
                    live.remove(id);
                    return Err(error);
                }
                destination.keep(session, id, &self.inner.discovery);
            }
        }
        let view = live.get_mut(id).ok_or(Refusal::NoPage)?;
        view.touched = Instant::now();
        Ok(&view.page)
    }

    /// Closes a live target only through the host it came from.
    pub(crate) async fn dispose(
        &self,
        request: &PreviewPageRequest,
        view: &LivePage,
    ) -> Result<()> {
        if let Some(owner) = view.owner {
            if !view.page.connection.closed() && Some(owner) == self.inner.relay.link.transport_id()
            {
                self.inner.relay.close(request).await?;
            }
        } else if !view.page.connection.closed() {
            view.page
                .connection
                .call(
                    None,
                    "Target.closeTarget",
                    json!({"targetId":view.page.target}),
                )
                .await?;
        }
        Ok(())
    }

    fn observe(&self, session: &Arc<Session>, id: &PreviewPageId, page: &Page) {
        let runtime = Arc::downgrade(&self.inner);
        let session = Arc::downgrade(session);
        let id = id.clone();
        let target = page.target.clone();
        let mut changes = page.changes();
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let (Some(runtime), Some(session)) = (runtime.upgrade(), session.upgrade()) else {
                    break;
                };
                let live = session.live.lock().await;
                let Some(view) = live.get(&id).filter(|view| view.page.target == target) else {
                    break;
                };
                changes.borrow_and_update();
                let mut frame = session.list();
                let Ok(at) = pages::index(&frame, &id) else {
                    break;
                };
                if matches!(frame.pages[at].load_state, PreviewPageLoadState::Failed {}) {
                    continue;
                }
                if let Err(error) = view.page.refresh(&mut frame.pages[at], None).await {
                    tracing::debug!(error = error.as_ref(), "Couldn't read the changed page");
                    continue;
                }
                if let Err(error) =
                    async { runtime.pages.visit(view.page.origins().await?).await }.await
                {
                    tracing::warn!(error = error.as_ref(), "Couldn't keep the page's site list");
                }
                if frame != session.list()
                    && let Err(error) = runtime.pages.save(&session, frame).await
                {
                    tracing::warn!(
                        error = error.as_ref(),
                        "Couldn't keep a Preview page change"
                    );
                }
            }
        });
    }
}

struct RunPage<L> {
    browser: Browser<L>,
    session: SessionId,
    id: PreviewPageId,
    sandboxed: bool,
}

impl<L: PageLink + 'static> WorkflowBrowser for Browser<L> {
    fn sandboxed_by_default(&self) -> bool {
        self.inner.browsers.sandboxed()
    }

    fn page(
        &self,
        session: SessionId,
        run: WorkflowRunId,
        sandboxed: bool,
    ) -> Arc<dyn WorkflowPage> {
        Arc::new(RunPage {
            browser: self.clone(),
            session,
            id: PreviewPageId::new(format!("workflow-{run}")).expect("a run id"),
            sandboxed,
        })
    }
}

impl<L: PageLink + 'static> RunPage<L> {
    async fn with<T>(&self, operation: impl AsyncFnOnce(&Page) -> Result<T>) -> Result<T> {
        let session = self.browser.inner.pages.session(self.session).await?;
        let mut live = session.live.lock().await;
        let frame = session.list();
        let at = pages::index(&frame, &self.id)
            .or_else(|_| usize::try_from(frame.active_index.get()))?;
        let page = self
            .browser
            .ensure(
                &session,
                &mut live,
                &frame.pages[at],
                Some(self.sandboxed),
                false,
            )
            .await?;
        operation(page).await
    }
}

impl<L: PageLink + 'static> WorkflowPage for RunPage<L> {
    fn open<'a>(&'a self, url: &'a str, wait: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.browser
                .load(
                    self.session,
                    self.id.clone(),
                    pages::address(url)?,
                    OpenPage::Workflow {
                        wait,
                        sandboxed: self.sandboxed,
                    },
                )
                .await?;
            Ok(())
        })
    }

    fn extract<'a>(
        &'a self,
        selector: &'a str,
        fields: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<Vec<Value>>> {
        Box::pin(async move {
            self.with(async |page| page.extract(selector, fields).await)
                .await
        })
    }

    fn screenshot(&self, full: bool) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move { self.with(async |page| page.screenshot(full).await).await })
    }

    fn act<'a>(&'a self, selector: &'a str, action: PageAction<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.with(async move |page| page.act(selector, action).await)
                .await
        })
    }
}
