//! The latest readings the drivers publish, each held until its run, tool call or session ends: a
//! session's context reading, a run's turn readings and the status line under each running tool
//! call. A session's context reading is also kept in the database until the session closes, so a
//! subscriber after a restart reads it before the provider's process publishes again. A subscriber
//! reads the held reading at once and then only the newest after each change, so a slow one never
//! reads a queue of stale readings. A reading published after its session closed or was purged is
//! dropped: each reading keeps such a session's id for the daemon's life.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};

use crate::directory::lookups::session_exists;

pub mod context;
mod latest;
pub mod tool_call_status;
pub mod turn;

/// The statements the readings prepare on the shared read pool: a session's row, a run's state and
/// a session's kept context reading.
pub const READINGS_STATEMENT_CAPACITY: usize = 3;

/// Why a subscriber to a reading could not be followed.
#[derive(Debug, thiserror::Error)]
pub enum ReadingFollowError {
    /// The session or the run is not one this daemon holds (`session.notFound`,
    /// `agent.run.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused the read of the session, the run or the session's kept context reading.
    #[error("the session, run or kept reading a reading follows could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

impl From<ReadingFollowError> for HandlerError {
    /// A refusal answers by its code; any other failure is a fault in the daemon.
    fn from(error: ReadingFollowError) -> Self {
        match error {
            ReadingFollowError::Refused(refusal) => Self::Refused(refusal),
            fault @ (ReadingFollowError::Read(_) | ReadingFollowError::Pool(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

/// Refuses `session.notFound` for a session with no directory row, read on `reader`; fails when
/// SQLite refuses the read.
fn refuse_unknown_session(
    reader: &Connection,
    session_id: &SessionId,
) -> Result<(), ReadingFollowError> {
    if session_exists(reader, session_id)? {
        Ok(())
    } else {
        Err(session_not_found(session_id).into())
    }
}

/// The sessions a reading heard close or was told were purged, each kept for the daemon's life
/// with what the reading held for it let go, so a reading a driver publishes for one afterwards is
/// dropped rather than held for the daemon's life.
struct ClosedSessions {
    closed: Mutex<HashSet<SessionId>>,
    // Lets go what the reading holds for a session; run under the lock as the session closes.
    release: Box<dyn Fn(SessionId) + Send + Sync>,
}

impl ClosedSessions {
    /// No session closed yet; `release` lets go what the reading holds for one as it closes, and
    /// only does quick work, since a close runs it on the log writer's pump.
    fn new(release: impl Fn(SessionId) + Send + Sync + 'static) -> Self {
        Self {
            closed: Mutex::default(),
            release: Box::new(release),
        }
    }

    /// Runs `publish` unless `session_id` closed; a close meanwhile waits for it, so its release
    /// drops what it held.
    fn publish_unless_closed(&self, session_id: SessionId, publish: impl FnOnce()) {
        let closed = lock(&self.closed);
        if !closed.contains(&session_id) {
            publish();
        }
    }

    /// Attaches a subscriber through `attach` unless `session_id` closed, answering what it
    /// attached; for a closed session `attach` is dropped unrun, which drops the outlet it holds
    /// and ends the stream at once, as a close does for a subscriber attached before it.
    fn attach_unless_closed<Attached>(
        &self,
        session_id: SessionId,
        attach: impl FnOnce() -> Attached,
    ) -> Option<Attached> {
        let mut attached = None;
        self.publish_unless_closed(session_id, || attached = Some(attach()));
        attached
    }

    /// Marks `session_id`, which closed or was purged, closed for the daemon's life and lets go
    /// what the reading holds for it, under the lock every publish takes, so nothing published for
    /// it afterwards is held.
    fn close(&self, session_id: SessionId) {
        let mut closed = lock(&self.closed);
        closed.insert(session_id);
        (self.release)(session_id);
    }
}

/// The detach of a subscriber `detach` holds, which does nothing for one never attached.
fn detach_if_attached<Detach: FnOnce() + Send>(
    detach: Option<Detach>,
) -> impl FnOnce() + Send + use<Detach> {
    move || {
        if let Some(detach) = detach {
            detach();
        }
    }
}

/// Closes in `closed` each session whose close `followers` hears from now on, until the answered
/// attachment drops.
fn follow_closed_sessions(
    followers: &Arc<SessionEventFollowers>,
    closed: &Arc<ClosedSessions>,
) -> FollowerAttachment {
    let closed = Arc::clone(closed);
    followers.follow_all(move |event| {
        if event.envelope.event_type() == SessionEventType::SessionClosed {
            closed.close(event.envelope.session_id());
        }
        Ok(())
    })
}
