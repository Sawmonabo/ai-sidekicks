//! The wait recorded by Windows for a thread of the wrapper's own command.

use std::ffi::c_void;
use std::io::{self, ErrorKind};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle,
};
use std::ptr;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, FALSE, HANDLE, INVALID_HANDLE_VALUE, NTSTATUS, RtlNtStatusToDosError,
    STATUS_UNSUCCESSFUL, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetProcessIdOfThread, GetThreadIOPendingFlag, OpenThread, PROCESS_DUP_HANDLE,
    SetEvent, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, WaitForSingleObject,
};
use windows_sys::{s, w};

use super::command::OwnedCommand;
use crate::windows::error_codes::win32_code;
use crate::windows::pinned_process::{PinnedProcess, current_process, open_process};
use crate::windows::terminal::read_input_event_count;

// `ThreadLastSystemCall`: the native layout includes a pointer-sized first argument and padding
// before its 64-bit wait time. Windows must return the whole record before the code uses it.
const LAST_SYSTEM_CALL: i32 = 21;
const CALIBRATION_WAIT: u32 = 125;

#[repr(C)]
#[derive(Default)]
struct LastSystemCall {
    argument: usize,
    number: u16,
    wait_time: u64,
}

type QueryThread = unsafe extern "system" fn(HANDLE, i32, *mut c_void, u32, *mut u32) -> NTSTATUS;

pub(super) fn has_pending_console_read(
    command: &OwnedCommand,
    members: &[PinnedProcess],
) -> io::Result<bool> {
    let query = find_thread_query()?;
    let mut refused = None;
    let mut single_wait_call = None;
    let threads = member_threads(members)?;
    for member in members {
        let pid = member.id();
        if let Err(error) = command.check_access(member) {
            refused = Some(error);
            continue;
        }
        for &(_, thread_id) in threads.iter().filter(|(owner, _)| *owner == pid) {
            match reads_console(query, pid, thread_id, &mut single_wait_call) {
                Ok(true) => return Ok(true),
                Ok(false) => (),
                Err(error) => refused = Some(error),
            }
        }
    }
    refused.map_or(Ok(false), Err)
}

fn find_thread_query() -> io::Result<QueryThread> {
    // SAFETY: the module name is a static, NUL-terminated wide string. Ntdll lives for the process.
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll")) };
    if ntdll.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ntdll remains loaded and the export name is static and NUL-terminated.
    let address = unsafe { GetProcAddress(ntdll, s!("NtQueryInformationThread")) }
        .ok_or_else(io::Error::last_os_error)?;
    // SAFETY: the address names the Windows kernel query with this documented signature.
    Ok(unsafe { std::mem::transmute(address) })
}

fn reads_console(
    query: QueryThread,
    pid: u32,
    thread_id: u32,
    single_wait_call: &mut Option<u16>,
) -> io::Result<bool> {
    // The last-call query itself requires GET_CONTEXT, even though it reads no thread context.
    // SAFETY: this opens an owned command's thread without suspending or changing it.
    let raw_thread = unsafe {
        OpenThread(
            THREAD_QUERY_INFORMATION | THREAD_GET_CONTEXT,
            FALSE,
            thread_id,
        )
    };
    if raw_thread.is_null() {
        return past_thread_error(io::Error::last_os_error());
    }
    // SAFETY: the successful call opened a new handle owned by nothing else.
    let thread = unsafe { OwnedHandle::from_raw_handle(raw_thread) };
    // SAFETY: the new thread handle remains open, preventing the id from being reused.
    let owner = unsafe { GetProcessIdOfThread(thread.as_raw_handle()) };
    if owner == 0 {
        return Err(io::Error::last_os_error());
    }
    if owner != pid {
        return Ok(false);
    }
    let was_pending = is_io_pending(thread.as_handle())?;
    let Some(before) = read_kernel_wait(query, thread.as_handle())? else {
        return Ok(false);
    };
    if !was_pending && single_wait_call.is_some_and(|number| number != before.number) {
        return Ok(false);
    }
    let candidate = match duplicate_wait_handle(pid, before.argument) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return Ok(false),
        Err(error) if !was_pending && win32_code(&error) == Some(ERROR_INVALID_HANDLE) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    // SAFETY: the query reads only the type of this live handle.
    if unsafe { GetFileType(candidate.as_raw_handle()) } != FILE_TYPE_CHAR {
        return Ok(false);
    }
    // The console queues pending I/O on input reads and output writes. A successful event-count
    // query identifies input, unlike GetConsoleMode. It also shows the console can serve further
    // requests while this thread waits, which a console stalled on output cannot do.
    if read_input_event_count(candidate.as_handle())? != 0 {
        return Ok(false);
    }
    if !was_pending {
        // An input handle is signaled when it receives an event. Some readers wait for that
        // signal before reading. Exclude other calls which just happened to name this handle.
        let number = match *single_wait_call {
            Some(number) => number,
            None => {
                let number = measure_single_handle_wait(query)?;
                *single_wait_call = Some(number);
                number
            }
        };
        if number != before.number {
            return Ok(false);
        }
    }
    if is_io_pending(thread.as_handle())? != was_pending {
        return Ok(false);
    }
    Ok(
        read_kernel_wait(query, thread.as_handle())?.is_some_and(|after| {
            after.argument == before.argument
                && after.number == before.number
                && after.wait_time >= before.wait_time
        }),
    )
}

