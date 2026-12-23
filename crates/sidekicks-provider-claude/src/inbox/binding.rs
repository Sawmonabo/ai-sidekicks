//! One task owns a socket through binding, service and bounded retries. Dropping the
//! binding releases its listener even if a guest request is still in flight.

use std::io;
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::retry::waits::RETRY_WAITS;
use tokio::sync::watch;
use tokio_util::either::Either;
use tokio_util::task::AbortOnDropHandle;

use super::distribution::Listener;
use super::listener::{ClaudeSessionInboxes, record_inbox_failure};

#[derive(Clone)]
enum Status {
    Opening,
    Listening(FilesystemPath),
    Unavailable(Arc<io::Error>),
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

    /// Only the listener that successfully bound an address can publish it.
    pub(super) fn address(&self) -> Option<FilesystemPath> {
        if self.is_finished() {
            return None;
        }
        match &*self.status.borrow() {
            Status::Listening(address) => Some(address.clone()),
            Status::Opening | Status::Unavailable(_) => None,
        }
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
        let owner = Arc::downgrade(owner);
        let daemon = daemon.map(|binding| binding.status.clone());
        let (report, status) = watch::channel(Status::Opening);
        let serving = AbortOnDropHandle::new(tokio::spawn(async move {
            if let Some(mut daemon) = daemon {
                loop {
                    match &*daemon.borrow_and_update() {
                        Status::Listening(_) => break,
                        status => {
                            report.send_replace(status.clone());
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
                        report.send_replace(Status::Listening(address));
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
                report.send_replace(Status::Unavailable(Arc::new(error)));
                let Some(wait) = waits.next() else {
                    return;
                };
                tokio::time::sleep(wait).await;
            }
        }));
        Self { status, serving }
    }
}
