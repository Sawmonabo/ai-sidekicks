//! Attach and verify a browser target before exposing it to another tool call.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::preview::page::{
    PreviewPage, PreviewPageId, PreviewPageListFrame, PreviewPageLoadState, PreviewPageRequest,
};
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;
use url::Url;

use super::{Browser, LivePages};
use crate::cdp::{Commands, Page, Result, field};
use crate::page_link::PageLink;
use crate::pages::{self, LivePage, Refusal, Session};
use crate::tools::{Admission, Expired};

/// Only a newly created target belongs to this operation on failure.
pub(super) struct Prepared {
    view: LivePage,
    changes: tokio::sync::watch::Receiver<u64>,
    rejoined: bool,
}

/// Use a private target when opening a page, or the existing live tab when reusing one.
pub(super) fn opening_page<'a>(
    live: &'a LivePages,
    id: &PreviewPageId,
    prepared: Option<&'a Prepared>,
) -> Result<&'a Page> {
    let view = prepared
        .map(|prepared| &prepared.view)
        .or_else(|| live.get(id))
        .ok_or(Refusal::NoPage)?;
    Ok(&view.page)
}

impl<L: PageLink + 'static> Browser<L> {
    /// Restoration can commit a new address and load state before the caller updates selection.
    pub(super) async fn restore_for_update<'a>(
        &self,
        session: &Arc<Session>,
        live: &'a mut LivePages,
        id: &PreviewPageId,
        admission: Option<&Admission<'_>>,
    ) -> Result<(&'a Page, PreviewPageListFrame, usize)> {
        let (tab, at) = {
            let frame = session.updates.borrow();
            let at = pages::index(&frame, id)?;
            (frame.pages[at].clone(), at)
        };
        let page = self
            .ensure(session, live, &tab, None, false, admission)
            .await?;
        Ok((page, session.list(), at))
    }

    /// Restore a released tab while holding the calling session's command lock.
    pub(crate) async fn ensure<'a>(
        &self,
        session: &Arc<Session>,
        live: &'a mut LivePages,
        tab: &PreviewPage,
        pin: Option<bool>,
        navigating: bool,
        admission: Option<&Admission<'_>>,
    ) -> Result<&'a Page> {
        let prepared = self
            .prepare(session, live, tab, pin, navigating, admission)
            .await?;
        self.publish(session, live, &tab.page_id, prepared)
    }

    /// Keep an opening target private through any remaining admission waits.
    pub(super) async fn prepare(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        tab: &PreviewPage,
        pin: Option<bool>,
        navigating: bool,
        admission: Option<&Admission<'_>>,
    ) -> Result<Option<Prepared>> {
        session.check_active()?;
        let id = &tab.page_id;
        let owner = self.inner.relay.link.transport_id();
        let lifetime = self.inner.relay.link.page_lifetime(owner)?;
        let sandboxed = pin
            .or_else(|| live.get(id).map(|page| page.sandboxed))
            .unwrap_or_else(|| self.inner.browsers.sandboxed());
        // A background page can outlive a desktop round trip and still have owner=None.
        // Retire its old document before reseeding the sandbox or reusing its target.
        if admission.is_none() {
            self.retire_stale(session, live, id).await?;
        }
        let background = if owner.is_none() {
            Some(
                self.inner
                    .browsers
                    .connection(sandboxed, Some(session.id), &lifetime)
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
                || !view.page.events().available()
                || background
                    .as_ref()
                    .is_some_and(|connection| !Arc::ptr_eq(connection, &view.page.connection)))
        {
            if admission.is_some() {
                return Err(Expired.into());
            }
            self.dispose(&request, view, None).await?;
            live.remove(id);
        }
        if live.contains_key(id) {
            session.network.reconcile(live).await?;
            return Ok(None);
        }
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
        let observers = self.tool_events(session, lifetime);
        let (page, rejoined, partition) = if let Some(owner) = owner {
            let partition = self.desktop(owner).await?;
            let (page, rejoined) = self
                .inner
                .relay
                .open(owner, &request, admission, Some(observers))
                .await?;
            (page, rejoined, Some(partition))
        } else {
            let connection = background.expect("a background browser");
            let reply = connection
                .call_checked(
                    None,
                    "Target.createTarget",
                    json!({"url":"about:blank"}),
                    admission,
                    || Ok(()),
                )
                .await?;
            let target = field(&reply, "targetId")?.to_owned();
            let mut page = connection.attach(target, Some(observers)).await?;
            page.headless = Some(super::viewport::Headless::default());
            (page, false, None)
        };
        // Observe commits before navigation. Publication can wait for a complete page load.
        let changes = page.changes();
        self.watch_origins(page.events(), changes.clone(), partition);
        let prepared = Prepared {
            changes,
            view: LivePage {
                _route: session.servers.attach(id),
                page,
                owner,
                sandboxed,
                touched: Instant::now(),
            },
            rejoined,
        };
        let ready = async {
            let page = &prepared.view.page;
            page.input_owner()
                .files
                .attach(self.staging(), Some(session.id), id);
            page.commands(admission)
                .prepare_display(tab.zoom_factor)
                .await?;
            page.events()
                .initialize(&page.connection, &page.session)
                .await?;
            let navigation = restoring.as_ref().filter(|destination| {
                !rejoined || destination.url.as_str() != tab.address.as_str()
            });
            if let Some(destination) = navigation {
                destination
                    .navigate(&page.commands(admission), "load")
                    .await?;
            }
            if !navigating && let Some(admission) = admission {
                admission.restored(page);
                let (history, current) = page
                    .commands(Some(admission))
                    .navigation_history(None)
                    .await?;
                let address = Url::parse(field(&history["entries"][current], "url")?)?;
                if pages::public_address(address)? != tab.address {
                    return Err(Expired.into());
                }
                admission.check()?;
            }
            // A viewer may never activate this tab. Commit a restored route or the
            // new document that supersedes a failure before the observer starts.
            let retried =
                navigation.is_some() && matches!(tab.load_state, PreviewPageLoadState::Failed {});
            if let Some(destination) = restoring
                .as_ref()
                .filter(|destination| destination.routed() || retried)
            {
                let mut frame = session.list();
                let at = pages::index(&frame, id)?;
                page.commands(admission)
                    .refresh_restored(&mut frame.pages[at], navigation.is_some())
                    .await?;
                self.inner
                    .pages
                    .save(
                        session,
                        frame,
                        Some((id, destination, &self.inner.discovery)),
                    )
                    .await?;
            }
            Ok::<(), sidekicks_workflow::engine::ports::PortError>(())
        }
        .await;
        if let Err(error) = ready {
            self.discard(session, id, Some(prepared)).await;
            return Err(error);
        }
        Ok(Some(prepared))
    }

    /// Make this target visible only after successful preparation.
    pub(super) fn publish<'a>(
        &self,
        session: &Arc<Session>,
        live: &'a mut LivePages,
        id: &PreviewPageId,
        prepared: Option<Prepared>,
    ) -> Result<&'a Page> {
        if let Some(prepared) = prepared {
            let page = &prepared.view.page;
            self.observe(session, id, page, prepared.changes);
            {
                let mut documents = lock(&session.documents);
                documents.retain(|_, events| events.strong_count() > 0);
                documents.insert(id.clone(), Arc::downgrade(page.events()));
            }
            self.inner.release.wake();
            live.insert(id.clone(), prepared.view);
        }
        let view = live.get_mut(id).ok_or(Refusal::NoPage)?;
        view.touched = Instant::now();
        Ok(&view.page)
    }

    /// A canceled preparation must not close an existing desktop view.
    pub(super) async fn discard(
        &self,
        session: &Session,
        id: &PreviewPageId,
        prepared: Option<Prepared>,
    ) {
        if let Some(prepared) = prepared
            && !prepared.rejoined
        {
            let request = PreviewPageRequest {
                session_id: session.id,
                page_id: id.clone(),
            };
            if let Err(error) = self.dispose(&request, &prepared.view, None).await {
                tracing::warn!(
                    error = error.as_ref(),
                    "Couldn't close a prepared browser tab"
                );
            }
        }
    }

    /// A previous host's handle can remain after its pending calls expire.
    /// Only the old handle is retired, under the same lock as replacement.
    pub(crate) async fn retire_stale(
        &self,
        session: &Session,
        live: &mut LivePages,
        id: &PreviewPageId,
    ) -> Result<()> {
        if let Some(view) = live.get(id)
            && !view.page.events().available()
        {
            let request = PreviewPageRequest {
                session_id: session.id,
                page_id: id.clone(),
            };
            self.dispose(&request, view, None).await?;
            live.remove(id);
        }
        Ok(())
    }

    /// Closes a live target only through the host it came from.
    pub(crate) async fn dispose(
        &self,
        request: &PreviewPageRequest,
        view: &LivePage,
        admission: Option<&Admission<'_>>,
    ) -> Result<()> {
        crate::choosers::picker::release(&view.page).await;
        if let Some(owner) = view.owner {
            if !view.page.connection.closed() && Some(owner) == self.inner.relay.link.transport_id()
            {
                self.inner
                    .relay
                    .close(owner, request, admission, Some(&view.page.target), None)
                    .await?;
            }
        } else if !view.page.connection.closed() {
            view.page
                .connection
                .call_checked(
                    None,
                    "Target.closeTarget",
                    json!({"targetId":view.page.target}),
                    admission,
                    || Ok(()),
                )
                .await?;
        }
        Ok(())
    }
}

impl Commands<'_> {
    /// Reattaching a failed tab can expose its blank document without retrying the load.
    pub(super) async fn refresh_restored(
        &self,
        tab: &mut PreviewPage,
        navigated: bool,
    ) -> Result<()> {
        if !navigated && matches!(tab.load_state, PreviewPageLoadState::Failed {}) {
            tab.released = false;
            return Ok(());
        }
        self.refresh(tab, None).await
    }
}
