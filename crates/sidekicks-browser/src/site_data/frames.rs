//! Persist browser commits independently of the session command lock, favicon and UI refresh.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{Profile, Visit, desktop::Host};
use crate::cdp::{Connection, Result};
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
                let host = browser.inner.data.owner.lock().await;
                if !events.available() {
                    break;
                }
                if let Err(error) = browser.collect_commits(&host, &events, false).await {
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

    async fn collect_commits(&self, host: &Host, events: &Events, reconcile: bool) -> Result<()> {
        let Some((connection, session)) = events.debugger() else {
            return Ok(());
        };
        let visits = events
            .snapshots
            .origins(&connection, session, reconcile)
            .await?;
        if events.available() {
            self.publish_visits(host, &connection, visits).await?;
        }
        Ok(())
    }

    async fn publish_visits(
        &self,
        host: &Host,
        connection: &Arc<Connection>,
        visits: Vec<Visit>,
    ) -> Result<()> {
        if visits.is_empty() {
            return Ok(());
        }
        match self.inner.relay.link.transport_id() {
            Some(owner)
                if host.active == Some(owner)
                    && matches!(&connection.profile, Profile::Desktop) =>
            {
                self.inner.pages.visit(&Profile::Desktop, visits).await?;
            }
            None if !matches!(&connection.profile, Profile::Desktop) => {
                self.inner.browsers.visit(connection, visits).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A save or clear can race a pending observer. Drain the same journal while holding authority.
    pub(super) async fn reconcile_frames(&self, host: &Host) -> Result<()> {
        for events in self.documents() {
            self.collect_commits(host, &events, true).await?;
        }
        Ok(())
    }

    /// A cleared live document can immediately write again without any navigation event.
    /// Keep only its current keys, excluding historical partitions and closed frames.
    pub(super) async fn retain_open(&self, host: &Host, cleared: &HashSet<&str>) -> Result<()> {
        for events in self.documents() {
            if let Some((connection, _)) = events.debugger() {
                let visits = events
                    .snapshots
                    .live_origins()
                    .into_iter()
                    .filter(|visit| cleared.contains(visit.origin.as_str()))
                    .collect();
                self.publish_visits(host, &connection, visits).await?;
            }
        }
        Ok(())
    }
}
