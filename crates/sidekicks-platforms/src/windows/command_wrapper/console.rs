//! The nested Windows console and its byte relay to the executor's terminal.

use std::ffi::OsStr;
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read as _, Write as _};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle, FromRawHandle as _, OwnedHandle, RawHandle,
};
use std::os::windows::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_INVALID_HANDLE, ERROR_NO_DATA, ERROR_NOT_FOUND,
    ERROR_OPERATION_ABORTED, FALSE, INVALID_HANDLE_VALUE, S_OK, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, COORD, ClosePseudoConsole, CreatePseudoConsole,
    DISABLE_NEWLINE_AUTO_RETURN, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, HPCON, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleMode,
};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResumeThread, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows_sys::w;

use crate::windows::command_party::take_command_party_exit_reporter;
use crate::windows::pinned_process::read_exit_code;
use crate::windows::process_containment::{job_has_active_processes, set_job_limits};

use super::launch;

pub(super) mod hidden_input;
mod input;

// On a real console, read the visible dimensions. Only redirected streams use this size.
const REDIRECTED_SIZE: WindowSize = WindowSize {
    num_lines: 24,
    num_cols: 80,
    cell_width: 0,
    cell_height: 0,
};
const COPY_BYTES: usize = 4096;
const IO_CANCEL_CHECK_MS: u32 = 10;
const OUTPUT_DRAIN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
enum RelayEnd<'a> {
    Process(RawHandle),
    Output(&'a OutputWrites),
}

struct OutputCopy {
    thread: CopyThread,
    writes: Arc<OutputWrites>,
}

struct OutputWrites {
    changed: OwnedHandle,
    writing: AtomicBool,
    observing: AtomicBool,
}

struct CopyThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

struct PseudoConsole {
    handle: HPCON,
    attachment_pipes: Option<(PipeReader, PipeWriter)>,
}

/// The original standard-input mode, restored when the wrapper leaves raw input.
struct RawStandardInput(ConsoleMode);

struct ConsoleMode {
    handle: RawHandle,
    saved: Option<CONSOLE_MODE>,
}

type ReleasePseudoConsole = unsafe extern "system" fn(HPCON) -> i32;

