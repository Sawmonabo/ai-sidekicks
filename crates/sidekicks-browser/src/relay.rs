//! A native page's debugger belongs to the connection that reported its target. Replies never
//! wait for the session lock held by the command they complete.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::preview::page::{PreviewPageId, PreviewPageRequest};
use sidekicks_contracts::preview::page_host::{
    PreviewDebuggerTargetId, PreviewHiddenView, PreviewPageDebuggerMessageRequest,
    PreviewPageDebuggerSend, PreviewPageTargetReportRequest, PreviewPageViewClose,
    PreviewPageViewCloseRequest, PreviewPageViewOpen,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use crate::cdp::{Connection, Dispatch, Page, Result};
use crate::page_link::{PageLink, PageLinkError};
use crate::tools::Admission;

struct NativeView {
    owner: u64,
    target: PreviewDebuggerTargetId,
    revision: SafeInt<0>,
    hidden_since: Option<Instant>,
    connection: Weak<Connection>,
    held_size: bool,
    input: Weak<crate::input_owner::Owner>,
}

impl Drop for NativeView {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.upgrade() {
            connection.close();
        }
    }
}

/// Routes the native debuggers by unique page id and transport.
pub(crate) struct Relay<L> {
    /// The daemon’s connection to the current page host.
    pub(crate) link: Arc<L>,
    views: Mutex<HashMap<PreviewPageId, NativeView>>,
}

