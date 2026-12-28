//! The page's service-owned debugger serves every authorized viewer. A remote input borrows
//! the same live-page lock as the session's agents and workflow, including the menu read.

use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::page_host::{
    PreviewPageEdit, PreviewPageEditRequest, PreviewPageMenuReportRequest,
};
use sidekicks_contracts::preview::screencast::{
    PreviewMenuEditResponse, PreviewScreencastAcknowledgeRequest, PreviewScreencastEditRequest,
    PreviewScreencastInputSendRequest, PreviewScreencastInputSendResponse,
    PreviewScreencastSubscribeRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::BoolLiteral;
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Page, Result};
use crate::host::Browser;
use crate::page_link::{PageLink, PageLinkError};
use crate::pages::{self, Refusal};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;

mod frames;
mod input;
pub(crate) mod menu;
pub(crate) use frames::Cast;
pub use frames::Subscription;
pub(crate) use frames::Watching;
pub(crate) use input::DeviceInput;
pub(crate) use menu::Menu;

/// Authenticated channel identity. Neither a caller-supplied device ID nor a replacement
/// connection is entitled to answer a previous viewer's menu.
#[derive(Clone, PartialEq, Eq)]
pub struct Viewer {
    /// The registered machine or linked device.
    pub peer: PeerId,
    /// The key the endpoint proved on this channel.
    pub channel_key: [u8; 32],
    /// The connection carrying the subscription.
    pub transport: u64,
}

/// A menu action is valid only against the same viewer, input and document.
#[derive(Debug, thiserror::Error)]
#[error("The page changed before that could run.")]
pub struct EditRefused;

