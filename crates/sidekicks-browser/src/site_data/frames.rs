//! Persist browser commits independently of the session command lock, favicon and UI refresh.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{Profile, desktop::Host};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::tools::events::Events;

impl<L: PageLink + 'static> Browser<L> {
    /// A busy page operation must not delay storage accounting or miss short-lived frames.
    pub(crate) fn watch_origins(&self, events: &Arc<Events>, mut changes: watch::Receiver<u64>) {
        let events = Arc::clone(events);
        let runtime = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            changes.mark_changed();
            while changes.changed().await.is_ok() {
                let Some(inner) = runtime.upgrade() else {
                    break;
                };
                if !events.snapshots.has_commits() {
                    continue;
                }
                let browser = Browser { inner };
                let mut host = browser.inner.data.owner.lock().await;
                if let Err(error) = browser.collect_commits(&mut host, &events, false).await {
                    tracing::warn!(error = error.as_ref(), "Couldn't keep the page's site list");
                }
            }
        });
    }

    fn documents(&self) -> Vec<Arc<Events>> {
        let mut documents = Vec::new();
        for session in self.inner.pages.loaded() {
            documents.extend(lock(&session.documents).values().filter_map(Weak::upgrade));
        }
        documents
    }

    async fn collect_commits(
        &self,
        host: &mut Host,
        events: &Events,
        reconcile: bool,
    ) -> Result<()> {
        let debugger = events.debugger();
        if let Some((connection, session)) = &debugger {
            events
                .snapshots
                .resolve_origins(connection, session, reconcile)
                .await;
        }
        let visits = events.snapshots.commits();
        if visits.is_empty() {
            return Ok(());
        }
        // The last debugger reference can disappear during the write. Preserve accounting
        // outside the target until SQLite confirms it, without retaining its export rights.
        host.pending.extend(visits.iter().cloned());
        let current = debugger.filter(|_| events.available());
        match (self.inner.relay.link.transport_id(), current) {
            (Some(owner), Some((connection, _)))
                if host.active == Some(owner)
                    && matches!(&connection.profile, Profile::Desktop) =>
            {
                self.inner
                    .pages
                    .visit(Some(&Profile::Desktop), &visits)
                    .await?;
            }
            (None, Some((connection, _))) if !matches!(&connection.profile, Profile::Desktop) => {
                self.inner.browsers.visit(&connection, &visits).await?;
            }
            _ => self.inner.pages.visit(None, &visits).await?,
        }
        events.snapshots.persisted(&visits);
        for visit in visits {
            host.pending.remove(&visit);
        }
        Ok(())
    }

    /// A save or clear can race a pending observer. Drain the same journal under the owner lock.
    pub(super) async fn reconcile_frames(&self, host: &mut Host) -> Result<()> {
        for events in self.documents() {
            self.collect_commits(host, &events, true).await?;
        }
        if !host.pending.is_empty() {
            let visits = host.pending.iter().cloned().collect::<Vec<_>>();
            self.inner.pages.visit(None, &visits).await?;
            host.pending.clear();
        }
        Ok(())
    }

    /// A superseded host can still have live documents writing to its old partitions.
    pub(super) fn retain_open(&self, host: &mut Host, cleared: &HashSet<&str>) {
        for events in self.documents() {
            if events.debugger().is_some() {
                events.snapshots.retain_open(cleared);
                host.pending.extend(events.snapshots.commits());
            }
        }
    }
}
