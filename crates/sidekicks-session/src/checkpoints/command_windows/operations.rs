//! A sandboxed command in a linked worktree can coincide with a new operation in the main
//! checkout. Report the change without attributing it to the command or changing the checkout.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{
    MainCheckoutOperation, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::host_path;
use sidekicks_provider::git_folder::protected_set::SessionCheckout;
use sidekicks_provider::port::command_capture::CommandWindowEnd;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_workspace::git::operations::read_main_checkout_operations;
use sidekicks_workspace::wsl::distribution_place;

use crate::permission_level::read_session_permission_level;
use crate::run::checkout::RunCheckout;

/// Both paths are in the spelling the daemon uses to read files on the checkout's disk.
pub(super) struct CheckoutPaths {
    root: PathBuf,
    common: PathBuf,
}

/// The checkout to inspect, only for a sandboxed run in a Git repository.
pub(super) fn main_checkout(
    reader: &Connection,
    session_id: SessionId,
    checkout: &RunCheckout,
) -> Option<CheckoutPaths> {
    let common = checkout.source.common()?;
    let distribution = distribution_place(checkout.place.as_ref());
    match read_session_permission_level(reader, &session_id) {
        Ok(PermissionLevel::Sandboxed) => Some(CheckoutPaths {
            root: host_path(distribution, &checkout.source.checkout_root),
            common: host_path(distribution, common),
        }),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%session_id, %error, "could not check whether to observe the main checkout");
            None
        }
    }
}

/// The markers present when the command was released.
pub(super) struct ObservedCheckout {
    run_id: RunId,
    common: PathBuf,
    before: Vec<MainCheckoutOperation>,
}

/// Overlapping commands share a record only while a session has an open window on this checkout.
#[derive(Default)]
struct Overlap {
    windows: usize,
    reported: Vec<MainCheckoutOperation>,
}

/// One notice per appearance in each session, even when several commands finish together.
pub(super) struct OperationNotices {
    appender: Arc<SessionEventAppender>,
    reads: KeyedLock<SessionId>,
    overlaps: Mutex<HashMap<(SessionId, PathBuf), Overlap>>,
}

impl OperationNotices {
    /// No closing observation can follow once the session is drained for deletion.
    pub(super) fn forget(&self, session_id: SessionId) {
        lock(&self.overlaps).retain(|(id, _), _| *id != session_id);
    }

    /// Starts with no commands in progress.
    pub(super) fn new(appender: Arc<SessionEventAppender>) -> Self {
        Self {
            appender,
            reads: KeyedLock::new(),
            overlaps: Mutex::new(HashMap::new()),
        }
    }

    /// Reads just before the window opens. A failed read leaves the capture unaffected.
    pub(super) async fn open(
        &self,
        session_id: SessionId,
        run_id: RunId,
        checkout: Option<CheckoutPaths>,
    ) -> Option<ObservedCheckout> {
        let CheckoutPaths { root, common } = checkout?;
        let _reading = self.reads.acquire(session_id).await;
        let before = read_operations(session_id, common.clone(), Some(root)).await?;
        let mut overlaps = lock(&self.overlaps);
        let overlap = overlaps.entry((session_id, common.clone())).or_default();
        overlap.windows += 1;
        overlap
            .reported
            .retain(|operation| before.contains(operation));
        Some(ObservedCheckout {
            run_id,
            common,
            before,
        })
    }

    /// Samples at command end and reserves each new notice for one of the closing windows.
    pub(super) async fn close(
        &self,
        session_id: SessionId,
        observed: ObservedCheckout,
        end: CommandWindowEnd,
    ) -> Vec<SessionNotice> {
        let _reading = self.reads.acquire(session_id).await;
        let after = match end {
            CommandWindowEnd::Unrun => None,
            CommandWindowEnd::Exited { .. } | CommandWindowEnd::Untold => {
                read_operations(session_id, observed.common.clone(), None).await
            }
        };
        let mut overlaps = lock(&self.overlaps);
        let key = (session_id, observed.common);
        let overlap = overlaps
            .get_mut(&key)
            .expect("the checkout was observed at open");
        let mut notices = Vec::new();
        if let Some(after) = after {
            overlap
                .reported
                .retain(|operation| after.contains(operation));
            for operation in after {
                if !observed.before.contains(&operation) && !overlap.reported.contains(&operation) {
                    overlap.reported.push(operation);
                    notices.push(SessionNotice::MainCheckoutOperationAppeared {
                        session_id,
                        run_id: observed.run_id,
                        operation,
                    });
                }
            }
        }
        overlap.windows -= 1;
        if overlap.windows == 0 {
            overlaps.remove(&key);
        }
        notices
    }

    /// Appends after recording the command, even if the after-capture failed.
    pub(super) async fn post(&self, session_id: SessionId, notices: Vec<SessionNotice>) {
        for notice in notices {
            if let Err(error) = self.append(session_id, notice).await {
                tracing::warn!(%session_id, %error, "could not report an operation in the main checkout");
            }
        }
    }

    async fn append(
        &self,
        session_id: SessionId,
        notice: SessionNotice,
    ) -> Result<(), SessionEventEmitError> {
        let event = SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice));
        let draft = SessionEventDraft::of_session(session_id, &event)?;
        self.appender
            .append(draft, SessionEventLinkage::default())
            .await?;
        Ok(())
    }
}

async fn read_operations(
    session_id: SessionId,
    common: PathBuf,
    root_at_open: Option<PathBuf>,
) -> Option<Vec<MainCheckoutOperation>> {
    match run_blocking(move || {
        if let Some(root) = root_at_open
            && SessionCheckout::read(&root, &common)? == SessionCheckout::RepositoryCheckout
        {
            return Ok(None);
        }
        read_main_checkout_operations(&common).map(Some)
    })
    .await
    .map_err(io::Error::other)
    .and_then(std::convert::identity)
    {
        Ok(operations) => operations,
        Err(error) => {
            tracing::warn!(%session_id, %error, "could not read operations in the main checkout");
            None
        }
    }
}