/// Captures a short read-only command whose redirected output was empty. The job closes on
/// cancellation, releasing the console and the blocking pipe read even if the command hangs.
pub(crate) async fn capture_command_console(
    spawner: &crate::Spawner,
    command: Command,
    limit: u64,
    before_resume: impl FnOnce() -> io::Result<()>,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let (mut console, input, output, launched) = spawner
        .run(move || {
            let (console, input, output) = PseudoConsole::open(WindowSize {
                num_cols: 512,
                ..REDIRECTED_SIZE
            })?;
            let launched = launch::start(&command, None, Some(console.handle), None)?;
            Ok::<_, io::Error>((console, input, output, launched))
        })
        .await??;
    let drain = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        output.take(limit).read_to_end(&mut bytes)?;
        Ok::<_, io::Error>(bytes)
    });
    before_resume()?;
    // SAFETY: the thread belongs to this process launch and is still suspended.
    if unsafe { ResumeThread(launched.thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    let _released = console.finish_attachment();
    let status = crate::windows::lasting_child::wait_for_exit(Arc::new(launched.process)).await?;
    drop(launched.job);
    drop(input);
    drop(console);
    let output = drain.await.map_err(io::Error::other)??;
    Ok((status, output))
}

/// Runs an executable in a private `ConPTY` sized to the outer console. Reports the native
/// command id, the command's exit status, and when forwarded input or output reaches its
/// destination. The relay can stay open after reporting the initial process's exit.
/// Fails with a native error when the console, process or byte relay cannot run.
pub(crate) fn run_command_console(
    command: &Command,
    argument_zero: Option<&OsStr>,
    memory_group: Option<&str>,
    on_started: impl FnOnce(u32),
    on_ended: impl FnOnce(ExitStatus),
    on_activity: impl Fn() + Send + Sync + 'static,
) -> io::Result<ExitStatus> {
    let reporter = take_command_party_exit_reporter()?;
    let report_exit = |status| {
        on_ended(status);
        reporter.map_or(Ok(()), |reporter| reporter.report(status))
    };
    let size = read_standard_input_window_size()?.unwrap_or(REDIRECTED_SIZE);
    let input_mode = RawStandardInput::enter()?;
    let output_mode = ConsoleMode::enter(
        STD_OUTPUT_HANDLE,
        0,
        ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN,
    )?;
    let writes = Arc::new(OutputWrites::new()?);
    let tracked_writes = Arc::clone(&writes);
    let (mut console, input, output) = PseudoConsole::open(size)?;
    // Closing ConPTY input sends CTRL_CLOSE_EVENT, even when only the outer input reached EOF.
    let inner_input = Arc::new(input);
    let relay_input = Arc::clone(&inner_input);

    // The output pipe is serviced even while CreateProcess and ClosePseudoConsole are working.
    let on_activity = Arc::new(on_activity);
    let output_activity = Arc::clone(&on_activity);
    let thread = CopyThread::spawn("command output", move |stop| {
        copy_output(output, &stop, &tracked_writes, output_activity.as_ref())
    })?;
    let mut output = OutputCopy { thread, writes };
    let result = relay(
        |handle| launch::start(command, argument_zero, Some(handle), memory_group),
        on_started,
        report_exit,
        &mut console,
        || {
            CopyThread::spawn("command input", move |stop| {
                copy_input(&relay_input, &stop, on_activity.as_ref())
            })
        },
        &mut output,
    );
    let drained = drain_and_close(console, output.thread);
    drop(inner_input);
    let restored_output = output_mode.map_or(Ok(()), ConsoleMode::restore);
    let restored_input = input_mode.map_or(Ok(()), RawStandardInput::leave);
    let (status, _exited_process) = result?;
    drained?;
    restored_output?;
    restored_input?;
    Ok(status)
}

fn relay(
    start: impl FnOnce(HPCON) -> io::Result<launch::ConsoleCommand>,
    on_started: impl FnOnce(u32),
    report_exit: impl FnOnce(ExitStatus) -> io::Result<()>,
    console: &mut PseudoConsole,
    start_input: impl FnOnce() -> io::Result<CopyThread>,
    output: &mut OutputCopy,
) -> io::Result<(ExitStatus, OwnedHandle)> {
    let launch::ConsoleCommand {
        process,
        thread,
        job,
        id,
    } = start(console.handle)?;
    let mut input = start_input()?;
    on_started(id);
    // SAFETY: the thread is the main thread of our suspended command.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    drop(thread);

    let result = (|| {
        let releases_on_last_client = console.finish_attachment();
        wait_for_relay(
            RelayEnd::Process(process.as_raw_handle()),
            &mut input,
            &mut output.thread,
        )?;
        let status = ExitStatus::from_raw(read_exit_code(process.as_handle())?);
        report_exit(status)?;
        // A console descendant can keep using its input and output after the initial command exits.
        if releases_on_last_client && job_has_active_processes(job.as_handle())? {
            output.writes.observe();
            wait_for_relay(
                RelayEnd::Output(&output.writes),
                &mut input,
                &mut output.thread,
            )?;
        }
        // A natural exit keeps detached descendants, still in the executor's job.
        set_job_limits(job.as_handle(), 0)?;
        Ok::<_, io::Error>(status)
    })();
    drop(job);
    let input_result = input.stop();
    let status = result?;
    input_result?;
    Ok((status, process))
}

fn wait_for_relay(
    end: RelayEnd<'_>,
    input: &mut CopyThread,
    output: &mut CopyThread,
) -> io::Result<()> {
    let (process, writes) = match end {
        RelayEnd::Process(process) => (Some(process), None),
        RelayEnd::Output(writes) => (None, Some(writes)),
    };
    loop {
        if process.is_none() && output.thread.is_none() {
            return Ok(());
        }
        let mut handles = [std::ptr::null_mut(); 3];
        let mut count = 0;
        // The process comes first, so simultaneous exit and I/O completion handles exit first.
        let input_handle = input.thread.as_ref().map(AsRawHandle::as_raw_handle);
        let output_handle = output.thread.as_ref().map(AsRawHandle::as_raw_handle);
        let progress = writes.map(|writes| writes.changed.as_raw_handle());
        for handle in [process, input_handle, output_handle, progress]
            .into_iter()
            .flatten()
        {
            handles[count] = handle;
            count += 1;
        }
        let count = u32::try_from(count).expect("at most three handles are waited on");
        let timeout = if writes.is_some_and(OutputWrites::is_writing) {
            duration_ms(OUTPUT_DRAIN)
        } else {
            INFINITE
        };
        // SAFETY: the count matches the initialized part of the array, and all handles remain open.
        let index = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout) };
        if index == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        if index == WAIT_TIMEOUT {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "the command's outer console stopped accepting output",
            ));
        }
        if process.is_some() && index == WAIT_OBJECT_0 {
            return Ok(());
        }
        if progress.is_some() && index == WAIT_OBJECT_0 + count - 1 {
            continue;
        }
        let first_copy = WAIT_OBJECT_0 + u32::from(process.is_some());
        let finished = if input_handle.is_some() && index == first_copy {
            &mut *input
        } else {
            &mut *output
        };
        finished.join()?;
    }
}

