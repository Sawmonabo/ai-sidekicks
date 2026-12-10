//! The two ends between the idle sleep and the one place a session's process opens or resumes,
//! the run queue's provider sessions: that place tells the idle sleep of each opening and each
//! close, and the idle sleep brings a sleeping session's process up through it, so no conversation
//! is opened twice.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::idle_sleep::SessionSleepState;

/// What the idle sleep hears from the place a session's process opens.
pub trait SessionProcessFollower: Send + Sync {
    /// `session_id`'s process opened or resumed: it is followed awake, its idle clock running
    /// once nothing holds it.
    fn follow_awake(&self, session_id: SessionId);

    /// `session_id` closed, its process ended: it is no longer followed, and its stored timed
    /// fires go.
    fn forget_closed(&self, session_id: SessionId);
}

/// Where the idle sleep brings a sleeping session's process up.
pub trait SessionProcessWaker: Send + Sync {
    /// Brings `session_id`'s process up under the session's transition lock: the driver's wake
    /// of a session this daemon opened, else one resume of its stored conversation, recorded as
    /// the session's opening. Where `start_turn` is given, the wake takes it, before the lock,
    /// only while it holds the session's account free of a sign-in, and lets the account go while
    /// it waits for a free turn; a turn that answers the start is no longer due ends the wake
    /// there, answered `Asleep`, with nothing brought up. Answers where the driver left the
    /// session; fails for a session closed or being deleted, with no process brought up, as the
    /// daemon's stop ends a wait for a turn, and as the wake or the resume fails.
    fn wake_process<'a>(
        &'a self,
        session_id: SessionId,
        start_turn: Option<&'a dyn SessionStartTurn>,
    ) -> BoxFuture<'a, Result<SessionSleepState, Box<dyn Error + Send + Sync>>>;
}

/// The turn a wake the idle sleep began on its own takes before it brings a process up, so a burst
/// of such wakes starts a few processes at a time, a sign-in's wait holds no turn and a wait for a
/// turn holds no account.
pub trait SessionStartTurn: Send + Sync {
    /// Takes the turn where one is free now, kept until the idle sleep's resume ends, so a second
    /// try of the same resume finds it taken.
    fn try_take(&self) -> StartTurnTake;

    /// Waits until a turn may be free; `false` once none ever will be, at the daemon's stop.
    fn wait_until_free(&self) -> BoxFuture<'_, bool>;

    /// Wakes the next start waiting for a turn where one is free, and does nothing where none is:
    /// for a start that ends or waits on its account without taking the turn it was woken for.
    fn pass_on(&self);
}

/// What one try for a start turn found.
pub enum StartTurnTake {
    /// The turn is the start's: taken now or by an earlier try of the same resume.
    Taken,
    /// No turn is free now.
    Busy,
    /// The start is no longer due: the session woke, was forgotten or was deferred meanwhile.
    NotDue,
}
