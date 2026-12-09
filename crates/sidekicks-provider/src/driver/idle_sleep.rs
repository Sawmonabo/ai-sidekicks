//! What a driver tells the daemon's idle sleep about one session: the holds only the provider
//! keeps, which keep the session's process up, the timed fires it keeps, and where a sleep or a
//! wake left the session.

use jiff::Timestamp;

/// The holds a session's provider keeps on it, read where the provider keeps them: the requests it
/// holds open on the person, a side question it runs, and the timed fires it keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleSleepHolds {
    /// The approvals and questions the provider holds open, each waiting on the person.
    pub open_requests: u32,
    /// Whether a side question runs on the session.
    pub is_side_question_running: bool,
    /// The timed fires the provider keeps for the session.
    pub schedules: Vec<KeptSchedule>,
}

/// One timed fire a provider keeps for a session: a fire it keeps only while its process lives,
/// which holds the session awake until it fires, or a recurring job, which holds the session awake
/// for as long as the provider keeps it, since its runs are the provider's own to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptSchedule {
    /// A single fire the provider loses when its process stops.
    Once {
        /// When it fires.
        fires_at: Timestamp,
        /// The provider's id for the job, read only by the driver that made it; `None` for a
        /// wake-up or a job whose id was not kept.
        job_id: Option<String>,
    },
    /// A job that runs on its schedule for as long as the provider keeps it, reported only while
    /// the provider keeps it, which holds its session awake the whole time; a resume of the
    /// session's conversation before its expiry restores it.
    Recurring {
        /// The job's schedule, as the provider named it.
        cron: String,
        /// When it fires next, where the provider said.
        next_fire_at: Option<Timestamp>,
        /// When the job expires, however often the session's processes stop and resume, past which
        /// a resume no longer restores it; `None` where the provider named no expiry.
        expires_at: Option<Timestamp>,
        /// The provider's id for the job, read only by the driver that made it; `None` where it
        /// was not kept.
        job_id: Option<String>,
    },
}

/// Where a sleep or a wake left a session: its provider's process up, or stopped with its
/// conversation kept for the next wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionSleepState {
    /// The session's process is up; a provider whose sessions never sleep always answers this.
    Awake,
    /// The session's process stopped, its conversation, account and inbox kept for its wake.
    Asleep,
}

impl KeptSchedule {
    /// When the provider said it fires: a single fire's time, or a recurring job's next run where
    /// the provider named one; `None` for a job it named no time for.
    pub fn stated_fire_at(&self) -> Option<Timestamp> {
        match self {
            Self::Once { fires_at, .. } => Some(*fires_at),
            Self::Recurring { next_fire_at, .. } => *next_fire_at,
        }
    }
}
