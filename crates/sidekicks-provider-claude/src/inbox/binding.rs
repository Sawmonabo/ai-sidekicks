//! One task owns a socket through binding, service and bounded retries. Dropping the
//! binding releases its listener even if a guest request is still in flight.

use std::io;
use std::sync::Arc;

use futures::stream::{self, BoxStream, StreamExt as _};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_wait::KeyedWaits;
use sidekicks_std::retry::waits::RETRY_WAITS;
use tokio::sync::watch;
use tokio_util::either::Either;
use tokio_util::task::AbortOnDropHandle;

use super::distribution::Listener;
use super::listener::{ClaudeSessionInboxes, record_inbox_failure};

/// Wake followers when their listener or a shared receipt socket changes availability.
#[derive(Clone, Default)]
pub(crate) struct AddressChanges {
    followed: KeyedWaits<SessionId, ()>,
}

impl AddressChanges {
    /// Arm before the first read and before every later read. Changes while a wake is
    /// pending coalesce into the snapshot taken after that wake.
    pub(super) fn follow(&self, session: SessionId) -> BoxStream<'static, ()> {
        let waits = self.followed.clone();
        let first = waits.arm(session);
        stream::unfold((waits, first), move |(waits, pending)| async move {
            pending.settled().await;
            let next = waits.arm(session);
            Some(((), (waits, next)))
        })
        .boxed()
    }

    fn changed(&self, session: Option<SessionId>) {
        match session {
            Some(id) => self.followed.settle_all(&id, ()),
            None => self.followed.settle_where(|_| true, ()),
        }
    }
}

#[derive(Clone)]
enum Status {
    Opening,
    Listening(FilesystemPath),
    Unavailable(Arc<io::Error>),
}

struct Publication {
    status: watch::Sender<Status>,
    changes: AddressChanges,
    session: Option<SessionId>,
}

impl Publication {
    fn set(&self, next: Status) {
        let visible = matches!(next, Status::Listening(_));
        let previous = self.status.send_replace(next);
        if visible || matches!(previous, Status::Listening(_)) {
            self.changes.changed(self.session);
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        // A released listener can be aborted in the middle of serving.
        if matches!(&*self.status.borrow(), Status::Listening(_)) {
            self.set(Status::Unavailable(Arc::new(
                io::ErrorKind::NotConnected.into(),
            )));
        }
    }
}

/// The address and lifetime of a listener owned by the daemon.
pub(super) struct Binding {
    status: watch::Receiver<Status>,
    serving: AbortOnDropHandle<()>,
}

impl Binding {
    /// Finished listeners can be replaced by the next bind or distribution change.
    pub(super) fn is_finished(&self) -> bool {
        self.serving.is_finished()
    }

    /// Hold the receipt socket's availability through the read of the session's address.
    pub(super) fn while_listening(
        &self,
        read: impl FnOnce(&FilesystemPath) -> Option<FilesystemPath>,
    ) -> Option<FilesystemPath> {
        if self.is_finished() {
            return None;
        }
        match &*self.status.borrow() {
            Status::Listening(address) => read(address),
            Status::Opening | Status::Unavailable(_) => None,
        }
    }

    /// Only the listener that successfully bound an address can publish it.
    pub(super) fn address(&self) -> Option<FilesystemPath> {
        self.while_listening(|address| Some(address.clone()))
    }

    /// Wait only for the first attempt. A failed bind or a released listener fails the
    /// send immediately, while the listener continues its own retry schedule.
    pub(super) fn ready(&self) -> impl Future<Output = io::Result<FilesystemPath>> + use<> {
        let mut status = self.status.clone();
        async move {
            let result = status
                .wait_for(|status| !matches!(status, Status::Opening))
                .await
                .map_err(|_| io::ErrorKind::NotConnected)?
                .clone();
            if status.has_changed().is_err() {
                return Err(io::ErrorKind::NotConnected.into());
            }
            match result {
                Status::Listening(address) => Ok(address),
                Status::Unavailable(error) => Err(io::Error::new(error.kind(), error)),
                Status::Opening => unreachable!("the first bind finished"),
            }
        }
    }

    /// Start a listener, waiting for its receipt socket before a session accepts messages.
    pub(super) fn start<Opening>(
        owner: &Arc<ClaudeSessionInboxes>,
        session: Option<SessionId>,
        daemon: Option<&Self>,
        open: impl Fn(Arc<ClaudeSessionInboxes>) -> Opening + Send + 'static,
    ) -> Self
    where
        Opening: Future<Output = io::Result<(Listener, FilesystemPath)>> + Send + 'static,
    {
        let (sender, status) = watch::channel(Status::Opening);
        let report = Publication {
            status: sender,
            changes: owner.addresser.changes().clone(),
            session,
        };
        let owner = Arc::downgrade(owner);
        let daemon = daemon.map(|binding| binding.status.clone());
        let serving = AbortOnDropHandle::new(tokio::spawn(async move {
            if let Some(mut daemon) = daemon {
                loop {
                    match &*daemon.borrow_and_update() {
                        Status::Listening(_) => break,
                        status => {
                            report.set(status.clone());
                        }
                    }
                    if daemon.changed().await.is_err() {
                        return;
                    }
                }
            }
            let mut waits = RETRY_WAITS.into_iter();
            while let Some(inboxes) = owner.upgrade() {
                let error = match open(Arc::clone(&inboxes)).await {
                    Ok((listener, address)) => {
                        let serving = match session {
                            Some(id) => Either::Left(inboxes.serve_session(listener, id, &address)),
                            None => Either::Right(inboxes.serve_daemon(listener)),
                        };
                        drop(inboxes);
                        report.set(Status::Listening(address));
                        let started = tokio::time::Instant::now();
                        serving.await;
                        if started.elapsed() >= RETRY_WAITS[0] {
                            waits = RETRY_WAITS.into_iter();
                        }
                        io::ErrorKind::ConnectionAborted.into()
                    }
                    Err(error) => {
                        drop(inboxes);
                        record_inbox_failure(session, "binding an inbox", &error);
                        error
                    }
                };
                report.set(Status::Unavailable(Arc::new(error)));
                let Some(wait) = waits.next() else {
                    return;
                };
                tokio::time::sleep(wait).await;
            }
        }));
        Self { status, serving }
    }
}
