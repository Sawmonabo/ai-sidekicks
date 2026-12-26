//! Admission and accounting over the system's own queue. Both privileged programs
//! include this beside the request grammar. A failed operation never changes ownership.

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use super::seconds_since_1970;
use crate::{WakeRefusal, WakeReply, WakeRequest};

// How long before the asked time the machine wakes.
pub(crate) const WAKE_LEAD: Duration = Duration::from_mins(1);

// The furthest ahead an asked time may be.
const MOST_AHEAD: Duration = Duration::from_hours(8 * 24);

// The most wakes the helper keeps booked at once: the service asks for one per account's window,
// and the bound keeps a looping caller from filling the system's power-event queue.
pub(crate) const MOST_WAKES: usize = 64;

/// The system's power-event queue, which books and cancels a wake at a date in whole seconds
/// since 1970.
pub trait PowerEvents {
    /// Books a wake from sleep at `wake_at`; fails with the call's error code.
    fn schedule_wake(&mut self, wake_at: i64) -> Result<(), i32>;
    /// Cancels the wake booked at `wake_at`; fails with the call's error code.
    fn cancel_wake(&mut self, wake_at: i64) -> Result<(), i32>;
    /// The wakes from sleep the queue holds under this helper's tag, each at its date.
    fn booked_wakes(&self) -> Vec<i64>;
}

/// The wakes this helper booked, kept so a cancel repeats the date it booked with, over the queue
/// it books them on.
pub struct WakeBookings<E> {
    events: E,
    booked: BTreeSet<i64>,
}

impl<E: PowerEvents> WakeBookings<E> {
    /// Keeps the wakes `events` already holds under this helper's tag, as a restart finds those
    /// it booked before, and books on `events`.
    pub fn new(events: E) -> Self {
        let booked = events.booked_wakes().into_iter().collect();
        Self { events, booked }
    }

    /// Answers one request line, `book <seconds>` or `cancel <seconds>` with the asked time in
    /// whole seconds since 1970, at `now`. Wakes already past are forgotten first, since the
    /// system drops a fired event.
    pub fn answer(&mut self, request: &str, now: SystemTime) -> WakeReply {
        let now = seconds_since_1970(now);
        self.booked.retain(|&wake_at| wake_at > now);
        let Ok(request) = request.parse::<WakeRequest>() else {
            return WakeReply::Refused(WakeRefusal::Malformed);
        };
        let (WakeRequest::Book(asked_at) | WakeRequest::Cancel(asked_at)) = request;
        let Some(wake_at) = asked_at.checked_sub(WAKE_LEAD.as_secs().cast_signed()) else {
            return WakeReply::Refused(WakeRefusal::Malformed);
        };
        match request {
            WakeRequest::Book(_) => self.book(now, asked_at, wake_at),
            WakeRequest::Cancel(_) => self.cancel(wake_at),
        }
    }

    fn book(&mut self, now: i64, asked_at: i64, wake_at: i64) -> WakeReply {
        if wake_at <= now {
            return WakeReply::Refused(WakeRefusal::NotAhead);
        }
        if asked_at - now > MOST_AHEAD.as_secs().cast_signed() {
            return WakeReply::Refused(WakeRefusal::BeyondEightDays);
        }
        if self.booked.contains(&wake_at) {
            return WakeReply::Booked;
        }
        if self.booked.len() >= MOST_WAKES {
            return WakeReply::Refused(WakeRefusal::TooManyWakes);
        }
        match self.events.schedule_wake(wake_at) {
            Ok(()) => {
                self.booked.insert(wake_at);
                WakeReply::Booked
            }
            Err(code) => WakeReply::Failed(code),
        }
    }

    fn cancel(&mut self, wake_at: i64) -> WakeReply {
        if !self.booked.contains(&wake_at) {
            return WakeReply::Refused(WakeRefusal::NotBooked);
        }
        match self.events.cancel_wake(wake_at) {
            Ok(()) => {
                self.booked.remove(&wake_at);
                WakeReply::Canceled
            }
            Err(code) => WakeReply::Failed(code),
        }
    }
}