impl<L: PageLink + 'static> Browser<L> {
    /// Start a viewer on an existing tab, restoring a released one through its normal owner.
    /// A sessionless view must have been opened by this same authenticated peer.
    /// Returns `None` if the request is canceled during setup.
    pub async fn screencast(
        &self,
        viewer: Viewer,
        request: PreviewScreencastSubscribeRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<Subscription>> {
        let result = if let Some(session_id) = request.session_id {
            let session = self.inner.pages.session(session_id).await?;
            let browser = self.clone();
            let stop = cancel.child_token();
            let _cancel_on_drop = stop.clone().drop_guard();
            // The registry can drop the request during a restore write. Once admitted,
            // finish publication or cleanup under the same lock before another tab command.
            tokio::spawn(async move {
                let Some(mut live) = stop.run_until_cancelled(session.live.lock()).await else {
                    return Ok(None);
                };
                let frame = session.list();
                let tab = &frame.pages[pages::index(&frame, &request.page_id)?];
                let link = &browser.inner.relay.link;
                let host = link.page_lifetime(link.transport_id())?;
                if stop.is_cancelled() {
                    return Ok(None);
                }
                let page = browser
                    .ensure(&session, &mut live, tab, None, false, None)
                    .await?;
                if host.is_cancelled() {
                    return Err(Refusal::NoPage.into());
                }
                // Register under the lock too. Dropping a pending subscription removes
                // only its own watcher, even if a replacement has already arrived.
                let subscribe =
                    page.events()
                        .cast
                        .subscribe(viewer, request, host, browser.staging());
                stop.run_until_cancelled(subscribe).await.transpose()
            })
            .await?
        } else {
            let entry = self.inner.data.sign_in(&request.page_id, &viewer).await?;
            let page = entry.lock().await;
            let page = page.as_ref().ok_or(Refusal::NoPage)?;
            let subscribe = page.events().cast.subscribe(
                viewer,
                request,
                page.connection.lifetime(),
                self.staging(),
            );
            cancel.run_until_cancelled(subscribe).await.transpose()
        };
        // Setup may finish while cancellation is waking the subscribing task.
        if cancel.is_cancelled() {
            Ok(None)
        } else {
            result
        }
    }

    /// Return a frame's credit without waiting for a long-running browser tool. A delayed
    /// token from an earlier stream cannot release a new frame.
    pub async fn acknowledge(
        &self,
        viewer: &Viewer,
        request: PreviewScreencastAcknowledgeRequest,
    ) -> Result<()> {
        let events = if let Some(id) = request.session_id {
            let session = self.inner.pages.session(id).await?;
            lock(&session.documents)
                .get(&request.page_id)
                .and_then(Weak::upgrade)
                .ok_or(Refusal::NoPage)?
        } else {
            let entry = self.inner.data.sign_in(&request.page_id, viewer).await?;
            let page = entry.lock().await;
            Arc::clone(page.as_ref().ok_or(Refusal::NoPage)?.events())
        };
        events.cast.acknowledge(viewer, &request.ack_token)
    }

    /// Route input under the tab lock, refusing a replaced or revoked viewer before dispatch.
    pub async fn send_input(
        &self,
        viewer: &Viewer,
        request: PreviewScreencastInputSendRequest,
        cancel: CancellationToken,
    ) -> Result<PreviewScreencastInputSendResponse> {
        self.with_viewer(
            viewer,
            &request.page_id,
            request.session_id,
            async |page, watching, zoom| {
                input::send(
                    page,
                    watching,
                    zoom,
                    &request.page_id,
                    &request.input,
                    cancel,
                )
                .await
            },
        )
        .await
    }

    /// Apply an edit to the original frame once, or report the stale menu.
    pub async fn edit(
        &self,
        viewer: &Viewer,
        request: PreviewScreencastEditRequest,
        cancel: CancellationToken,
    ) -> Result<PreviewMenuEditResponse> {
        let call = PreviewPageEditRequest {
            page_id: request.page_id.clone(),
            message_id: request.message_id,
            edit: request.edit,
        };
        self.with_viewer(
            viewer,
            &request.page_id,
            request.session_id,
            async |page, watching, _| {
                let owner = page.input_owner();
                if cancel.is_cancelled() {
                    return Err(EditRefused.into());
                }
                let menu = owner
                    .take_menu(&watching, &call.message_id)
                    .ok_or(EditRefused)?;
                watching.check()?;
                if let Some(world) = menu.world {
                    world
                        .edit(page, &call.message_id, &call.edit, &watching, &cancel)
                        .await?;
                    return Ok(PreviewMenuEditResponse {
                        applied: BoolLiteral::default(),
                    });
                }
                self.inner
                    .relay
                    .link
                    .call_checked::<PreviewPageEdit>(&call, || {
                        watching.check()?;
                        let stale = owner
                            .device(None)
                            .is_none_or(|last| last.viewer != watching.viewer);
                        if cancel.is_cancelled() || page.connection.closed() || stale {
                            return Err(EditRefused.into());
                        }
                        Ok(())
                    })
                    .await
                    .map_err(edit_failure)
            },
        )
        .await
    }

    /// Native menu events can precede the dispatch reply. Never take the tab lock here.
    pub fn menu(&self, owner: u64, request: PreviewPageMenuReportRequest) {
        if let Some(input) = self.inner.relay.input(owner, &request.page_id) {
            menu::native(&input, request);
        }
    }

    /// Never recreate a target on a delayed response. Re-check the watch after acquiring
    /// the exact session's lock, shared with browser calls.
    pub(crate) async fn with_viewer<T>(
        &self,
        viewer: &Viewer,
        id: &PreviewPageId,
        session_id: Option<SessionId>,
        run: impl AsyncFnOnce(&Page, Arc<Watching>, f64) -> Result<T>,
    ) -> Result<T> {
        if let Some(session_id) = session_id {
            let session = self.inner.pages.session(session_id).await?;
            let live = session.live.lock().await;
            let frame = session.list();
            let tab = &frame.pages[pages::index(&frame, id)?];
            let view = live
                .get(id)
                .filter(|view| view.page.events().available())
                .ok_or(Refusal::NoPage)?;
            let watching = view.page.events().cast.viewer(viewer)?;
            run(&view.page, watching, tab.zoom_factor.get()).await
        } else {
            let entry = self.inner.data.sign_in(id, viewer).await?;
            let page = entry.lock().await;
            let page = page.as_ref().ok_or(Refusal::NoPage)?;
            let watching = page.events().cast.viewer(viewer)?;
            run(page, watching, 1.0).await
        }
    }
}

fn edit_failure(error: PageLinkError) -> sidekicks_workflow::engine::ports::PortError {
    if matches!(&error, PageLinkError::Answered { code: Some(code), .. }
        if code == RefusalCode::PreviewEditRefused.as_str())
    {
        EditRefused.into()
    } else {
        error.into()
    }
}
