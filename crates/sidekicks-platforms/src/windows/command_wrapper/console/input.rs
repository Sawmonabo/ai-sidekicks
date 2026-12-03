//! Reads raw key input from the outer Windows console as UTF-8.

use std::char::{self, REPLACEMENT_CHARACTER};
use std::io::{self, PipeWriter, Write as _};
use std::os::windows::io::RawHandle;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::Console::ReadConsoleW;

use super::is_canceled;

const READ_UNITS: usize = 1024;

/// Copies an outer console read, retaining a surrogate pair split between two reads.
pub(super) fn copy_console_input(
    handle: RawHandle,
    mut destination: &PipeWriter,
    stop: &AtomicBool,
    on_activity: &impl Fn(),
) -> io::Result<()> {
    let mut units = [0_u16; READ_UNITS];
    let mut text = String::with_capacity(READ_UNITS * 3);
    let mut carried = 0;
    while !stop.load(Ordering::Acquire) {
        let target = &mut units[carried..];
        let length = u32::try_from(target.len()).expect("the console read buffer fits a u32");
        let mut count = 0_u32;
        // SAFETY: the borrowed input handle is live and the read writes only the given buffer.
        // No control record is supplied, so an outer Ctrl+Z reaches the inner console.
        if unsafe {
            ReadConsoleW(
                handle,
                target.as_mut_ptr().cast(),
                length,
                &raw mut count,
                ptr::null(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            return if is_canceled(&error, stop) {
                Ok(())
            } else {
                Err(error)
            };
        }
        if count == 0 {
            return Ok(());
        }
        let total = carried + count as usize;
        let last = units[total - 1];
        carried = usize::from((0xd800..=0xdbff).contains(&last));
        text.clear();
        text.extend(
            char::decode_utf16(units[..total - carried].iter().copied())
                .map(|character| character.unwrap_or(REPLACEMENT_CHARACTER)),
        );
        if !text.is_empty() {
            destination.write_all(text.as_bytes())?;
            on_activity();
        }
        units[0] = last;
    }
    Ok(())
}
