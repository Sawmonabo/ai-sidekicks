//! While browser pages exist, release the oldest unattended one under memory pressure.
//! Never wait on a page in use by an agent, workflow or live Preview operation.

use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::preview::page::{PreviewPageId, PreviewPageRequest};
use sidekicks_contracts::preview::page_host::PreviewHiddenView;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{LivePage, Session, index};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;

const INTERVAL: Duration = Duration::from_millis(1500);
const UNSEEN: Duration = Duration::from_secs(600);

/// A dormant release loop shared by the desktop and both background modes.
pub(crate) struct Release {
    headroom: u64,
    last: Mutex<Option<Instant>>,
    awake: Notify,
    stop: CancellationToken,
}

impl Release {
    /// Waits for the first live page before reading the system.
    pub(crate) fn new(headroom: u64, stop: CancellationToken) -> Self {
        Self {
            headroom,
            last: Mutex::default(),
            awake: Notify::new(),
            stop,
        }
    }

    /// Starts reading when a tab is first attached.
    pub(crate) fn wake(&self) {
        self.awake.notify_one();
    }
}

struct Candidate {
    session: Arc<Session>,
    id: PreviewPageId,
    state: Unattended,
}

#[derive(PartialEq, Eq)]
struct Unattended {
    touched: Instant,
    closed: bool,
    hidden: Option<PreviewHiddenView>,
}

impl<L: PageLink + 'static> Browser<L> {
    // The session header follows the catalog even with the pane closed. Only
    // the owner of the actual target can say whether it is still on screen.
    fn unattended(&self, id: &PreviewPageId, view: &LivePage) -> Option<Unattended> {
        if view.page.events().cast.active() {
            return None;
        }
        let mut touched = view.touched;
        let closed = view.page.connection.closed();
        let hidden = if let Some(owner) = view.owner
            && (!closed || self.inner.relay.link.transport_id() == Some(owner))
        {
            let (since, hidden) = self.inner.relay.hidden(owner, id, &view.page.target)?;
            touched = touched.max(since);
            Some(hidden)
        } else {
            None
        };
        Some(Unattended {
            touched,
            closed,
            hidden,
        })
    }

    /// Performs one bounded memory read per interval only while an unattended page exists.
    pub(crate) fn release_inactive_pages(&self) {
        let browser = self.clone();
        tokio::spawn(async move {
            let release = &browser.inner.release;
            let mut running = false;
            loop {
                tokio::select! {
                    ()=release.stop.cancelled()=>break,
                    ()=release.awake.notified(),if !running=>{running=true;continue;},
                    ()=tokio::time::sleep(INTERVAL),if running=>{}
                }
                match browser.release_one(None).await {
                    Ok((_, active)) => running = active,
                    Err(error) => tracing::warn!(
                        error = error.as_ref(),
                        "Couldn't release an inactive browser page"
                    ),
                }
            }
        });
    }

    /// Releases at most one page and returns whether the timer still needs to run.
    pub(crate) async fn release_one(
        &self,
        except: Option<&PreviewPageId>,
    ) -> Result<(Option<PreviewPageId>, bool)> {
        let mut last = self.inner.release.last.lock().await;
        if last.is_some_and(|time| time.elapsed() < INTERVAL) {
            return Ok((None, true));
        }
        let mut oldest: Option<Candidate> = None;
        let mut active = false;
        for session in self.inner.pages.loaded() {
            let Ok(live) = session.live.try_lock() else {
                active = true;
                continue;
            };
            for (id, page) in live.iter() {
                active = true;
                if Some(id) == except {
                    continue;
                }
                let Some(state) = self.unattended(id, page) else {
                    continue;
                };
                if oldest.as_ref().is_none_or(|other| {
                    (!state.closed, state.touched) < (!other.state.closed, other.state.touched)
                }) {
                    oldest = Some(Candidate {
                        session: Arc::clone(&session),
                        id: id.clone(),
                        state,
                    });
                }
            }
        }
        let Some(candidate) = oldest else {
            return Ok((None, active));
        };
        if !candidate.state.closed
            && candidate.state.touched.elapsed() < UNSEEN
            && tokio::task::spawn_blocking(sidekicks_platforms::available_memory).await??
                >= self.inner.release.headroom
        {
            return Ok((None, true));
        }
        let session = &candidate.session;
        let Ok(mut live) = session.live.try_lock() else {
            return Ok((None, true));
        };
        let Some(view) = live
            .get(&candidate.id)
            .filter(|view| self.unattended(&candidate.id, view).as_ref() == Some(&candidate.state))
        else {
            return Ok((None, true));
        };
        let mut frame = session.list();
        let at = index(&frame, &candidate.id)?;
        let request = PreviewPageRequest {
            session_id: session.id,
            page_id: candidate.id.clone(),
        };
        if let (Some(owner), Some(hidden)) = (view.owner, candidate.state.hidden) {
            if !self
                .inner
                .relay
                .close(owner, &request, None, Some(&view.page.target), Some(hidden))
                .await?
            {
                return Ok((None, true));
            }
        } else {
            self.dispose(&request, view, None).await?;
        }
        live.remove(&candidate.id);
        frame.pages[at].released = true;
        self.inner.pages.save(session, frame, None).await?;
        *last = Some(Instant::now());
        Ok((Some(candidate.id), true))
    }
}
