//! The wall clock's timer on Linux: a `CLOCK_REALTIME` timerfd armed with `TFD_TIMER_ABSTIME |
//! TFD_TIMER_CANCEL_ON_SET`, which fires at its instant across sleep and across any clock set. A
//! clock set or a resume refuses the next read with `ECANCELED` and drops any firing the set
//! brought, so the wait arms the same instant again, which fires at once when the clock has already
//! passed it; `ECANCELED` is never taken as a wake, which logind tells.

use std::io;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::errno::Errno;
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use tokio::io::unix::AsyncFd;

use crate::wall_clock::{WallClock, WallClockWait};

// The earliest instant the timer takes: an expiry of zero would disarm it instead.
const EARLIEST_EXPIRY: Duration = Duration::from_nanos(1);

/// The system's wall clock and its timer on Linux.
pub struct WallClockTimer {
    timer: AsyncFd<TimerDescriptor>,
    // The instant armed, to arm again after a clock set; held across each setting, so a wait never
    // arms an instant replaced meanwhile.
    armed_expiry: Mutex<Option<TimeSpec>>,
}

// The timerfd as tokio's reactor watches it, which takes a raw descriptor `TimerFd` does not give.
struct TimerDescriptor(TimerFd);

impl AsRawFd for TimerDescriptor {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }
}

// What one read of the timer found.
enum TimerRead {
    Fired,
    ClockSet,
}

impl WallClockTimer {
    /// A timer armed for no instant, read through the running tokio runtime. Fails when the
    /// process has no descriptor left or the runtime cannot watch it.
    pub fn new() -> io::Result<Self> {
        let timer = TimerFd::new(
            ClockId::CLOCK_REALTIME,
            TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
        )?;
        // SAFETY: the descriptor is the timerfd the `AsyncFd` owns from here, open until the
        // `AsyncFd` drops it, and `as_raw_fd` answers that one descriptor every time.
        let timer = unsafe { AsyncFd::register(TimerDescriptor(timer)) }?;
        Ok(Self {
            timer,
            armed_expiry: Mutex::new(None),
        })
    }

    fn lock_armed_expiry(&self) -> MutexGuard<'_, Option<TimeSpec>> {
        self.armed_expiry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // Sets the timer for `expiry`. A clock set still pending refuses the setting with `ECANCELED`
    // though the timer is armed, so that refusal is a success.
    fn set_expiry(&self, expiry: TimeSpec) -> io::Result<()> {
        match self.timer.get_ref().0.set(
            Expiration::OneShot(expiry),
            TimerSetTimeFlags::TFD_TIMER_ABSTIME | TimerSetTimeFlags::TFD_TIMER_CANCEL_ON_SET,
        ) {
            Ok(()) | Err(Errno::ECANCELED) => Ok(()),
            Err(errno) => Err(io::Error::from(errno)),
        }
    }

    // Arms the held instant again after a clock set dropped its firing.
    fn arm_again(&self) -> io::Result<()> {
        let armed_expiry = self.lock_armed_expiry();
        match *armed_expiry {
            Some(expiry) => self.set_expiry(expiry),
            None => Ok(()),
        }
    }
}

impl WallClock for WallClockTimer {
    fn arm(&self, instant: SystemTime) -> io::Result<()> {
        let since_epoch = instant
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .max(EARLIEST_EXPIRY);
        let expiry = TimeSpec::from_duration(since_epoch);
        let mut armed_expiry = self.lock_armed_expiry();
        self.set_expiry(expiry)?;
        *armed_expiry = Some(expiry);
        Ok(())
    }

    fn disarm(&self) -> io::Result<()> {
        let mut armed_expiry = self.lock_armed_expiry();
        self.timer.get_ref().0.unset()?;
        *armed_expiry = None;
        Ok(())
    }

    fn wait(&self) -> WallClockWait<'_> {
        Box::pin(async move {
            loop {
                let mut readiness = self.timer.readable().await?;
                match readiness.try_io(|timer| read_timer(&timer.get_ref().0)) {
                    Ok(Ok(TimerRead::Fired)) => return Ok(()),
                    Ok(Ok(TimerRead::ClockSet)) => self.arm_again()?,
                    Ok(Err(failure)) => return Err(failure),
                    // Not readable after all: the readiness is cleared and the wait goes on.
                    Err(_would_block) => {}
                }
            }
        })
    }
}

// Reads the timer's expiry count, which a clock set or a resume refuses with `ECANCELED`.
fn read_timer(timer: &TimerFd) -> io::Result<TimerRead> {
    let mut expiry_count = [0_u8; 8];
    match nix::unistd::read(timer, &mut expiry_count) {
        Ok(_) => Ok(TimerRead::Fired),
        Err(Errno::ECANCELED) => Ok(TimerRead::ClockSet),
        Err(errno) => Err(io::Error::from(errno)),
    }
}