impl<L: PageLink + 'static> Relay<L> {
    /// Binds the relay to the role held by the desktop connection.
    pub(crate) fn new(link: Arc<L>) -> Self {
        Self {
            link,
            views: Mutex::default(),
        }
    }

    /// Read the hidden interval of this exact live view for guarded release.
    pub(crate) fn hidden(
        &self,
        owner: u64,
        id: &PreviewPageId,
        target: &str,
    ) -> Option<(Instant, PreviewHiddenView)> {
        let views = lock(&self.views);
        let view = views
            .get(id)
            .filter(|view| view.owner == owner && view.target.as_str() == target)?;
        Some((
            view.hidden_since?,
            PreviewHiddenView {
                target_id: view.target.clone(),
                revision: view.revision,
            },
        ))
    }

    /// Returns true for a registration. A late visibility change cannot recreate a tab.
    pub(crate) fn target(&self, owner: u64, request: PreviewPageTargetReportRequest) -> bool {
        let mut views = lock(&self.views);
        if self.link.transport_id() != Some(owner) {
            return false;
        }
        if let Some(change) = request.visibility {
            if let Some(view) = views.get_mut(&request.page_id)
                && view.owner == owner
                && view.target == request.target_id
                && change.revision > view.revision
            {
                view.revision = change.revision;
                view.hidden_since = (!change.in_use).then(Instant::now);
            }
            return false;
        }
        views.retain(|_, view| view.owner == owner);
        if views
            .get(&request.page_id)
            .is_some_and(|view| view.target == request.target_id)
        {
            return true;
        }
        views.insert(
            request.page_id,
            NativeView {
                owner,
                target: request.target_id,
                revision: SafeInt::from_usize(0),
                hidden_since: Some(Instant::now()),
                connection: Weak::new(),
                held_size: false,
                input: Weak::new(),
            },
        );
        true
    }

    /// Dispatches the debugger reply even when a page operation is pending.
    pub(crate) fn report(
        &self,
        owner: u64,
        request: &PreviewPageDebuggerMessageRequest,
    ) -> Result<()> {
        let connection = lock(&self.views)
            .get(&request.page_id)
            .filter(|view| view.owner == owner)
            .and_then(|view| view.connection.upgrade());
        // A detached page can still have events queued on main's side.
        if let Some(connection) = connection {
            connection.receive(&request.message)?;
        }
        Ok(())
    }

    /// Route download reports without acquiring the page lock held by the active tool.
    pub(crate) fn input(
        &self,
        owner: u64,
        id: &PreviewPageId,
    ) -> Option<Arc<crate::input_owner::Owner>> {
        lock(&self.views)
            .get(id)
            .filter(|view| view.owner == owner)
            .and_then(|view| view.input.upgrade())
    }

    /// A local event overlapping a relayed action leaves subsequent saves unclaimed.
    pub(crate) fn local_input(&self, owner: u64, id: &PreviewPageId) {
        if let Some(input) = self.input(owner, id) {
            input.local();
        }
    }

    /// Tracks whether the desktop is fitting the requested viewport.
    pub(crate) fn size(&self, owner: u64, id: &PreviewPageId, held: bool) {
        if let Some(view) = lock(&self.views)
            .get_mut(id)
            .filter(|view| view.owner == owner)
        {
            view.held_size = held;
        }
    }

    /// Returns a page and whether its desktop view survived a restart.
    pub(crate) async fn open(
        &self,
        owner: u64,
        request: &PreviewPageRequest,
        admission: Option<&Admission<'_>>,
    ) -> Result<(Page, bool)> {
        let id = request.page_id.clone();
        let existing = lock(&self.views)
            .get(&id)
            .filter(|view| view.owner == owner)
            .map(|view| view.target.clone());
        let rejoined = existing.is_some();
        let target = if let Some(target) = existing {
            target
        } else {
            let dispatch = Dispatch::new(admission);
            let answer = dispatch
                .submit(self.link.call_checked::<PreviewPageViewOpen>(request, || {
                    if self.link.transport_id() != Some(owner) {
                        return Err(PageLinkError::ConnectionClosed.into());
                    }
                    dispatch.accept()
                }))
                .await?;
            if answer.page_id != id {
                return Err("The desktop returned the wrong page.".into());
            }
            let target = answer.target_id.clone();
            if !self.target(owner, answer) {
                return Err(PageLinkError::ConnectionClosed.into());
            }
            target
        };
        let link = Arc::clone(&self.link);
        let connection = Connection::new(
            Box::new(move |message, input_id, check| {
                let link = Arc::clone(&link);
                let page_id = id.clone();
                Box::pin(async move {
                    link.call_checked::<PreviewPageDebuggerSend>(
                        &PreviewPageDebuggerMessageRequest {
                            page_id,
                            input_id,
                            message,
                        },
                        || {
                            if link.transport_id() != Some(owner) {
                                return Err(PageLinkError::ConnectionClosed.into());
                            }
                            check()
                        },
                    )
                    .await?;
                    Ok(())
                })
            }),
            self.link.page_lifetime(Some(owner))?,
        );
        {
            let mut views = lock(&self.views);
            let view = views
                .get_mut(&request.page_id)
                .filter(|view| view.owner == owner && view.target == target)
                .ok_or(PageLinkError::ConnectionClosed)?;
            view.connection = Arc::downgrade(&connection);
        }
        let page = connection.attach(target.as_str().to_owned()).await?;
        let mut views = lock(&self.views);
        let view = views
            .get_mut(&request.page_id)
            .filter(|view| {
                view.owner == owner && view.connection.ptr_eq(&Arc::downgrade(&connection))
            })
            .ok_or(PageLinkError::ConnectionClosed)?;
        view.input = Arc::downgrade(page.input_owner());
        Ok((page, rejoined))
    }

    /// Removes a native target after its view has closed.
    pub(crate) async fn close(
        &self,
        owner: u64,
        request: &PreviewPageRequest,
        admission: Option<&Admission<'_>>,
        expected: Option<&str>,
        if_hidden: Option<PreviewHiddenView>,
    ) -> Result<bool> {
        let target = lock(&self.views)
            .get(&request.page_id)
            .map(|view| view.target.clone());
        if expected.is_some() && expected != target.as_ref().map(PreviewDebuggerTargetId::as_str) {
            return Err(PageLinkError::ConnectionClosed.into());
        }
        let same = |view: Option<&NativeView>| {
            view.map(|view| (view.owner, &view.target)) == target.as_ref().map(|id| (owner, id))
        };
        let dispatch = Dispatch::new(admission);
        let close = PreviewPageViewCloseRequest {
            page: request.clone(),
            if_hidden,
        };
        let answer = dispatch
            .submit(self.link.call_checked::<PreviewPageViewClose>(&close, || {
                if self.link.transport_id() != Some(owner)
                    || !same(lock(&self.views).get(&request.page_id))
                {
                    return Err(PageLinkError::ConnectionClosed.into());
                }
                dispatch.accept()
            }))
            .await?;
        if !answer.closed {
            if close.if_hidden.is_none() {
                return Err(PageLinkError::ConnectionClosed.into());
            }
            return Ok(false);
        }
        let mut views = lock(&self.views);
        if same(views.get(&request.page_id)) {
            views.remove(&request.page_id);
        }
        Ok(true)
    }
}
