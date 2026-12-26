//! A child leading a tree of its own on Windows: in a job of its own that opens no console window
//! and that closing the daemon's handle does not end, whose tree ends by ending that job, and the
//! read of what its output pipes hold at its exit.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::time::Duration;

use ::windows::Win32::System::Threading::PROCESS_CREATION_FLAGS;
use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::child_tree::{ChildTreeOutputError, OUTPUT_READ_CHUNK, check_output_bound};
use crate::windows::error_codes::win32_code;

/// Give the blocking thread time to start or complete its read between cancellation attempts.
const READ_START_WAIT: Duration = Duration::from_millis(20);

/// How many times to cancel before reporting an unconfirmed read.
const CANCEL_ATTEMPTS: u32 = 5;

/// Starts `command` in a job of its own that opens no console window and that closing its handle
/// does not end, so a process the child leaves behind runs on after a normal exit. Fails with the
/// spawn's error or the job's.
pub(crate) fn spawn_child_tree_process(
    mut command: Command,
    _daemon_pid: u32,
    spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
) -> io::Result<Box<dyn ChildWrapper>> {
    command.kill_on_drop(true);
    let mut wrap = CommandWrap::from(command);
    // The job sets the creation flags itself, from this wrapper alone.
    wrap.wrap(CreationFlags(PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW)))
        .wrap(JobObject);
    wrap.spawn_with(spawn)
}

/// Ends every process in the child's job on this thread. Fails with the system's error.
pub(crate) fn end_child_tree_now(process: &mut dyn ChildWrapper) -> io::Result<()> {
    process.start_kill()
}

/// Recover the last blocking read, then drain only the bytes the pipe already holds.
/// Never wait for a descendant to close the pipe. Fail on an unresolved read, a short
/// drain, an I/O error or output beyond `bound`.
pub(crate) async fn read_output_left_at_exit(
    stream: Option<&mut (impl AsyncRead + AsRawHandle + Unpin)>,
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    let Some(stream) = stream else {
        return Ok(());
    };
    collect_canceled_read(stream, into, bound).await?;
    let mut held = bytes_held(stream).map_err(ChildTreeOutputError::Io)?;
    let until = tokio::time::Instant::now() + READ_START_WAIT * CANCEL_ATTEMPTS;
    while held > 0 {
        let length = usize::try_from(held)
            .expect("a pipe's held count fits in memory")
            .min(OUTPUT_READ_CHUNK);
        into.reserve(length);
        let mut chunk = (&mut *stream).take(length as u64);
        let count = tokio::time::timeout_at(until, chunk.read_buf(into))
            .await
            .map_err(|error| ChildTreeOutputError::Io(error.into()))?
            .map_err(ChildTreeOutputError::Io)?;
        if count == 0 {
            return Err(ChildTreeOutputError::Io(
                io::ErrorKind::UnexpectedEof.into(),
            ));
        }
        check_output_bound(into, bound)?;
        held -= u32::try_from(count).expect("a chunk fits in a pipe's held count");
    }
    Ok(())
}

// Tokio can still have a blocking read queued when the leader exits. Only an actual
// completion or an observed abort leaves the pipe safe to inspect. A successful cancel
// request alone does not confirm which of those happened.
async fn collect_canceled_read(
    stream: &mut (impl AsyncRead + AsRawHandle + Unpin),
    into: &mut Vec<u8>,
    bound: usize,
) -> Result<(), ChildTreeOutputError> {
    for _ in 0..CANCEL_ATTEMPTS {
        cancel_reads(stream).map_err(ChildTreeOutputError::Io)?;
        // A read under way was sized to one chunk, so this much room takes all it read.
        into.reserve(OUTPUT_READ_CHUNK);
        let mut chunk = (&mut *stream)
            .take(u64::try_from(OUTPUT_READ_CHUNK).expect("a chunk's size fits in 64 bits"));
        let Ok(read) = tokio::time::timeout(READ_START_WAIT, chunk.read_buf(into)).await else {
            continue;
        };
        return match read {
            Ok(_count) => check_output_bound(into, bound),
            Err(error) if win32_code(&error) == Some(ERROR_OPERATION_ABORTED) => Ok(()),
            Err(error) => Err(ChildTreeOutputError::Io(error)),
        };
    }
    Err(ChildTreeOutputError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "the final child output read did not finish",
    )))
}

// Ask Windows to cancel any pending read. A queued read may not have started yet.
fn cancel_reads(stream: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: the handle is the pipe end `stream` owns, open for the whole call, and a null
    // overlapped pointer cancels every read under way on it. The end is opened overlapped, so the
    // cancel reaches a read another thread waits on.
    let is_canceled = unsafe { CancelIoEx(stream.as_raw_handle(), ptr::null()) };
    if is_canceled != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if win32_code(&error) == Some(ERROR_NOT_FOUND) {
        return Ok(());
    }
    Err(error)
}

// How many bytes the pipe `stream` reads holds now; 0 once it is empty and every writer closed it.
fn bytes_held(stream: &impl AsRawHandle) -> io::Result<u32> {
    let mut held = 0;
    // SAFETY: the handle is the pipe end `stream` owns, open for the whole call, and no read is
    // under way on it, so no blocking read's wait on the handle can wake at this call's end; no
    // bytes are copied, so no buffer is passed, and `held` outlives the call.
    let is_peeked = unsafe {
        PeekNamedPipe(
            stream.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &raw mut held,
            ptr::null_mut(),
        )
    };
    if is_peeked != 0 {
        return Ok(held);
    }
    let error = io::Error::last_os_error();
    if win32_code(&error) == Some(ERROR_BROKEN_PIPE) {
        return Ok(0);
    }
    Err(error)
}
