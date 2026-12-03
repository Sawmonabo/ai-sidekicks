//! The wait recorded by Windows for a thread of the wrapper's own command.

use std::io::{self, ErrorKind};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle, BorrowedHandle, FromRawHandle as _, OwnedHandle,
};
use std::ptr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadLastSystemCall};
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INVALID_HANDLE, FALSE, HANDLE, NTSTATUS,
    RtlNtStatusToDosError, STATUS_NO_MORE_ENTRIES, STATUS_UNSUCCESSFUL, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetThreadIOPendingFlag, PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION, SetEvent,
    THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, WaitForSingleObject,
};
use windows_sys::{s, w};

use super::command::OwnedCommand;
use crate::windows::error_codes::win32_code;
use crate::windows::pinned_process::{PinnedProcess, current_process, open_process};
use crate::windows::terminal::read_input_event_count;

const CALIBRATION_WAIT: u32 = 125;

// Windows must return the entire native record before the code uses it.
#[repr(C)]
#[derive(Default)]
struct LastSystemCall {
    argument: usize,
    number: u16,
    wait_time: u64,
}

type NextThread = unsafe extern "system" fn(HANDLE, HANDLE, u32, u32, u32, *mut HANDLE) -> NTSTATUS;

pub(super) fn has_pending_console_read(
    command: &OwnedCommand,
    members: &[PinnedProcess],
) -> io::Result<bool> {
    let next_thread = find_next_thread()?;
    let mut refused = None;
    let mut single_wait_call = None;
    for member in members {
        match command
            .check_access(member)
            .and_then(|()| process_reads_console(next_thread, member, &mut single_wait_call))
        {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(error) => refused = Some(error),
        }
    }
    refused.map_or(Ok(false), Err)
}

fn find_next_thread() -> io::Result<NextThread> {
    // SAFETY: the module name is a static, NUL-terminated wide string. Ntdll lives for the process.
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) };
    if ntdll.is_null() {
        return Err(io::Error::last_os_error());
    }
    // This native export has no SDK binding and may be absent on an unsupported Windows build.
    // SAFETY: ntdll remains loaded and the export name is static and NUL-terminated.
    let address = unsafe { GetProcAddress(ntdll, s!("NtGetNextThread")) }.ok_or_else(|| {
        io::Error::new(
            ErrorKind::Unsupported,
            "Windows has no per-process thread enumeration",
        )
    })?;
    // SAFETY: the address names the ntdll export with the NextThread ABI.
    Ok(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, NextThread>(address) })
}

fn process_reads_console(
    next_thread: NextThread,
    member: &PinnedProcess,
    single_wait_call: &mut Option<u16>,
) -> io::Result<bool> {
    let process = open_process(member.id(), PROCESS_QUERY_INFORMATION)?;
    let mut previous = None;
    let mut refused = None;
    while let Some(thread) = next_owned_thread(next_thread, process.as_handle(), previous.as_ref())?
    {
        match reads_console(member, thread.as_handle(), single_wait_call) {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(error) => refused = Some(error),
        }
        previous = Some(thread);
    }
    refused.map_or(Ok(false), Err)
}

fn next_owned_thread(
    next_thread: NextThread,
    process: BorrowedHandle<'_>,
    previous: Option<&OwnedHandle>,
) -> io::Result<Option<OwnedHandle>> {
    let previous = previous.map_or(ptr::null_mut(), AsRawHandle::as_raw_handle);
    let mut result = ptr::null_mut();
    // The last-call query requires GET_CONTEXT even though it does not read the thread context.
    // SAFETY: this enumerates threads only of the verified, pinned process. The optional thread
    // came from the same enumeration and the output pointer names a live local.
    let status = unsafe {
        next_thread(
            process.as_raw_handle(),
            previous,
            THREAD_QUERY_INFORMATION | THREAD_GET_CONTEXT,
            0,
            0,
            &raw mut result,
        )
    };
    match status {
        // SAFETY: the successful call opened a new handle owned by nothing else.
        0 => Ok(Some(unsafe { OwnedHandle::from_raw_handle(result) })),
        STATUS_NO_MORE_ENTRIES => Ok(None),
        status => Err(thread_error(status)),
    }
}

