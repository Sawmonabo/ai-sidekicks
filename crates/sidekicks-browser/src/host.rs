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
use url::Url;

use crate::cdp::{Page, Result};
use crate::dev_servers::{Discovery, Tracked, moved_from};
use crate::headless::{Browsers, Launch};
use crate::page_link::PageLink;
use crate::pages::{self, LivePage, Refusal, Session, Store};
use crate::relay::Relay;
use crate::tools::Admission;

mod targets;
pub(crate) mod viewport;

/// A machine's Preview pages and their native and headless hosts.
pub struct Browser<L> {
    /// Runtime shared across all handles, including workflow pages.
    pub(crate) inner: Arc<Runtime<L>>,
}

/// One set of page services per machine.
pub(crate) struct Runtime<L> {
    /// One listener scan across project views and open browser pages.
    pub(crate) discovery: Discovery,
    /// Browser memory pressure and idle release.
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

/// The page handles protected by the session's command lock.
pub(crate) type LivePages = HashMap<PreviewPageId, LivePage>;

/// Which caller owns a navigation and how it handles a failed page.
#[derive(Clone, Copy)]
pub(crate) enum OpenPage<'a> {
    /// The pane displays a failed tab with its own retry action.
    Preview(Option<Port>),
    /// An agent waits for the load event and receives a navigation failure directly.
    Tool(&'a Admission<'a>),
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
            launch.spawner.clone(),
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

    /// Start the idle timer and give the daemon ownership of the final profile close.
    pub fn start_retirement(&self) -> tokio::task::JoinHandle<Result<()>> {
        let browser = self.clone();
        tokio::spawn(async move { browser.inner.browsers.retire(&browser).await })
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
        if !self.inner.relay.target(owner, request) {
            return Ok(());
        }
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
        let (page, mut frame, at) = self
            .restore_for_update(&session, &mut live, page_id, None)
            .await?;
        self.selection_changed(session.id);
        page.commands(None)
            .refresh(&mut frame.pages[at], None)
            .await?;
        self.inner.pages.save(&session, frame, None).await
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
        // The opening is already committed. A failed cleanup must not make a retry open it twice.
        let released_page_id = match self.release_one(Some(&page.page_id)).await {
            Ok((released, _)) => released,
            Err(error) => {
                tracing::warn!(
                    error = error.as_ref(),
                    "Couldn't release an inactive browser page"
                );
                None
            }
        };
        Ok(PreviewPageOpenResponse {
            moved_from: moved_from(&page),
            page_id: page.page_id,
            address: page.address,
            released_page_id,
        })
    }

    /// Adds an agent's empty tab, whose internal blank page is never taken as a user address.
    pub(crate) async fn blank(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        id: PreviewPageId,
        admission: &Admission<'_>,
    ) -> Result<()> {
        let mut frame = session.list();
        let mut tab = pages::opening(id, Url::parse("about:blank")?)?;
        tab.load_state = PreviewPageLoadState::Loaded {};
        let prepared = self
            .prepare(session, live, &tab, None, true, Some(admission))
            .await?;
        let id = tab.page_id.clone();
        frame.active_index = pages::active(Some(frame.pages.len()));
        frame.pages.push(tab);
        if let Err(error) = self.inner.pages.save(session, frame, None).await {
            self.discard(session, &id, prepared).await;
            return Err(error);
        }
        self.publish(session, live, &id, prepared)?;
        self.selection_changed(session.id);
        Ok(())
    }

    /// Reuses the named tab or opens it on this host.
    pub(crate) async fn load(
        &self,
        session_id: SessionId,
        id: PreviewPageId,
        url: Url,
        source: OpenPage<'_>,
    ) -> Result<PreviewPage> {
        let session = self.inner.pages.session(session_id).await?;
        let mut live = session.live.lock().await;
        self.load_held(&session, &mut live, id, url, source).await
    }

