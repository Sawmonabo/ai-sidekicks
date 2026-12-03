//! Observation of a command's inner console without detaching its wrapper from the outer one.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use sidekicks_std::mutex_lock::{lock, wait_timeout};
use sidekicks_std::standard_error::write_error_line;
use windows_sys::Win32::Foundation::{TRUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, SetEvent, WaitForMultipleObjects,
};

use crate::input_wait::{
    CommandConsoleInput, FIRST_FULL_INPUT_WAIT_GAP, FULL_INPUT_WAIT_WINDOW,
    FULL_INPUT_WAITS_PER_WINDOW,
};
use crate::terminal::{
    HELPER_PROGRAM_TIME_LIMIT, TerminalDevice, TerminalMasterReading, TerminalSignal,
};
use crate::windows::command_wrapper::run_command_console;
use crate::{
    PinnedProcess, pin_process_for_inspection, read_console_input_mode, read_console_input_wait,
};

const COMMAND_CONSOLE_WAIT_ARGUMENT: &str = "--console-wait";
const INPUT_MODE_ARGUMENT: &str = "mode";
const QUIET_BEFORE_READ: Duration = Duration::from_millis(200);
const MODE_READ_GAP: Duration = Duration::from_millis(500);

const IS_WAITING: u8 = 1;
const ACCEPTS_INPUT: u8 = 2;
const IS_ECHO_OFF: u8 = 4;
const READING_FLAGS: u8 = IS_WAITING | ACCEPTS_INPUT | IS_ECHO_OFF;

/// Whether relayed terminal commands use the nested native console runner.
pub const RUNS_COMMAND_CONSOLE: bool = true;

/// The executor's stop reaches the wrapper and its inner console through its job.
pub const EXECUTOR_STOPS_RELAYED_COMMAND_TREE: bool = true;

/// Whether the wrapper removes login flags. Native command arguments are passed through.
pub const WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN: bool = false;

/// The explicit end of input on a Windows console line: Ctrl+Z followed by Enter.
pub const COMMAND_TERMINAL_END_OF_INPUT: &str = "\u{1a}\r";

/// Whether the command wrapper supports a start with the given terminal setting.
pub const fn wraps_relayed_command(has_terminal: bool) -> bool {
    has_terminal
}

/// A pseudoterminal controlled by a command wrapper; this system runs a nested console instead.
pub enum CommandPseudoterminal {}

impl CommandPseudoterminal {
    /// Fails with `Unsupported`; this system has no wrapper-controlled pseudoterminal.
    pub fn start(
        _program: &Path,
        _argument_zero: &OsStr,
        _arguments: &[String],
        _size: WindowSize,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "the command uses a native console",
        ))
    }

    /// The process leading the pseudoterminal session. No session can be created on this system.
    pub fn process_id(&self) -> u32 {
        match *self {}
    }

    /// The device for the pseudoterminal's program side. No session can be created on this system.
    pub fn device(&self) -> TerminalDevice {
        match *self {}
    }

    /// The pseudoterminal's blocking stream. No session can be created on this system.
    pub fn open_master(&self) -> io::Result<std::fs::File> {
        match *self {}
    }

    /// Passes a foreground signal. No session can be created on this system.
    pub fn signal_foreground(&self, _signal: TerminalSignal) -> io::Result<()> {
        match *self {}
    }

    /// Ends the terminal session. No session can be created on this system.
    pub fn stop(&self) -> io::Result<()> {
        match *self {}
    }

    /// Reaps the command. No session can be created on this system.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        match *self {}
    }

    /// Reads the master. No session can be created on this system.
    pub fn read_master(&self, _peer_failure: &Once) -> io::Result<TerminalMasterReading> {
        match *self {}
    }
}

struct OutputActivity {
    last_output: Instant,
    has_ended: bool,
}

struct Observation {
    activity: Mutex<OutputActivity>,
    changed: Condvar,
    canceled: OwnedHandle,
}