impl OutputWrites {
    fn new() -> io::Result<Self> {
        // SAFETY: the event is unnamed, private, auto-reset, and initially clear.
        let event = unsafe { CreateEventW(std::ptr::null(), FALSE, FALSE, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            // SAFETY: CreateEventW returned a new handle owned here alone.
            changed: unsafe { OwnedHandle::from_raw_handle(event) },
            writing: AtomicBool::new(false),
            observing: AtomicBool::new(false),
        })
    }

    fn observe(&self) {
        self.observing.store(true, Ordering::SeqCst);
    }

    fn is_writing(&self) -> bool {
        self.writing.load(Ordering::SeqCst)
    }

    fn set_writing(&self, writing: bool) -> io::Result<()> {
        // Either the relay sees the state on entering the wait or this write wakes it.
        self.writing.store(writing, Ordering::SeqCst);
        if !self.observing.load(Ordering::SeqCst) {
            return Ok(());
        }
        // SAFETY: this event belongs to the copier and its waiting relay.
        if unsafe { SetEvent(self.changed.as_raw_handle()) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn copy_input(
    mut destination: &PipeWriter,
    stop: &AtomicBool,
    on_activity: &impl Fn(),
) -> io::Result<()> {
    let result = if let Some((handle, _)) = console_mode(STD_INPUT_HANDLE)? {
        input::copy_console_input(handle, destination, stop, on_activity)
    } else {
        let mut source = io::stdin().lock();
        copy_until_end(&mut source, stop, |piece| {
            destination.write_all(piece)?;
            on_activity();
            Ok(())
        })
    };
    match result {
        Err(error) if is_closed_pipe(&error) || is_canceled(&error, stop) => Ok(()),
        result => result,
    }
}

fn copy_output(
    mut source: PipeReader,
    stop: &AtomicBool,
    writes: &OutputWrites,
    on_activity: &impl Fn(),
) -> io::Result<()> {
    let mut destination = io::stdout().lock();
    copy_until_end(&mut source, stop, |piece| {
        writes.set_writing(true)?;
        let forwarded = destination
            .write_all(piece)
            .and_then(|()| destination.flush());
        writes.set_writing(false)?;
        forwarded?;
        on_activity();
        Ok(())
    })
}

fn copy_until_end(
    source: &mut impl io::Read,
    stop: &AtomicBool,
    mut copy: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = [0; COPY_BYTES];
    while !stop.load(Ordering::Acquire) {
        let count = match source.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if is_closed_pipe(&error) || is_canceled(&error, stop) => return Ok(()),
            Err(error) => return Err(error),
        };
        if let Err(error) = copy(&buffer[..count]) {
            return if is_canceled(&error, stop) {
                Ok(())
            } else {
                Err(error)
            };
        }
    }
    Ok(())
}

fn is_closed_pipe(error: &io::Error) -> bool {
    use crate::windows::error_codes::win32_code;
    matches!(win32_code(error), Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA))
}

fn is_canceled(error: &io::Error, stop: &AtomicBool) -> bool {
    stop.load(Ordering::Acquire)
        && crate::windows::error_codes::win32_code(error) == Some(ERROR_OPERATION_ABORTED)
}

// A separate thread closes the pseudo console while the output thread drains its final frame.
// If the outer sink stopped reading, cancel the output write and close the output handle.
fn drain_and_close(console: PseudoConsole, mut output: CopyThread) -> io::Result<()> {
    let console = Arc::new(Mutex::new(Some(console)));
    let closing = Arc::clone(&console);
    let closer = match thread::Builder::new()
        .name("command console close".into())
        .spawn(move || {
            let owned = closing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(owned);
        }) {
        Ok(closer) => closer,
        Err(error) => {
            output.stop()?;
            return Err(error);
        }
    };
    let drain = output.drain();
    let closed = wait_handle(closer.as_raw_handle(), duration_ms(OUTPUT_DRAIN))?;
    if !closed {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            "the command's pseudo console did not close",
        ));
    }
    // A thread's panic payload can be any type and need not be displayable.
    closer.join().map_err(|_panic_payload| {
        io::Error::other("the command's console close thread panicked")
    })?;
    drain
}

