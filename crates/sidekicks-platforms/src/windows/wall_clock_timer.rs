//! The wall clock's timer on Windows: a waitable timer set to an absolute due time, which the
//! system moves with any change to its clock, so it fires at its instant across sleep and clock
//! changes. A wait the system's thread pool runs on the timer tells its firing.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    ERROR_NOT_SUPPORTED, ERROR_SUCCESS, FALSE, GetLastError, SetLastError, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    CancelWaitableTimer, CreateWaitableTimerExW, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};

use crate::wall_clock::{WallClock, WallClockWait};
use crate::windows::handle_wait::HandleWait;

// 100-nanosecond intervals from 1601, the start of a `FILETIME`, to 1970.
const FILETIME_AT_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

// The nanoseconds in one `FILETIME` interval.
const NANOSECONDS_PER_INTERVAL: u128 = 100;

// No flag: a synchronization timer, which a finished wait resets, with the default resolution.
const SYNCHRONIZATION_TIMER: u32 = 0;

/// The system's wall clock and its timer on Windows.
pub struct WallClockTimer {
    timer: Arc<OwnedHandle>,
    // Notifies at the timer's firing; set again by each arming, since a wait that notified
    // waits no more.
    wait: HandleWait,
}

/// A one-shot wake held only by this service. Closing its last handle also removes
/// the timer if the process ends before cancellation.
pub struct WakeTimer(OwnedHandle);

impl WakeTimer {
    /// Takes a one-shot firing without waiting. Fails if Windows cannot report the signal.
    pub fn take_signal(&mut self) -> io::Result<bool> {
        // SAFETY: the private handle stays open and only this check consumes its signal.
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            result => Err(io::Error::other(format!(
                "unexpected timer wait result {result}"
            ))),
        }
    }
}

impl Drop for WakeTimer {
    fn drop(&mut self) {
        if let Err(error) = cancel(&self.0) {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not cancel a scheduled wake before closing the timer"
            );
        }
    }
}

fn create_timer() -> io::Result<OwnedHandle> {
    // SAFETY: no attributes and no name, so the handle is private and not inheritable.
    let raw_timer = unsafe {
        CreateWaitableTimerExW(
            ptr::null(),
            ptr::null(),
            SYNCHRONIZATION_TIMER,
            TIMER_ALL_ACCESS,
        )
    };
    if raw_timer.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just created and is owned by nothing else.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw_timer) })
}

fn set_timer(timer: &OwnedHandle, instant: SystemTime, resume: bool) -> io::Result<()> {
    // A positive due time is absolute, in UTC.
    let due_time = file_time(instant);
    // Windows can report unsupported resume even when arming succeeds. Clear a
    // stale last error and inspect it immediately on this thread.
    // SAFETY: the timer and due time stay live across the call, with no callback.
    unsafe {
        if resume {
            SetLastError(ERROR_SUCCESS);
        }
        if SetWaitableTimer(
            timer.as_raw_handle(),
            &raw const due_time,
            0,
            None,
            ptr::null(),
            i32::from(resume),
        ) == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        if resume && GetLastError() == ERROR_NOT_SUPPORTED {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn cancel(timer: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the handle is the timer's own.
    if unsafe { CancelWaitableTimer(timer.as_raw_handle()) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl WallClockTimer {
    /// A timer armed for no instant. Fails when the system refuses the timer or the wait on it.
    pub fn new() -> io::Result<Self> {
        let timer = Arc::new(create_timer()?);
        let wait = HandleWait::new(Arc::clone(&timer))?;
        Ok(Self { timer, wait })
    }
}

impl WallClock for WallClockTimer {
    fn wake_for_reset(&self, reset: SystemTime) -> io::Result<Option<WakeTimer>> {
        let Ok(ahead) = reset.duration_since(self.now()) else {
            return Ok(None);
        };
        let lead = Duration::from_mins(1);
        if ahead <= lead || ahead > Duration::from_hours(8 * 24) {
            return Ok(None);
        }
        let timer = create_timer()?;
        set_timer(&timer, reset - lead, true)?;
        Ok(Some(WakeTimer(timer)))
    }

    fn arm(&self, instant: SystemTime) -> io::Result<()> {
        self.wait.set();
        set_timer(&self.timer, instant, false)
    }

    fn disarm(&self) -> io::Result<()> {
        cancel(&self.timer)
    }

    fn wait(&self) -> WallClockWait<'_> {
        Box::pin(async move {
            self.wait.notified().await;
            Ok(())
        })
    }
}

/// A Windows file time rounded up to the next 100 ns tick, clamped from 1970 to the last tick.
pub(crate) fn file_time(instant: SystemTime) -> i64 {
    let since_epoch = instant.duration_since(UNIX_EPOCH).unwrap_or_default();
    let intervals = since_epoch.as_nanos().div_ceil(NANOSECONDS_PER_INTERVAL);
    i64::try_from(intervals)
        .ok()
        .and_then(|intervals| intervals.checked_add(FILETIME_AT_UNIX_EPOCH))
        .unwrap_or(i64::MAX)
}
