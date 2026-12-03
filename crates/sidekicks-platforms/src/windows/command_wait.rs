//! A persistent helper reads each command's inner console without detaching its wrapper.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::windows::io::AsRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};

use crate::input_wait::{
    CHEAP_INPUT_WAIT_GAP, CommandConsoleInput, FIRST_FULL_INPUT_WAIT_GAP, FULL_INPUT_WAIT_WINDOW,
    FULL_INPUT_WAITS_PER_WINDOW, cheap_input_check_delay,
};
use crate::relayed_terminal::{
    RelayedTerminalCommand, RelayedTerminalObserver, RelayedTerminalReading,
};
use crate::terminal::HELPER_PROGRAM_TIME_LIMIT;
use crate::windows::caller_process::pin_process_for_inspection;
use crate::windows::command_wrapper::run_command_console;
use crate::windows::input_wait::{read_console_input_mode, read_console_input_wait};
use crate::windows::pinned_process::PinnedProcess;

const COMMAND_CONSOLE_WAIT_ARGUMENT: &str = "--console-wait";
const READ_MODE: u8 = 0;
const READ_WAIT: u8 = 1;
const IS_WAITING: u8 = 1;
const HAS_MODE: u8 = 2;
const IS_ECHO_OFF: u8 = 4;
const HAS_ERROR: u8 = 8;
const READING_FLAGS: u8 = IS_WAITING | HAS_MODE | IS_ECHO_OFF | HAS_ERROR;
const UNKNOWN_INPUT: CommandConsoleInput = CommandConsoleInput {
    is_waiting: false,
    should_mask_input: true,
};
type ReadingFrame = [u8; 5];

/// Whether a provider can set the wrapper as its shell-command prefix.
pub const RUNS_COMMAND_WRAPPER: bool = false;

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

struct ConsoleActivity {
    last_output: Instant,
    has_reported_wait: bool,
    has_ended: bool,
    response: Option<io::Result<ReadingFrame>>,
}

struct Observation {
    activity: Mutex<ConsoleActivity>,
    changed: Condvar,
    publication: Mutex<()>,
}

impl Observation {
    fn new() -> Self {
        Self {
            activity: Mutex::new(ConsoleActivity {
                last_output: Instant::now(),
                has_reported_wait: false,
                has_ended: false,
                response: None,
            }),
            changed: Condvar::new(),
            publication: Mutex::new(()),
        }
    }

    fn printed(&self) {
        let mut activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        activity.last_output = Instant::now();
        if activity.has_reported_wait {
            activity.has_reported_wait = false;
            self.changed.notify_one();
        }
    }

    fn end(&self) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_ended = true;
        self.changed.notify_one();
    }

    fn report(
        &self,
        observer: &dyn RelayedTerminalObserver,
        last: &mut CommandConsoleInput,
        mut reading: CommandConsoleInput,
        inspected_at: Instant,
    ) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if activity.has_ended {
            return;
        }
        reading.is_waiting &= activity.last_output == inspected_at;
        activity.has_reported_wait = reading.is_waiting;
        drop(activity);
        if *last != reading {
            observer.input_read(RelayedTerminalReading::InputWait(reading));
            *last = reading;
        }
    }

    fn warn(&self, observer: &dyn RelayedTerminalObserver, error: &io::Error) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_ended
        {
            observer.warn(&format!("could not read its console input: {error}"));
        }
    }
}

/// Runs the relayed command in a nested console and reports its leader's exit and input state.
/// Returns `None` for a pre-start stop. Startup or forwarding failures are returned as errors.
pub fn run_relayed_terminal(
    command: RelayedTerminalCommand<'_>,
    observer: Arc<dyn RelayedTerminalObserver>,
) -> io::Result<Option<ExitStatus>> {
    let observes_input = observer.observes_input();
    if observes_input {
        observer.input_read(RelayedTerminalReading::InputWait(UNKNOWN_INPUT));
    }
    if !observer.can_start() {
        return Ok(None);
    }
    let observed = observes_input.then(|| Arc::new(Observation::new()));
    let mut observing = None;
    let output = observed.clone();
    let status = run_command_console(
        command.command,
        command.argument_zero,
        |process_id| {
            observer.started();
            if let Some(observed) = &observed {
                observed.printed();
                let pinned = pin_process_for_inspection(process_id).and_then(|pinned| {
                    pinned.ok_or_else(|| {
                        io::Error::new(ErrorKind::NotFound, "the console child exited")
                    })
                });
                match pinned {
                    Ok(process) => {
                        let observed = Arc::clone(observed);
                        let observer = Arc::clone(&observer);
                        observing = Some(
                            thread::Builder::new()
                                .name("command console wait".to_owned())
                                .spawn(move || observe(&process, &observed, observer.as_ref())),
                        );
                    }
                    Err(error) => observed.warn(observer.as_ref(), &error),
                }
            }
        },
        |status| {
            if let Some(observed) = &observed {
                observed.end();
            }
            observer.exited(status);
        },
        move |_| {
            if let Some(observed) = &output {
                observed.printed();
            }
        },
    );
    if let Some(observing) = observing {
        if let Some(observed) = &observed {
            observed.end();
        }
        let done = observing.and_then(|thread| {
            thread
                .join()
                .map_err(|_| io::Error::other("the console observer panicked"))?
        });
        if let Err(error) = done {
            observer.warn(&format!("the command console observation failed: {error}"));
        }
    }
    status.map(Some)
}

