//! The two ends between the idle sleep and the one place a session's process opens or resumes,
//! the run queue's provider sessions: that place tells the idle sleep of each opening and each
//! close, and the idle sleep brings a sleeping session's process up through it, so no conversation
//! is opened twice.

use std::error::Error;
use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_std::keyed_lock::KeyHold;
use tokio::sync::watch;
use tokio::time::timeout;

/// How long a start waits for its account before it gives back its turn and hands a free one on,
/// so a sign-in or reset on one account leaves no turn idle.
const START_TURN_ACCOUNT_WAIT: Duration = Duration::from_secs(1);

/// What the idle sleep hears from the place a session's process opens.
pub trait SessionProcessFollower: Send + Sync {
    /// `session_id`'s process opened or resumed: it is followed awake, its idle clock running
    /// once nothing holds it.
    fn follow_awake(&self, session_id: SessionId);

    /// Observe work that needs this process without releasing it. Recheck on a change
    /// or closure of the returned channel. Fails if the driver cannot read its holds.
    fn release_hold<'a>(
        &'a self,
        session_id: SessionId,
        driver: &'a dyn ProviderDriver,
    ) -> BoxFuture<'a, Result<Option<watch::Receiver<()>>, DriverError>>;

    /// Under the caller's transition lock, release the exact process only if
    /// no work depends on it. A concurrent wake waits for the replacement opening.
    fn release_idle_process<'a>(
        &'a self,
        hold: &'a KeyHold<'_, SessionId>,
        close: BoxFuture<'a, Result<(), DriverError>>,
    ) -> BoxFuture<'a, bool>;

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
    /// try of the same resume finds it taken, unless [`Self::pass_on`] gave it back.
    fn try_take(&self) -> StartTurnTake;

    /// Waits until a turn may be free; `false` once none ever will be, at the daemon's stop.
    fn wait_until_free(&self) -> BoxFuture<'_, bool>;

    /// Gives back a turn this start holds and wakes the next start waiting for one where one is
    /// free: for a start that ends, or that waits on its account, without using its turn.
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

/// Takes `turn` only while the account hold `hold_account` answers is held, and answers that
/// hold: an account still held elsewhere after a second gives the turn back and hands it on, and
/// with no turn free the hold is let go while the start waits for one. Answers `None` where the
/// start is no longer due; fails as `hold_account` fails, and with `stopped()` once the daemon's
/// stop ends the wait for a turn.
pub async fn take_start_turn<Held, Failure, Hold>(
    turn: &dyn SessionStartTurn,
    hold_account: impl Fn() -> Hold,
    stopped: impl FnOnce() -> Failure,
) -> Result<Option<Held>, Failure>
where
    Hold: Future<Output = Result<Held, Failure>>,
{
    loop {
        let held = {
            let mut hold = pin!(hold_account());
            match timeout(START_TURN_ACCOUNT_WAIT, hold.as_mut()).await {
                Ok(held) => held?,
                // A sign-in or reset holds the account, so the turn goes on meanwhile.
                Err(_waiting) => {
                    turn.pass_on();
                    hold.await?
                }
            }
        };
        match turn.try_take() {
            StartTurnTake::Taken => return Ok(Some(held)),
            StartTurnTake::NotDue => return Ok(None),
            StartTurnTake::Busy => {
                // Let go while it waits, so a sign-in never waits behind the turns.
                drop(held);
                if !turn.wait_until_free().await {
                    return Err(stopped());
                }
            }
        }
    }
}
