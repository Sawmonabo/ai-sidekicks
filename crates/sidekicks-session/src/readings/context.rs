//! The latest context reading of each session, as its driver publishes it, which feeds the ring
//! and the inspector's `Context` section alike, stamped with whether a compaction of the session's
//! conversation runs now. A session's reading and that state go once the session closes, and one
//! published after that is dropped.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionContextReading;
use sidekicks_ipc::stream::latest_value::LatestValueOutlet;
use sidekicks_provider::port::context_reading_publisher::ContextReadingPublisher;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};

use super::latest::LatestReadings;
use super::{ClosedSessions, ReadingFollowError, follow_closed_sessions, refuse_unknown_session};

/// Each session's latest context reading and its subscribers, with whether a compaction of the
/// session's conversation runs now; the context readings' intake that the daemon registers for the
/// drivers. The compacting state is live only and never written anywhere.
pub struct ContextReadings {
    pool: Arc<DatabaseReadPool>,
    readings: Arc<LatestReadings<SessionId, SessionContextReading>>,
    // The sessions a compaction runs in now. Its lock is held across each stamp and the send that
    // carries it, so a usage reading and a compacting change from different tasks keep one order.
    compacting: Arc<Mutex<HashSet<SessionId>>>,
    closed: Arc<ClosedSessions>,
    // Lets a session's reading go once it closes; dropped with the readings.
    _session_closes: FollowerAttachment,
}

impl ContextReadings {
    /// Readings that hold none until a driver publishes one, reading sessions on `pool`, and
    /// letting a session's reading and compacting state go once `followers` hears the session
    /// closed.
    pub fn new(pool: Arc<DatabaseReadPool>, followers: &Arc<SessionEventFollowers>) -> Self {
        let readings = Arc::new(LatestReadings::default());
        let compacting = Arc::new(Mutex::new(HashSet::new()));
        let closed = Arc::new(ClosedSessions::default());
        let released = Arc::clone(&readings);
        let released_compacting = Arc::clone(&compacting);
        let session_closes = follow_closed_sessions(followers, &closed, move |session_id| {
            lock(&released_compacting).remove(&session_id);
            released.release(&session_id);
        });
        Self {
            pool,
            readings,
            compacting,
            closed,
            _session_closes: session_closes,
        }
    }

    /// Forgets `session_id`, which was purged, as closed.
    pub fn forget_purged_session(&self, session_id: SessionId) {
        self.closed.forget_purged(session_id);
    }

    /// Sends `session_id`'s held reading through `outlet` at once, if there is one, then each
    /// newer one, until the answered detach runs. Refused `session.notFound` for a session this
    /// daemon holds no row for, following nothing; fails when the session cannot be read.
    pub async fn follow(
        &self,
        session_id: SessionId,
        outlet: LatestValueOutlet<SessionContextReading>,
    ) -> Result<impl FnOnce() + Send + use<>, ReadingFollowError> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                refuse_unknown_session(reader, &session_id)
            })
            .await?;
        Ok(self.readings.follow(session_id, outlet))
    }
}

impl ContextReadingPublisher for ContextReadings {
    fn publish_context_reading(&self, mut reading: SessionContextReading) {
        let session_id = reading.session_id;
        self.closed.publish_unless_closed(session_id, || {
            let compacting = lock(&self.compacting);
            reading.is_compacting = compacting.contains(&session_id);
            self.readings.publish(session_id, reading);
        });
    }

    // A session with no held reading keeps the state for its first one.
    fn publish_compacting(&self, session_id: SessionId, is_compacting: bool) {
        self.closed.publish_unless_closed(session_id, || {
            let mut compacting = lock(&self.compacting);
            let is_changed = if is_compacting {
                compacting.insert(session_id)
            } else {
                compacting.remove(&session_id)
            };
            if is_changed {
                self.readings.update_latest(session_id, |reading| {
                    reading.is_compacting = is_compacting;
                });
            }
        });
    }
}