impl CopyThread {
    fn spawn(
        name: &str,
        copy: impl FnOnce(Arc<AtomicBool>) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || copy(thread_stop))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn drain(&mut self) -> io::Result<()> {
        if let Some(thread) = self.thread.as_ref()
            && wait_handle(thread.as_raw_handle(), duration_ms(OUTPUT_DRAIN))?
        {
            return self.join();
        }
        if self.thread.is_some() {
            self.stop()?;
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "the command's console output could not drain",
            ));
        }
        Ok(())
    }

    fn stop(&mut self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + OUTPUT_DRAIN;
        loop {
            // SAFETY: this is our live copier's handle. Cancellation never addresses the
            // publisher, a different process or another thread's I/O.
            if unsafe { CancelSynchronousIo(thread.as_raw_handle()) } == 0 {
                let error = io::Error::last_os_error();
                // A copy can be between operations, so retry until it reads the stop flag.
                if crate::windows::error_codes::win32_code(&error) != Some(ERROR_NOT_FOUND) {
                    return Err(error);
                }
            }
            if wait_handle(thread.as_raw_handle(), IO_CANCEL_CHECK_MS)? {
                return join_copy(thread);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "the command's console copy did not stop",
                ));
            }
        }
    }

    fn join(&mut self) -> io::Result<()> {
        self.thread.take().map_or(Ok(()), join_copy)
    }
}

impl Drop for CopyThread {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not close the command console copy"
            );
        }
    }
}

fn join_copy(thread: JoinHandle<io::Result<()>>) -> io::Result<()> {
    thread
        .join()
        .map_err(|_panic_payload| io::Error::other("a command console copy thread panicked"))?
}

fn wait_handle(handle: RawHandle, milliseconds: u32) -> io::Result<bool> {
    // SAFETY: the caller retains the process or thread that owns this handle during the wait.
    match unsafe { WaitForSingleObject(handle, milliseconds) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn duration_ms(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).expect("the console wait fits a u32")
}

impl PseudoConsole {
    fn open(size: WindowSize) -> io::Result<(Self, PipeWriter, PipeReader)> {
        let (console_input, input) = io::pipe()?;
        let (output, console_output) = io::pipe()?;
        let mut handle = 0;
        // SAFETY: both synchronous pipes and the writable result remain live during the call.
        let status = unsafe {
            CreatePseudoConsole(
                coordinates(size)?,
                console_input.as_raw_handle(),
                console_output.as_raw_handle(),
                0,
                &raw mut handle,
            )
        };
        if status < 0 {
            return Err(console_status_error("create", status));
        }
        // Keep the console pipes open until the first child is attached.
        Ok((
            Self {
                handle,
                attachment_pipes: Some((console_input, console_output)),
            },
            input,
            output,
        ))
    }
    fn finish_attachment(&mut self) -> bool {
        self.close_attachment_pipes();
        let Some(release) = release_pseudo_console() else {
            return false;
        };
        // SAFETY: the original handle is live; the release call keeps it valid for final close.
        let status = unsafe { release(self.handle) };
        if status != S_OK {
            let error = console_status_error("release", status);
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the command console will close through its original handle"
            );
            return false;
        }
        true
    }

    fn close_attachment_pipes(&mut self) {
        self.attachment_pipes.take();
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close_attachment_pipes();
        // SAFETY: this is the one owned console handle, freed exactly once.
        unsafe { ClosePseudoConsole(self.handle) };
    }
}

fn release_pseudo_console() -> Option<ReleasePseudoConsole> {
    // SAFETY: kernel32 is already loaded. This named export has the signature below.
    unsafe {
        GetProcAddress(
            GetModuleHandleW(w!("kernel32.dll")),
            c"ReleasePseudoConsole".as_ptr().cast(),
        )
        .map(|release| std::mem::transmute::<_, ReleasePseudoConsole>(release))
    }
}