fn is_io_pending(thread: BorrowedHandle<'_>) -> io::Result<bool> {
    let mut pending = FALSE;
    // SAFETY: the thread is open for query and Windows writes a live Boolean.
    if unsafe { GetThreadIOPendingFlag(thread.as_raw_handle(), &raw mut pending) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(pending != FALSE)
}

fn read_kernel_wait(
    query: QueryThread,
    thread: BorrowedHandle<'_>,
) -> io::Result<Option<LastSystemCall>> {
    let mut call = LastSystemCall::default();
    let mut written = 0;
    let expected = u32::try_from(size_of::<LastSystemCall>()).expect("record size fits in u32");
    // SAFETY: the thread is open and both buffers are live and of the specified sizes.
    let status = unsafe {
        query(
            thread.as_raw_handle(),
            LAST_SYSTEM_CALL,
            (&raw mut call).cast(),
            expected,
            &raw mut written,
        )
    };
    if status == STATUS_UNSUCCESSFUL {
        return Ok(None);
    }
    if status != 0 {
        // SAFETY: this converts a plain NTSTATUS value and does not access a process.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(
            i32::try_from(code).map_err(io::Error::other)?,
        ));
    }
    if written != expected {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Windows changed its thread wait record",
        ));
    }
    Ok((call.argument != 0 && call.wait_time != 0).then_some(call))
}

fn measure_single_handle_wait(query: QueryThread) -> io::Result<u16> {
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
        match read_kernel_wait(query, waiter.as_handle()) {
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
    waiter
        .join()
        .map_err(|_| io::Error::other("the wait calibration thread ended unexpectedly"))??;
    signal?;
    result
}

fn duplicate_wait_handle(pid: u32, argument: usize) -> io::Result<Option<OwnedHandle>> {
    // A negative value can be a pseudo-handle, which names a process or thread instead.
    if isize::try_from(argument).is_err() {
        return Ok(None);
    }
    let source = open_process(pid, PROCESS_DUP_HANDLE)?;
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

fn member_threads(members: &[PinnedProcess]) -> io::Result<Vec<(u32, u32)>> {
    // SAFETY: this snapshot takes just a flag and a process id unused by that flag.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw_snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call opened a new handle owned by nothing else.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw_snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(size_of::<THREADENTRY32>()).expect("entry size fits in u32"),
        ..THREADENTRY32::default()
    };
    // SAFETY: the snapshot is open and the entry holds the size of its live buffer.
    let mut has_entry = unsafe { Thread32First(snapshot.as_raw_handle(), &raw mut entry) };
    let mut threads = Vec::new();
    while has_entry != FALSE {
        if members
            .iter()
            .any(|member| member.id() == entry.th32OwnerProcessID)
        {
            threads.push((entry.th32OwnerProcessID, entry.th32ThreadID));
        }
        // SAFETY: the same open snapshot and entry buffer are live for each next read.
        has_entry = unsafe { Thread32Next(snapshot.as_raw_handle(), &raw mut entry) };
    }
    let error = io::Error::last_os_error();
    if win32_code(&error) != Some(ERROR_NO_MORE_FILES) {
        return Err(error);
    }
    Ok(threads)
}

fn past_thread_error(error: io::Error) -> io::Result<bool> {
    if win32_code(&error) == Some(ERROR_INVALID_PARAMETER) {
        Ok(false)
    } else {
        Err(error)
    }
}
