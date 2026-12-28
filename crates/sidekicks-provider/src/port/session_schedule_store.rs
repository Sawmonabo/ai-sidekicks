//! How a driver has the idle sleep store a session's kept schedules as soon as the timed fires it
//! keeps for the session change, so a daemon that ends before its next check, by a crash among
//! other ends, still finds them at its start.

use sidekicks_contracts::session::id::SessionId;

/// The idle sleep's store of a session's kept schedules, registered through a `PortRegistration`.
pub trait SessionScheduleStore: Send + Sync {
    /// Signal the end of provider work that can release a process without writing an event.
    fn hold_released(&self, session_id: SessionId);

    /// Stores `session_id`'s kept schedules as its driver reports them now, on a task of its own,
    /// so it never waits on the caller; a store that fails is written to the log and tried again
    /// at the session's next store: a check while it is awake and unheld, before its sleep, or at
    /// the daemon's stop.
    fn store_schedules(&self, session_id: SessionId);
}