impl Observation {
    fn new() -> io::Result<Self> {
        // SAFETY: The event has no name or security override, only this process holds it.
        let event = unsafe { CreateEventW(ptr::null(), TRUE, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: A successful CreateEventW returns a new, owned handle.
        let canceled = unsafe { OwnedHandle::from_raw_handle(event) };
        Ok(Self {
            activity: Mutex::new(OutputActivity {
                last_output: Instant::now(),
                has_ended: false,
            }),
            changed: Condvar::new(),
            canceled,
        })
    }

    fn printed(&self) {
        let mut activity = lock(&self.activity);
        // One wake breaks a quiet period; subsequent output just moves its last instant.
        if activity.last_output.elapsed() >= QUIET_BEFORE_READ {
            self.changed.notify_one();
        }
        activity.last_output = Instant::now();
    }

    fn end(&self) -> io::Result<()> {
        lock(&self.activity).has_ended = true;
        self.changed.notify_one();
        // SAFETY: The cancellation event stays open through this call and the observer's wait.
        if unsafe { SetEvent(self.canceled.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Runs `command` in an inner console, calls `on_started` once the child exists, and, when
/// requested, reports changes in its input wait from a bounded sibling helper after quiet output.
/// The observation ends before the return. Startup, console and observation errors are reported.
pub fn run_observed_command_console(
    command: &Command,
    argument_zero: Option<&OsStr>,
    on_started: impl FnOnce(),
    mut on_read: Option<impl FnMut(io::Result<CommandConsoleInput>) + Send + 'static>,
) -> io::Result<ExitStatus> {
    let observed = on_read
        .as_mut()
        .and_then(|report| match Observation::new() {
            Ok(observed) => Some(Arc::new(observed)),
            Err(error) => {
                report(Err(error));
                None
            }
        });
    let mut observer = None;
    let output = observed.clone();
    let status = run_command_console(
        command,
        argument_zero,
        |process_id| {
            on_started();
            if let Some((observed, mut report)) = observed.clone().zip(on_read.take()) {
                let pinned = pin_process_for_inspection(process_id).and_then(|pinned| {
                    pinned.ok_or_else(|| {
                        io::Error::new(ErrorKind::NotFound, "the console child exited")
                    })
                });
                match pinned {
                    Ok(process) => {
                        observer = Some(
                            thread::Builder::new()
                                .name("command console wait".to_owned())
                                .spawn(move || observe(&process, &observed, report)),
                        );
                    }
                    Err(error) => report(Err(error)),
                }
            }
        },
        move |_| {
            if let Some(observed) = &output {
                observed.printed();
            }
        },
    );
    if let Some(observer) = observer {
        let canceled = observed
            .expect("a started observation holds its event")
            .end();
        let done = observer.and_then(|observer| {
            observer
                .join()
                .map_err(|_| io::Error::other("the console observer panicked"))
        });
        if let Err(error) = canceled.and(done) {
            write_error_line(&format!("the command console observation failed: {error}"));
        }
    }
    status
}

fn observe(
    process: &PinnedProcess,
    observed: &Observation,
    mut report: impl FnMut(io::Result<CommandConsoleInput>),
) {
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => return report(Err(error)),
    };
    let mut reads = VecDeque::with_capacity(FULL_INPUT_WAITS_PER_WINDOW);
    let mut next_full = Instant::now() + FIRST_FULL_INPUT_WAIT_GAP;
    let mut last_output = None;
    let mut mode_due = None;
    let mut gap = FIRST_FULL_INPUT_WAIT_GAP;
    let unknown = CommandConsoleInput {
        is_waiting: false,
        should_mask_input: true,
    };
    let mut last_reading = unknown;
    let mut had_error = false;
    loop {
        let mut activity = lock(&observed.activity);
        if activity.has_ended {
            return;
        }
        let output_at = activity.last_output;
        if last_output != Some(output_at) {
            last_output = Some(output_at);
            gap = FIRST_FULL_INPUT_WAIT_GAP;
            mode_due = Some(output_at + QUIET_BEFORE_READ);
            next_full = output_at + FIRST_FULL_INPUT_WAIT_GAP;
            if last_reading != unknown {
                last_reading = unknown;
                drop(activity);
                report(Ok(last_reading));
                activity = lock(&observed.activity);
            }
        }
        let now = Instant::now();
        while reads
            .front()
            .is_some_and(|read| now - *read >= FULL_INPUT_WAIT_WINDOW)
        {
            reads.pop_front();
        }
        let full_due = if reads.len() == FULL_INPUT_WAITS_PER_WINDOW {
            next_full.max(reads[0] + FULL_INPUT_WAIT_WINDOW)
        } else {
            next_full
        };
        let due = mode_due.map_or(full_due, |mode| mode.min(full_due));
        if due > now {
            drop(wait_timeout(&observed.changed, activity, due - now));
            continue;
        }
        if activity.has_ended || activity.last_output != output_at {
            continue;
        }
        drop(activity);
        let reads_wait = due == full_due;
        if reads_wait {
            reads.push_back(now);
            gap = (gap * 2).min(FULL_INPUT_WAIT_WINDOW);
            next_full = now + gap;
        }
        let reading = probe(&program, process.id(), &observed.canceled, reads_wait);
        let activity = lock(&observed.activity);
        if activity.has_ended {
            return;
        }
        if activity.last_output != output_at {
            continue;
        }
        drop(activity);
        match reading {
            Ok(Some(flags)) => {
                had_error = false;
                let is_waiting = if reads_wait {
                    flags & IS_WAITING != 0
                } else {
                    last_reading.is_waiting
                };
                let reading = CommandConsoleInput {
                    is_waiting,
                    should_mask_input: !is_waiting
                        || flags & IS_ECHO_OFF != 0
                        || flags & ACCEPTS_INPUT == 0,
                };
                // A program may silently switch echo while waiting. A mode read is independent
                // of the full thread-read budget while there is a confirmed input wait.
                mode_due = is_waiting.then(|| Instant::now() + MODE_READ_GAP);
                if reading != last_reading {
                    last_reading = reading;
                    report(Ok(reading));
                }
            }
            Ok(None) => return,
            Err(error) => {
                mode_due = Some(Instant::now() + FIRST_FULL_INPUT_WAIT_GAP);
                if !had_error {
                    report(Err(error));
                    had_error = true;
                }
                if last_reading != unknown {
                    last_reading = unknown;
                    report(Ok(last_reading));
                }
            }
        }
    }
}

fn probe(
    program: &std::path::Path,
    process_id: u32,
    canceled: &OwnedHandle,
    reads_wait: bool,
) -> io::Result<Option<u8>> {
    let mut command = Command::new(program);
    command.arg(COMMAND_CONSOLE_WAIT_ARGUMENT);
    if !reads_wait {
        command.arg(INPUT_MODE_ARGUMENT);
    }
    let mut helper = command
        .arg(process_id.to_string())
        .env_clear()
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let handles = [helper.as_raw_handle(), canceled.as_raw_handle()];
    // SAFETY: Both handles and the array remain live through the wait. Either can wake it.
    let waited = unsafe {
        WaitForMultipleObjects(
            2,
            handles.as_ptr(),
            0,
            u32::try_from(HELPER_PROGRAM_TIME_LIMIT.as_millis())
                .expect("the limit fits in a DWORD"),
        )
    };
    if waited != WAIT_OBJECT_0 {
        let result = match waited {
            result if result == WAIT_OBJECT_0 + 1 => Ok(None),
            WAIT_TIMEOUT => Err(io::Error::new(
                ErrorKind::TimedOut,
                "the console observer timed out",
            )),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            result => Err(io::Error::other(format!(
                "the console observer wait answered {result}"
            ))),
        };
        helper.kill()?;
        helper.wait()?;
        return result;
    }
    let status = helper.wait()?;
    if !status.success() {
        let mut detail = String::new();
        helper
            .stderr
            .take()
            .expect("observer errors are piped")
            .take(1024)
            .read_to_string(&mut detail)?;
        return Err(io::Error::other(format!(
            "the console observer exited with {status}: {}",
            detail.trim_end()
        )));
    }
    let mut report = [0];
    let mut output = helper
        .stdout
        .take()
        .expect("the observer's output is piped");
    output.read_exact(&mut report)?;
    let [flags] = report;
    if flags & !READING_FLAGS != 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "the console observer wrote an invalid reading",
        ));
    }
    Ok(Some(flags))
}

/// Runs the command wrapper's private console observation helper, or returns `None` for other
/// arguments. A refused observation exits unsuccessfully with an explanation on standard error.
pub fn run_command_console_helper(arguments: &[OsString]) -> Option<ExitCode> {
    let (mode, rest) = arguments.split_first()?;
    if mode != COMMAND_CONSOLE_WAIT_ARGUMENT {
        return None;
    }
    let (process_id, reads_wait) = match rest {
        [mode, process_id] if mode == INPUT_MODE_ARGUMENT => (Some(process_id), false),
        [process_id] => (Some(process_id), true),
        _ => (None, true),
    };
    let result = process_id
        .and_then(|process_id| process_id.to_str()?.parse().ok())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no console process id"))
        .and_then(|process_id| write_reading(process_id, reads_wait));
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&format!("the command console observer failed: {error}"));
            ExitCode::FAILURE
        }
    })
}

fn write_reading(process_id: u32, reads_wait: bool) -> io::Result<()> {
    let flags = if reads_wait {
        let reading = read_console_input_wait(process_id)?;
        (u8::from(reading.is_waiting) * IS_WAITING)
            | (u8::from(reading.accepts_input) * ACCEPTS_INPUT)
            | (u8::from(reading.is_echo_off) * IS_ECHO_OFF)
    } else {
        let mode = read_console_input_mode(process_id)?;
        (u8::from(mode.accepts_input) * ACCEPTS_INPUT) | (u8::from(mode.is_echo_off) * IS_ECHO_OFF)
    };
    let mut output = io::stdout().lock();
    output.write_all(&[flags])?;
    output.flush()
}