    /// Load a page without relinquishing the approved tab selection.
    pub(crate) async fn load_held(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        id: PreviewPageId,
        url: Url,
        source: OpenPage<'_>,
    ) -> Result<PreviewPage> {
        let (wait, sandboxed, server) = match source {
            OpenPage::Preview(server) => ("load", None, server),
            OpenPage::Tool(_) => ("load", None, None),
            OpenPage::Workflow { wait, sandboxed } => (wait, Some(sandboxed), None),
        };
        let mut frame = session.list();
        let destination = self
            .destination(session, url, server, server.is_some())
            .await?;
        let admission = if let OpenPage::Tool(admission) = source {
            admission.check()?;
            Some(admission)
        } else {
            None
        };
        let opening = destination.opening(id.clone())?;
        let existing = frame.pages.iter().position(|page| page.page_id == id);
        let at = if let Some(at) = existing {
            pages::replace(&mut frame.pages[at], opening);
            at
        } else {
            frame.pages.push(opening);
            frame.pages.len() - 1
        };
        frame.active_index = pages::active(Some(at));
        let prepared = self
            .prepare(session, live, &frame.pages[at], sandboxed, true, admission)
            .await?;
        if let Some(admission) = admission
            && let Err(expired) = admission.check()
        {
            self.discard(session, &id, prepared).await;
            return Err(expired);
        }
        if let Err(error) = self
            .inner
            .pages
            .save(
                session,
                frame.clone(),
                Some((&id, &destination, &self.inner.discovery)),
            )
            .await
        {
            self.discard(session, &id, prepared).await;
            return Err(error);
        }
        self.selection_changed(session.id);
        let page = targets::opening_page(live, &id, prepared.as_ref())?;
        let result = async {
            let _action = if matches!(source, OpenPage::Preview(_)) {
                None
            } else {
                Some(page.begin_action(None).await?)
            };
            let commands = page.commands(None);
            let navigation = destination.navigate(&commands, wait).await;
            commands
                .finish_navigation(&mut frame.pages[at], navigation, None)
                .await
        }
        .await;
        if result.is_err() && admission.is_some() {
            self.discard(session, &id, prepared).await;
        } else {
            self.publish(session, live, &id, prepared)?;
        }
        self.inner.pages.save(session, frame, None).await?;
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
        self.activate_held(&session, &mut live, request, None).await
    }

    /// Select the tab named under the same command lock.
    pub(crate) async fn activate_held(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        request: PreviewPageRequest,
        admission: Option<&Admission<'_>>,
    ) -> Result<PreviewPageActivateResponse> {
        let (page, mut frame, at) = self
            .restore_for_update(session, live, &request.page_id, admission)
            .await?;
        page.commands(admission)
            .send("Page.bringToFront", json!({}))
            .await?;
        if frame.pages[at].released
            || !matches!(frame.pages[at].load_state, PreviewPageLoadState::Failed {})
        {
            page.commands(None)
                .refresh(&mut frame.pages[at], None)
                .await?;
        }
        frame.active_index = pages::active(Some(at));
        self.inner.pages.save(session, frame, None).await?;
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
        self.close_tab_held(&session, &mut live, request, stopped, None)
            .await
    }

    /// Close the tab named under the same command lock.
    pub(crate) async fn close_tab_held(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        request: PreviewPageRequest,
        stopped: Option<Tracked>,
        admission: Option<&Admission<'_>>,
    ) -> Result<PreviewPageCloseResponse> {
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        if stopped.is_some_and(|endpoint| !session.servers.stopped(&frame.pages[at], endpoint)) {
            return Ok(PreviewPageCloseResponse {
                closed: BoolLiteral,
            });
        }
        let owner = self.inner.relay.link.transport_id();
        if admission.is_some()
            && live
                .get(&request.page_id)
                .is_some_and(|view| view.owner != owner || view.page.connection.closed())
        {
            return Err(crate::tools::Expired.into());
        }
        let mut pending = admission;
        if let Some(view) = live
            .get(&request.page_id)
            .filter(|view| view.owner.is_none())
        {
            self.dispose(&request, view, pending.take()).await?;
        }
        // A surviving desktop view can rejoin before its old session handle is replaced.
        if let Some(owner) = owner {
            let target = live
                .get(&request.page_id)
                .filter(|view| view.owner == Some(owner))
                .map(|view| view.page.target.as_str());
            self.inner
                .relay
                .close(owner, &request, pending.take(), target, None)
                .await?;
        }
        if let Some(admission) = pending {
            admission.check()?;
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
        self.inner.pages.save(session, frame, None).await?;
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
        self.inner.pages.save(&session, frame, None).await?;
        Ok(PreviewPageReorderResponse { page_ids })
    }

    /// Applies a navigation to one page.
    pub async fn navigate(
        &self,
        request: PreviewPageNavigateRequest,
    ) -> Result<PreviewPageNavigateResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let mut live = session.live.lock().await;
        self.navigate_held(&session, &mut live, request, None).await
    }