fn reads_console(
    member: &PinnedProcess,
    thread: BorrowedHandle<'_>,
    single_wait_call: &mut Option<u16>,
) -> io::Result<bool> {
    let was_pending = is_io_pending(thread)?;
    let Some(before) = read_kernel_wait(thread)? else {
        return Ok(false);
    };
    if !was_pending && single_wait_call.is_some_and(|number| number != before.number) {
        return Ok(false);
    }
    let candidate = match duplicate_wait_handle(member, before.argument) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return Ok(false),
        Err(error) if win32_code(&error) == Some(ERROR_INVALID_HANDLE) => return Ok(false),
        Err(error) => return Err(error),
    };
    // SAFETY: the query reads only the type of this live handle.
    if unsafe { GetFileType(candidate.as_raw_handle()) } != FILE_TYPE_CHAR {
        return Ok(false);
    }
    // The console queues pending I/O on input reads and output writes. A successful event-count
    // query identifies input, unlike GetConsoleMode. It also shows the console can serve further
    // requests while this thread waits, which a console stalled on output cannot do.
    match read_input_event_count(candidate.as_handle()) {
        Ok(0) => (),
        Ok(_) => return Ok(false),
        Err(error) if win32_code(&error) == Some(ERROR_INVALID_HANDLE) => return Ok(false),
        Err(error) => return Err(error),
    }
    if !was_pending {
        // An input handle is signaled when it receives an event. Some readers wait for that
        // signal before reading. Exclude other calls which just happened to name this handle.
        let number = if let Some(number) = *single_wait_call {
            number
        } else {
            let number = measure_single_handle_wait()?;
            *single_wait_call = Some(number);
            number
        };
        if number != before.number {
            return Ok(false);
        }
    }
    if is_io_pending(thread)? != was_pending {
        return Ok(false);
    }
    Ok(read_kernel_wait(thread)?.is_some_and(|after| {
        after.argument == before.argument
            && after.number == before.number
            && after.wait_time >= before.wait_time
    }))
}

fn is_io_pending(thread: BorrowedHandle<'_>) -> io::Result<bool> {
    let mut pending = FALSE;
    // SAFETY: the thread is open for query and Windows writes a live Boolean.
    if unsafe { GetThreadIOPendingFlag(thread.as_raw_handle(), &raw mut pending) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(pending != FALSE)
}

fn read_kernel_wait(thread: BorrowedHandle<'_>) -> io::Result<Option<LastSystemCall>> {
    let mut call = LastSystemCall::default();
    let mut written = 0;
    let expected = u32::try_from(size_of::<LastSystemCall>()).expect("record size fits in u32");
    // SAFETY: the thread is open and both buffers are live and of the specified sizes.
    let status = unsafe {
        NtQueryInformationThread(
            thread.as_raw_handle(),
            ThreadLastSystemCall,
            (&raw mut call).cast(),
            expected,
            &raw mut written,
        )
    };
    if status == STATUS_UNSUCCESSFUL {
        return Ok(None);
    }
    if status != 0 {
        return Err(thread_error(status));
    }
    if written != expected {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Windows changed its thread wait record",
        ));
    }
    Ok((call.argument != 0 && call.wait_time != 0).then_some(call))
}

fn thread_error(status: NTSTATUS) -> io::Error {
    // SAFETY: this converts a plain NTSTATUS value and does not access a process.
    let code = unsafe { RtlNtStatusToDosError(status) };
    i32::try_from(code).map_or_else(io::Error::other, io::Error::from_raw_os_error)
}

fn measure_single_handle_wait() -> io::Result<u16> {
    // SAFETY: a new unnamed, nonsignaled event with default security and no external handles.
    let raw_event = unsafe { CreateEventW(ptr::null(), FALSE, FALSE, ptr::null()) };
    if raw_event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call opened a new handle owned by nothing else.
    let event = Arc::new(unsafe { OwnedHandle::from_raw_handle(raw_event) });
    let shared = Arc::clone(&event);
    let waiter = thread::Builder::new().spawn(move || {
        // SAFETY: the process owns the shared event, which outlives the bounded native wait.
        match unsafe { WaitForSingleObject(shared.as_raw_handle(), CALIBRATION_WAIT) } {
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    })?;
    let deadline = Instant::now() + Duration::from_millis(u64::from(CALIBRATION_WAIT));
    let result = loop {
        match read_kernel_wait(waiter.as_handle()) {
            Ok(Some(call)) if call.argument == event.as_raw_handle().addr() => {
                break Ok(call.number);
            }
            Err(error) => break Err(error),
            _ if Instant::now() >= deadline => {
                break Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "Windows did not report its handle wait",
                ));
            }
            _ => thread::sleep(Duration::from_millis(1)),
        }
    };
    // SAFETY: this is the helper's own live event and the only thread waiting on it is joined.
    let signal = if unsafe { SetEvent(event.as_raw_handle()) } == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // A thread's panic payload can be any type and need not be displayable.
    waiter.join().map_err(|_panic_payload| {
        io::Error::other("the wait calibration thread ended unexpectedly")
    })??;
    signal?;
    result
}

fn duplicate_wait_handle(
    member: &PinnedProcess,
    argument: usize,
) -> io::Result<Option<OwnedHandle>> {
    // A negative value can be a pseudo-handle, which names a process or thread instead.
    if isize::try_from(argument).is_err() {
        return Ok(None);
    }
    let source = open_process(member.id(), PROCESS_DUP_HANDLE)?;
    let mut duplicate = ptr::null_mut();
    // SAFETY: the source process is pinned, the target is this helper, and Windows writes a new
    // handle while leaving the original open. The opaque argument is not dereferenced.
    if unsafe {
        DuplicateHandle(
            source.as_raw_handle(),
            argument as HANDLE,
            current_process().as_raw_handle(),
            &raw mut duplicate,
            0,
            FALSE,
            DUPLICATE_SAME_ACCESS,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call opened a new handle owned by nothing else.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(duplicate) }))
}
