//! The macOS wake helper's bookings, the root program launchd starts from a property list in
//! `/Library/LaunchDaemons` when a connection reaches its socket: it books a wake from sleep one
//! minute before a time the console user's service asks for, at most eight days ahead, through
//! `IOPMSchedulePowerEvent` with `kIOPMAutoWake`, each wake tagged with the app's identifier, and
//! cancels only a wake it booked, repeating the date, tag and type it booked with. At each start it
//! takes back the wakes it booked before from the system's queue, which keeps them while the
//! helper is not running. The program includes this file by path, beside the socket's message
//! file, so it names nothing else in this crate and links only the power-event calls.

use std::time::{Duration, SystemTime};

use objc2_core_foundation::{CFArray, CFDate, CFDictionary, CFRetained, CFString, CFType};
use objc2_io_kit::{
    IOPMCancelScheduledPowerEvent, IOPMCopyScheduledPowerEvents, IOPMSchedulePowerEvent, IOReturn,
    kIOPMAutoWake, kIOPMPowerEventAppNameKey, kIOPMPowerEventTimeKey, kIOPMPowerEventTypeKey,
    kIOReturnSuccess,
};
use sidekicks_contracts::app_identity::APP_BUNDLE_IDENTIFIER;

// The library re-exports the socket's message types at its root, and the program's root names
// them too, so `crate::` reaches them in both builds.
use crate::{WakeRefusal, WakeReply, seconds_since_1970};

// The program includes this file by path, which resolves a child module beside the file rather
// than in its folder, so the path is spelled out for both builds.
#[path = "program/socket.rs"]
mod socket;

pub use socket::answer_wake_connection;

/// The name the helper's property list gives the one socket launchd holds for it, which the helper
/// asks launchd for at each start.
pub(crate) const WAKE_HELPER_SOCKET_NAME: &str = "Listeners";

#[path = "../../wake_helper/bookings.rs"]
mod bookings;

pub use bookings::{PowerEvents, WakeBookings};

/// The system's own power-event queue: each wake is `kIOPMAutoWake`, tagged with the app's bundle
/// identifier. Both calls need root.
pub struct SystemPowerEvents {
    tag: CFRetained<CFString>,
    wake_type: CFRetained<CFString>,
}

impl SystemPowerEvents {
    /// The queue, its tag and wake type made once.
    pub fn new() -> Self {
        let wake_type = kIOPMAutoWake
            .to_str()
            .expect("the wake type's name is ASCII");
        Self {
            tag: CFString::from_str(APP_BUNDLE_IDENTIFIER),
            wake_type: CFString::from_str(wake_type),
        }
    }
}

impl Default for SystemPowerEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerEvents for SystemPowerEvents {
    fn schedule_wake(&mut self, wake_at: i64) -> Result<(), IOReturn> {
        let date = power_event_date(wake_at);
        // SAFETY: the date, tag and type are live CoreFoundation objects for the call.
        let status =
            unsafe { IOPMSchedulePowerEvent(Some(&date), Some(&self.tag), Some(&self.wake_type)) };
        returned(status)
    }

    fn cancel_wake(&mut self, wake_at: i64) -> Result<(), IOReturn> {
        let date = power_event_date(wake_at);
        // SAFETY: the date, tag and type are live CoreFoundation objects for the call.
        let status = unsafe {
            IOPMCancelScheduledPowerEvent(Some(&date), Some(&self.tag), Some(&self.wake_type))
        };
        returned(status)
    }

    fn booked_wakes(&self) -> Vec<i64> {
        let Some(events) = IOPMCopyScheduledPowerEvents() else {
            return Vec::new();
        };
        // SAFETY: the queue answers an array of dictionaries keyed by strings, one per event.
        let events = unsafe {
            CFRetained::cast_unchecked::<CFArray<CFDictionary<CFString, CFType>>>(events)
        };
        let [name_key, type_key, time_key] = [
            kIOPMPowerEventAppNameKey,
            kIOPMPowerEventTypeKey,
            kIOPMPowerEventTimeKey,
        ]
        .map(|key| CFString::from_str(key.to_str().expect("an event key is ASCII")));
        let read_string = |event: &CFDictionary<CFString, CFType>, key: &CFString| {
            event.get(key)?.downcast::<CFString>().ok()
        };
        events
            .iter()
            .filter(|event| {
                read_string(event, &name_key).is_some_and(|name| *name == *self.tag)
                    && read_string(event, &type_key).is_some_and(|kind| *kind == *self.wake_type)
            })
            .filter_map(|event| {
                let date = event.get(&time_key)?.downcast::<CFDate>().ok()?;
                Some(nearest_second_since_1970(date.to_system_time()?))
            })
            .collect()
    }
}

// The whole seconds since 1970 nearest `time`, since the queue may keep a date to a fraction of a
// second; a time before 1970 reads as 0.
fn nearest_second_since_1970(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            (since.as_secs() + u64::from(since.subsec_nanos() >= 500_000_000)).cast_signed()
        })
}

// The date of a wake in whole seconds since 1970, which is in the future, so the same seconds
// always make the same date.
fn power_event_date(wake_at: i64) -> CFRetained<CFDate> {
    let since_1970 = Duration::from_secs(wake_at.unsigned_abs());
    CFDate::from_system_time(&(SystemTime::UNIX_EPOCH + since_1970))
}

fn returned(status: IOReturn) -> Result<(), IOReturn> {
    if status == kIOReturnSuccess {
        Ok(())
    } else {
        Err(status)
    }
}