    /// Keep the same selected tab through history and address resolution.
    pub(crate) async fn navigate_held(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        request: PreviewPageNavigateRequest,
        admission: Option<&Admission<'_>>,
    ) -> Result<PreviewPageNavigateResponse> {
        let id = &request.page_id;
        let mut frame = session.list();
        let at = pages::index(&frame, id)?;
        let current = &frame.pages[at];
        let (url, port, history) = match &request.to {
            PreviewNavigationTarget::Address { address } => {
                let (url, port) = pages::location(current, address.as_str())?;
                (url, port, None)
            }
            PreviewNavigationTarget::Reload {} if current.address.as_str() != "about:blank" => (
                pages::address(current.address.as_str())?,
                current.dev_server_port,
                None,
            ),
            PreviewNavigationTarget::Back {}
            | PreviewNavigationTarget::Forward {}
            | PreviewNavigationTarget::Reload {} => {
                let page = self
                    .ensure(session, live, current, None, false, admission)
                    .await?;
                frame = session.list();
                if matches!(request.to, PreviewNavigationTarget::Reload {}) {
                    page.commands(None)
                        .refresh(&mut frame.pages[at], None)
                        .await?;
                    self.inner.pages.save(session, frame, None).await?;
                    return Ok(navigation_response(&session.list().pages[at]));
                }
                if let Some(admission) = admission {
                    admission.check_document(page, &frame.pages[at])?;
                }
                let offset = if matches!(request.to, PreviewNavigationTarget::Back {}) {
                    -1
                } else {
                    1
                };
                let (entry, url, port) = page.commands(admission).history(offset).await?;
                (url, port, Some(entry))
            }
        };
        let destination = self.destination(session, url.clone(), port, false).await?;
        // History already has its restored document. A typed address or reload
        // must not first navigate a released tab to its old address.
        let prepared = if history.is_none() {
            if let Some(admission) = admission {
                admission.check()?;
            }
            self.prepare(session, live, &frame.pages[at], None, true, admission)
                .await?
        } else {
            None
        };
        let mut committed = false;
        let result: Result<()> = async {
            let page = targets::opening_page(live, id, prepared.as_ref())?;
            let _action = if let Some(admission) = admission {
                admission.check()?;
                Some(page.begin_action(Some(admission)).await?)
            } else {
                None
            };
            let current = &frame.pages[at];
            let replacement = Some((id, &destination, &self.inner.discovery));
            if matches!(request.to, PreviewNavigationTarget::Reload {})
                && !current.released
                && destination.reaches(&url)
                && crate::tools::events::Document::ready(current, Some(&page.events().document()))
            {
                // Page.reload only acknowledges the request. Keep the committed history
                // until the main frame changes, including when a before-unload cancels it.
                page.commands(admission)
                    .send("Page.reload", json!({}))
                    .await?;
                if destination.routed() {
                    self.inner.pages.save(session, frame, replacement).await?;
                }
                return Ok(());
            }
            pages::replace(&mut frame.pages[at], destination.opening(id.clone())?);
            if let Some(admission) = admission {
                admission.check()?;
            }
            self.inner
                .pages
                .save(session, frame.clone(), replacement)
                .await?;
            committed = true;
            self.selection_changed(session.id);
            let page = page.commands(None);
            let expected = history.filter(|_| destination.reaches(&url));
            let navigation = if let Some(entry) = expected {
                page.send("Page.navigateToHistoryEntry", json!({"entryId":entry}))
                    .await
                    .map(|_| ())
            } else {
                destination.navigate(&page, "load").await
            };
            let result = page
                .finish_navigation(&mut frame.pages[at], navigation, expected)
                .await;
            self.inner.pages.save(session, frame, None).await?;
            result
        }
        .await;
        // A failed load after the first save belongs to the committed tab and can be retried.
        if committed || result.is_ok() {
            self.publish(session, live, id, prepared)?;
        } else {
            self.discard(session, id, prepared).await;
        }
        result?;
        Ok(navigation_response(&session.list().pages[at]))
    }

