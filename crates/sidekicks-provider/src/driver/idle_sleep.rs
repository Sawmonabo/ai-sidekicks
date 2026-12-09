//! What a driver tells the daemon's idle sleep about one session: the holds only the provider
//! keeps, which keep the session's process up, when each timed fire it keeps comes next, and where
//! a sleep or a wake left the session.

use std::error::Error;

use croner::parser::{CronParser, Seconds, Year};
use jiff::tz::TimeZone;
use jiff::{RoundMode, Timestamp, TimestampRound, Unit};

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
/// which holds the session awake until it fires, or a recurring job a resume restores, which lets
/// the session sleep between its matches.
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
    /// A job that fires on every match of its schedule until it is deleted or has made its final
    /// run, its first at or after its expiry, restored when the session's conversation resumes
    /// before its expiry.
    Recurring {
        /// The job's schedule, a five-field cron expression in the computer's local time.
        cron: String,
        /// When it fires next, where the provider said.
        next_fire_at: Option<Timestamp>,
        /// When the job expires, however often the session's processes stop and resume, after
        /// which it makes one final run, its first at or after it; `None` where the provider named
        /// no expiry, so it is kept until it is deleted.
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

    /// The schedule's next fire after `now`, a recurring job's matched in `zone`: a single fire not
    /// yet past, or a recurring job's next run, the provider's own figure while it is ahead and its
    /// schedule's next match otherwise, up to and including its final run's time where it has an
    /// expiry; `None` when none comes.
    pub fn next_fire(&self, now: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        let stated = self.stated_fire_at().filter(|fire| *fire > now);
        match self {
            Self::Once { .. } => stated,
            Self::Recurring {
                cron, expires_at, ..
            } => {
                let fire = stated.or_else(|| next_match(cron, now, zone, false))?;
                let is_made = expires_at.is_none_or(|expires_at| fire < expires_at)
                    || self
                        .final_fire_at(zone)
                        .is_some_and(|final_fire| fire <= final_fire);
                is_made.then_some(fire)
            }
        }
    }

    /// The time of a recurring job's final run, its first at or after its expiry: the later of the
    /// provider's stated next run where that is at or after the expiry and its schedule's first
    /// match there in `zone`, either where the other is missing. It is not the run itself, which
    /// the provider may start later. `None` for a single fire, a job with no expiry, or neither.
    pub fn final_fire_at(&self, zone: &TimeZone) -> Option<Timestamp> {
        let Self::Recurring {
            cron,
            next_fire_at,
            expires_at: Some(expires_at),
            ..
        } = self
        else {
            return None;
        };
        let stated = next_fire_at.filter(|fire| fire >= expires_at);
        // A match falls on a whole second and the search starts at its start's second, so an
        // expiry inside a second is searched from the next, never matching just before it.
        let whole_second_rounding = TimestampRound::new()
            .smallest(Unit::Second)
            .mode(RoundMode::Ceil);
        let matched = expires_at
            .round(whole_second_rounding)
            .ok()
            .and_then(|from| next_match(cron, from, zone, true));
        // The later wins: a stated time before the match is an earlier match's late run, which a
        // resume since may no longer make.
        stated.max(matched)
    }
}

// The first match of `cron`, a five-field schedule, after `from` in `zone`, or at it where
// `inclusive`. A schedule that does not read fires never, written to the log, since the provider's
// job then never runs either.
fn next_match(cron: &str, from: Timestamp, zone: &TimeZone, inclusive: bool) -> Option<Timestamp> {
    let parser = CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build();
    let start = from.to_zoned(zone.clone());
    let found = parser
        .parse(cron)
        .and_then(|schedule| schedule.find_next_occurrence(&start, inclusive));
    match found {
        Ok(next) => Some(next.timestamp()),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a recurring job's schedule does not read, so it wakes no sleeping session"
            );
            None
        }
    }
}