fn coordinates(size: WindowSize) -> io::Result<COORD> {
    let (Ok(columns), Ok(rows)) = (i16::try_from(size.num_cols), i16::try_from(size.num_lines))
    else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the console dimensions exceed Windows' limit",
        ));
    };
    Ok(COORD {
        X: columns,
        Y: rows,
    })
}

fn console_status_error(action: &str, status: i32) -> io::Error {
    let result = u32::from_ne_bytes(status.to_ne_bytes());
    if (result & 0x1fff_0000) == 0x0007_0000 {
        let code = i32::try_from(result & 0xffff).expect("the Win32 status code fits an i32");
        return io::Error::from_raw_os_error(code);
    }
    io::Error::other(format!(
        "Windows could not {action} the pseudo console (HRESULT {result:#010x})"
    ))
}

/// Reads the outer console's visible dimensions, or none when its output is redirected.
fn read_standard_input_window_size() -> io::Result<Option<WindowSize>> {
    let Some((handle, _)) = console_mode(STD_OUTPUT_HANDLE)? else {
        return Ok(None);
    };
    let mut information = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: the standard handle is live and the result points to writable storage.
    if unsafe { GetConsoleScreenBufferInfo(handle, &raw mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let window = information.srWindow;
    let num_cols = i32::from(window.Right) - i32::from(window.Left) + 1;
    let num_lines = i32::from(window.Bottom) - i32::from(window.Top) + 1;
    let (Ok(num_cols), Ok(num_lines)) = (u16::try_from(num_cols), u16::try_from(num_lines)) else {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "the outer console reported invalid dimensions",
        ));
    };
    Ok(Some(WindowSize {
        num_cols,
        num_lines,
        cell_width: 0,
        cell_height: 0,
    }))
}

impl RawStandardInput {
    /// Enter byte-oriented VT input with echo, line editing and Ctrl+C processing disabled.
    /// Returns none for a redirected stream and fails with a native error otherwise.
    fn enter() -> io::Result<Option<Self>> {
        ConsoleMode::enter(
            STD_INPUT_HANDLE,
            ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        )
        .map(|mode| mode.map(Self))
    }

    /// Restore the saved console mode. Fails with the system's error.
    fn leave(self) -> io::Result<()> {
        self.0.restore()
    }
}

impl ConsoleMode {
    fn enter(
        which: STD_HANDLE,
        remove: CONSOLE_MODE,
        add: CONSOLE_MODE,
    ) -> io::Result<Option<Self>> {
        let Some((handle, saved)) = console_mode(which)? else {
            return Ok(None);
        };
        set_mode(handle, (saved & !remove) | add)?;
        Ok(Some(Self {
            handle,
            saved: Some(saved),
        }))
    }

    fn restore(mut self) -> io::Result<()> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> io::Result<()> {
        if let Some(saved) = self.saved {
            set_mode(self.handle, saved)?;
            self.saved = None;
        }
        Ok(())
    }
}

impl Drop for ConsoleMode {
    fn drop(&mut self) {
        if let Err(error) = self.restore_inner() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not restore the outer console mode"
            );
        }
    }
}

/// Enables escape sequences on the new shell's private console before its first prompt.
pub(crate) fn enable_shell_marks() -> io::Result<()> {
    if let Some((handle, mode)) = console_mode(STD_OUTPUT_HANDLE)? {
        set_mode(
            handle,
            mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        )?;
    }
    Ok(())
}

fn console_mode(which: STD_HANDLE) -> io::Result<Option<(RawHandle, CONSOLE_MODE)>> {
    // SAFETY: the function takes a selector and returns a borrowed standard handle.
    let handle = unsafe { GetStdHandle(which) };
    if handle.is_null() {
        return Ok(None);
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut mode = 0;
    // SAFETY: the handle is not closed by the wrapper, and mode is writable for the call.
    if unsafe { GetConsoleMode(handle, &raw mut mode) } != 0 {
        return Ok(Some((handle, mode)));
    }
    let error = io::Error::last_os_error();
    if crate::windows::error_codes::win32_code(&error) == Some(ERROR_INVALID_HANDLE) {
        Ok(None)
    } else {
        Err(error)
    }
}

fn set_mode(handle: RawHandle, mode: CONSOLE_MODE) -> io::Result<()> {
    // SAFETY: handle is the borrowed console handle and mode is passed by value.
    if unsafe { SetConsoleMode(handle, mode) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