    /// Updates the tab's zoom. Main applies the value from the committed frame.
    pub async fn zoom(
        &self,
        request: PreviewPageZoomUpdateRequest,
    ) -> Result<PreviewPageZoomUpdateResponse> {
        let session = self.inner.pages.session(request.session_id).await?;
        let live = session.live.lock().await;
        let mut frame = session.list();
        let at = pages::index(&frame, &request.page_id)?;
        let previous = frame.pages[at].zoom_factor;
        let page = live
            .get(&request.page_id)
            .filter(|view| !view.page.connection.closed());
        if let Some(view) = page {
            view.page.commands(None).zoom(request.zoom_factor).await?;
        }
        frame.pages[at].zoom_factor = request.zoom_factor;
        if let Err(error) = self.inner.pages.save(&session, frame, None).await {
            if let Some(view) = page
                && let Err(restore) = view.page.commands(None).zoom(previous).await
            {
                tracing::warn!(error = restore.as_ref(), "Couldn't restore the page zoom");
            }
            return Err(error);
        }
        Ok(PreviewPageZoomUpdateResponse {
            page_id: request.page_id,
            zoom_factor: request.zoom_factor,
        })
    }

    fn observe(
        &self,
        session: &Arc<Session>,
        id: &PreviewPageId,
        page: &Page,
        mut changes: watch::Receiver<u64>,
    ) {
        let runtime = Arc::downgrade(&self.inner);
        let session = Arc::downgrade(session);
        let id = id.clone();
        let events = Arc::downgrade(page.events());
        tokio::spawn(async move {
            let mut detached = 0;
            changes.mark_changed();
            while changes.changed().await.is_ok() {
                let (Some(runtime), Some(session)) = (runtime.upgrade(), session.upgrade()) else {
                    break;
                };
                let live = session.live.lock().await;
                let Some(view) = live
                    .get(&id)
                    .filter(|view| events.ptr_eq(&Arc::downgrade(view.page.events())))
                else {
                    break;
                };
                let generation = *changes.borrow_and_update();
                let mut frame = session.list();
                let Ok(at) = pages::index(&frame, &id) else {
                    break;
                };
                if generation != detached {
                    detached = generation;
                    if let Err(error) = view.page.events().cast.configure(true).await {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't restore the Preview stream"
                        );
                        view.page.events().cast.end();
                    }
                    if let Err(error) = view
                        .page
                        .commands(None)
                        .prepare_display(frame.pages[at].zoom_factor)
                        .await
                    {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't restore page settings after a debugger disconnected"
                        );
                    }
                }
                let previous = frame.pages[at].load_state;
                if matches!(previous, PreviewPageLoadState::Failed {}) {
                    continue;
                }
                if let Err(error) = view
                    .page
                    .commands(None)
                    .refresh(&mut frame.pages[at], None)
                    .await
                {
                    tracing::debug!(error = error.as_ref(), "Couldn't read the changed page");
                    continue;
                }
                view.page.refresh_icon(&mut frame.pages[at]).await;
                if frame != session.list() {
                    // A registration arriving during loading was not yet available to the
                    // agent. Re-list after the active tab's committed readiness changes.
                    let readiness_changed = frame.active_index == pages::active(Some(at))
                        && matches!(previous, PreviewPageLoadState::Loaded {})
                            != matches!(
                                frame.pages[at].load_state,
                                PreviewPageLoadState::Loaded {}
                            );
                    if let Err(error) = runtime.pages.save(&session, frame, None).await {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't keep a Preview page change"
                        );
                    } else if readiness_changed {
                        view.page.events().readiness_changed();
                    }
                }
            }
        });
    }
}

fn navigation_response(tab: &PreviewPage) -> PreviewPageNavigateResponse {
    PreviewPageNavigateResponse {
        page_id: tab.page_id.clone(),
        address: tab.address.clone(),
        moved_from: moved_from(tab),
        back_depth: tab.back_depth,
        forward_depth: tab.forward_depth,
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
        let at = pages::index(&frame, &self.id)?;
        let page = self
            .browser
            .ensure(
                &session,
                &mut live,
                &frame.pages[at],
                Some(self.sandboxed),
                false,
                None,
            )
            .await?;
        let _step = page.begin_action(None).await?;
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