fn observe(
    process: &PinnedProcess,
    observed: &Arc<Observation>,
    observer: &dyn RelayedTerminalObserver,
) -> io::Result<()> {
    let mut helper = None;
    let result = std::env::current_exe().and_then(|program| {
        inspect_console(&program, process.id(), observed, observer, &mut helper)
    });
    if let Err(error) = result {
        observed.warn(observer, &error);
    }
    helper.map_or(Ok(()), ConsoleObserver::stop)
}

fn inspect_console(
    program: &Path,
    process_id: u32,
    observed: &Arc<Observation>,
    observer: &dyn RelayedTerminalObserver,
    helper: &mut Option<ConsoleObserver>,
) -> io::Result<()> {
    let mut reads = VecDeque::with_capacity(FULL_INPUT_WAITS_PER_WINDOW);
    let mut now = Instant::now();
    let mut gap = FIRST_FULL_INPUT_WAIT_GAP;
    let mut next_full = now + gap;
    let mut next_mode_limit = now + CHEAP_INPUT_WAIT_GAP;
    let mut checks = 0_usize;
    let mut last_output = now;
    let mut last_reading = UNKNOWN_INPUT;
    let mut last_mode_error = false;
    let mut last_wait_error = false;
    loop {
        let activity = observed
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if activity.has_ended {
            return Ok(());
        }
        let output_at = activity.last_output;
        if last_output != output_at {
            last_output = output_at;
            gap = FIRST_FULL_INPUT_WAIT_GAP;
            next_full = output_at + gap;
            checks = 0;
            if last_reading.is_waiting {
                drop(activity);
                let reading = CommandConsoleInput {
                    is_waiting: false,
                    ..last_reading
                };
                observed.report(observer, &mut last_reading, reading, output_at);
                continue;
            }
        }
        now = Instant::now();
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
        // Mode remains observable during flowing output. Only a confirmed wait needs quiet.
        let mode_due = (output_at + cheap_input_check_delay(checks)).min(next_mode_limit);
        let due = mode_due.min(full_due);
        if due > now {
            drop(
                observed
                    .changed
                    .wait_timeout(activity, due - now)
                    .unwrap_or_else(PoisonError::into_inner),
            );
            continue;
        }
        drop(activity);
        let reads_wait = full_due <= mode_due;
        if reads_wait {
            reads.push_back(now);
            gap = (gap * 2).min(FULL_INPUT_WAIT_WINDOW);
            next_full = now + gap;
        } else {
            checks = checks.saturating_add(1);
        }
        next_mode_limit = now + CHEAP_INPUT_WAIT_GAP;
        if helper.is_none() {
            *helper = Some(ConsoleObserver::start(program, process_id, observed)?);
        }
        let response = helper
            .as_mut()
            .expect("the observer has started")
            .read(observed, reads_wait);
        let next = match response {
            Ok(Some(reading)) => reading,
            Ok(None) => return Ok(()),
            Err(error) => {
                observed.report(observer, &mut last_reading, UNKNOWN_INPUT, output_at);
                return Err(error);
            }
        };
        let reported_error = if reads_wait {
            &mut last_wait_error
        } else {
            &mut last_mode_error
        };
        if let Some(error) = &next.error
            && !*reported_error
        {
            observed.warn(observer, error);
        }
        *reported_error = next.error.is_some();
        let reading = CommandConsoleInput {
            is_waiting: if reads_wait {
                next.is_waiting
            } else {
                last_reading.is_waiting
            },
            should_mask_input: next
                .should_mask_input
                .unwrap_or(!reads_wait || last_reading.should_mask_input),
        };
        observed.report(observer, &mut last_reading, reading, output_at);
    }
}

// One helper stays detached between checks. A reader thread wakes the observer when one
// fixed-size reply arrives, so the wrapper can cancel a request when the command exits.
struct ConsoleObserver {
    child: Child,
    reader: JoinHandle<()>,
}

struct ProbeReading {
    is_waiting: bool,
    should_mask_input: Option<bool>,
    error: Option<io::Error>,
}

