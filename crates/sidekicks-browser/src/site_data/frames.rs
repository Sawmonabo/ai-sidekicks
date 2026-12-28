//! Storage observations start before publication and survive through the last durable write.
//! Only the session's published document directory offers tool and screencast access.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{Profile, VisitSource, desktop::Host};
use crate::cdp::{Connection, Result};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::snapshot::Snapshots;
use crate::tools::events::Events;

/// A dropped page can leave a committed origin waiting for a database retry.
pub(super) struct Document {
    snapshots: Arc<Snapshots>,
    connection: Weak<Connection>,
    partition: Option<ClientUuid>,
    session: String,
    changes: watch::Receiver<u64>,
}

impl Document {
    fn debugger(&self) -> Option<Arc<Connection>> {
        self.connection
            .upgrade()
            .filter(|connection| !connection.closed())
    }

    fn open(&self) -> bool {
        self.changes.has_changed().is_ok()
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// A busy page operation must not delay storage accounting or miss short-lived frames.
    pub(crate) fn watch_origins(
        &self,
        events: &Arc<Events>,
        mut changes: watch::Receiver<u64>,
        partition: Option<ClientUuid>,
    ) {
        let (connection, session) = events.debugger();
        let document = Arc::new(Document {
            snapshots: Arc::clone(&events.snapshots),
            // A desktop page can close before its still-current partition is saved.
            partition,
            connection,
            session,
            changes: changes.clone(),
        });
        lock(&self.inner.data.frames).push(Arc::clone(&document));
        let runtime = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            changes.mark_changed();
            loop {
                let closed = changes.changed().await.is_err();
                let Some(inner) = runtime.upgrade() else {
                    break;
                };
                if !closed && !document.snapshots.has_commits() {
                    continue;
                }
                let browser = Browser { inner };
                let host = browser.inner.data.owner.lock().await;
                if let Err(error) = browser.collect_commits(&host, &document, false).await {
                    tracing::warn!(error = error.as_ref(), "Couldn't keep the page's site list");
                }
                if closed {
                    break;
                }
            }
        });
    }

    async fn collect_commits(
        &self,
        host: &Host,
        document: &Arc<Document>,
        reconcile: bool,
    ) -> Result<()> {
        let debugger = document.debugger();
        let open = document.open();
        if open && let Some(connection) = &debugger {
            document
                .snapshots
                .resolve_origins(connection, &document.session, reconcile)
                .await;
        }
        let (visits, owns_storage) = document.snapshots.commits();
        if !visits.is_empty() {
            match (
                &document.partition,
                self.inner.relay.link.transport_id(),
                debugger,
            ) {
                (Some(_), Some(owner), _) if host.active == Some(owner) && owns_storage => {
                    self.inner
                        .pages
                        .visit(VisitSource::Current(&Profile::Desktop), &visits)
                        .await?;
                }
                // Only first-party evidence captured before disconnection can mark
                // the original launch's desktop copy. A new launch revokes that mark.
                (Some(partition), _, _) => {
                    self.inner
                        .pages
                        .visit(VisitSource::DesktopCopy(partition), &visits)
                        .await?;
                }
                // A headless commit can predate the new host even when its write was
                // delayed. Its lifetime was checked at intake. Recheck the actual profile.
                (None, _, Some(connection)) => {
                    self.inner.browsers.visit(&connection, &visits).await?;
                }
                _ => {
                    self.inner
                        .pages
                        .visit(VisitSource::Accounting, &visits)
                        .await?;
                }
            }
            document.snapshots.persisted(&visits);
        }
        if !open {
            lock(&self.inner.data.frames).retain(|entry| !Arc::ptr_eq(entry, document));
        }
        Ok(())
    }

    /// A save or clear can race a pending observer. Drain the same journal under the owner lock.
    pub(super) async fn reconcile_frames(&self, host: &Host) -> Result<()> {
        let documents = lock(&self.inner.data.frames).clone();
        for document in documents {
            self.collect_commits(host, &document, true).await?;
        }
        Ok(())
    }

    /// Follow the same owner then profile lock order as a handoff. A failed visit
    /// write leaves both the journal and the temporary source available for retry.
    pub(crate) async fn retire_browsers(&self, stopping: bool) -> Result<()> {
        let host = self.inner.data.owner.lock().await;
        self.reconcile_frames(&host).await?;
        self.record_sign_ins(None, stopping).await?;
        self.inner.browsers.retire_profiles(stopping).await
    }

    /// A superseded host can still have live documents writing to its old partitions.
    pub(super) fn retain_open(&self, cleared: &HashSet<&str>) {
        for document in lock(&self.inner.data.frames).iter() {
            if document.open() && document.debugger().is_some() {
                document.snapshots.retain_open(cleared);
            }
        }
    }
}