impl ConsoleObserver {
    fn start(program: &Path, process_id: u32, observed: &Arc<Observation>) -> io::Result<Self> {
        let mut child = Command::new(program)
            .arg(COMMAND_CONSOLE_WAIT_ARGUMENT)
            .arg(process_id.to_string())
            .env_clear()
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut output = child.stdout.take().expect("the observer output is piped");
        let observed = Arc::clone(observed);
        let reader = thread::Builder::new()
            .name("command console observations".to_owned())
            .spawn(move || {
                loop {
                    let mut frame = [0; 5];
                    let result = output.read_exact(&mut frame).map(|()| frame);
                    let is_closed = result.is_err();
                    let mut activity = observed
                        .activity
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if activity.has_ended {
                        return;
                    }
                    activity.response = Some(result);
                    observed.changed.notify_one();
                    if is_closed {
                        return;
                    }
                }
            });
        match reader {
            Ok(reader) => Ok(Self { child, reader }),
            Err(error) => {
                stop_helper(&mut child)?;
                Err(error)
            }
        }
    }

    fn read(
        &mut self,
        observed: &Observation,
        reads_wait: bool,
    ) -> io::Result<Option<ProbeReading>> {
        let mut activity = observed
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if activity.has_ended {
            return Ok(None);
        }
        self.child
            .stdin
            .as_mut()
            .expect("the observer input is piped")
            .write_all(&[if reads_wait { READ_WAIT } else { READ_MODE }])?;
        let deadline = Instant::now() + HELPER_PROGRAM_TIME_LIMIT;
        loop {
            if activity.has_ended {
                return Ok(None);
            }
            if let Some(response) = activity.response.take() {
                let [flags, code @ ..] = response?;
                if flags & !READING_FLAGS != 0 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "the console observer wrote an invalid reading",
                    ));
                }
                return Ok(Some(ProbeReading {
                    is_waiting: flags & IS_WAITING != 0,
                    should_mask_input: (flags & HAS_MODE != 0).then_some(flags & IS_ECHO_OFF != 0),
                    error: (flags & HAS_ERROR != 0).then(|| match i32::from_le_bytes(code) {
                        0 => io::Error::other("the console could not be inspected"),
                        code => io::Error::from_raw_os_error(code),
                    }),
                }));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "the console observer timed out",
                ));
            }
            activity = observed
                .changed
                .wait_timeout(activity, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn stop(mut self) -> io::Result<()> {
        stop_helper(&mut self.child)?;
        self.reader
            .join()
            .map_err(|_| io::Error::other("the console observer reader panicked"))
    }
}

fn stop_helper(child: &mut Child) -> io::Result<()> {
    drop(child.stdin.take());
    child.kill()?;
    let bound = u32::try_from(HELPER_PROGRAM_TIME_LIMIT.as_millis()).expect("the wait fits a u32");
    // SAFETY: the helper child still owns the process handle throughout this call.
    match unsafe { WaitForSingleObject(child.as_raw_handle(), bound) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(
            ErrorKind::TimedOut,
            "the console observer did not stop",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Runs the private console observer, or returns `None` for arguments to other program modes.
pub fn run_command_console_helper(arguments: &[OsString]) -> Option<ExitCode> {
    let (mode, rest) = arguments.split_first()?;
    if mode != COMMAND_CONSOLE_WAIT_ARGUMENT {
        return None;
    }
    let process_id = match rest {
        [process_id] => process_id.to_str().and_then(|id| id.parse().ok()),
        _ => None,
    };
    Some(match process_id.map(write_readings) {
        Some(Ok(())) => ExitCode::SUCCESS,
        Some(Err(_)) | None => ExitCode::FAILURE,
    })
}

fn write_readings(process_id: u32) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut request = [0];
    while input.read(&mut request)? != 0 {
        let (flags, error) = match request[0] {
            READ_MODE => match read_console_input_mode(process_id) {
                Ok(mode) => (mode_flags(mode.accepts_input, mode.is_echo_off), None),
                Err(error) => (0, Some(error)),
            },
            READ_WAIT => match read_console_input_wait(process_id) {
                Ok(reading) => {
                    let mode = mode_flags(reading.mode.accepts_input, reading.mode.is_echo_off);
                    match reading.wait {
                        Ok(is_waiting) => (mode | (u8::from(is_waiting) * IS_WAITING), None),
                        Err(error) => (mode, Some(error)),
                    }
                }
                Err(error) => (0, Some(error)),
            },
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid console observation request",
                ));
            }
        };
        let mut frame = [0; 5];
        frame[0] = flags;
        if let Some(error) = error {
            frame[0] |= HAS_ERROR;
            frame[1..].copy_from_slice(&error.raw_os_error().unwrap_or(0).to_le_bytes());
        }
        output.write_all(&frame)?;
        output.flush()?;
    }
    Ok(())
}

fn mode_flags(accepts_input: bool, is_echo_off: bool) -> u8 {
    HAS_MODE | (u8::from(!accepts_input || is_echo_off) * IS_ECHO_OFF)
}
