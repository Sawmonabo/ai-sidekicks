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
use std::time::{Instant, SystemTime};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{DETACHED_PROCESS, WaitForSingleObject};

use crate::input_wait::{
    CHEAP_INPUT_WAIT_GAP, FIRST_FULL_INPUT_WAIT_GAP, FULL_INPUT_WAIT_WINDOW,
    FULL_INPUT_WAITS_PER_WINDOW, cheap_input_check_delay,
};
use crate::relayed_terminal::{
    RelayedInputWait, RelayedTerminalCommand, RelayedTerminalObserver, RelayedTerminalReading,
};
use crate::terminal::HELPER_PROGRAM_TIME_LIMIT;
use crate::windows::caller_process::pin_process_for_inspection;
use crate::windows::command_wrapper::run_command_console;
use crate::windows::input_wait::{
    interrupt_shell, kill_shell_programs, read_console_input_mode, read_console_input_wait,
    read_shell_input_wait,
};
use crate::windows::pinned_process::PinnedProcess;
use crate::windows::wall_clock_timer::file_time;

const COMMAND_CONSOLE_WAIT_ARGUMENT: &str = "--console-wait";
const READ_MODE: u8 = 0;
const READ_WAIT: u8 = 1;
const READ_SHELL_WAIT: u8 = 2;
const INTERRUPT_SHELL: u8 = 3;
const KILL_SHELL_PROGRAMS: u8 = 4;
const FILE_TIME_BYTES: usize = size_of::<u64>();
const IS_WAITING: u8 = 1;
const HAS_MODE: u8 = 2;
const IS_ECHO_OFF: u8 = 4;
const HAS_ERROR: u8 = 8;
const READING_FLAGS: u8 = IS_WAITING | HAS_MODE | IS_ECHO_OFF | HAS_ERROR;
const UNKNOWN_INPUT: RelayedInputWait = RelayedInputWait {
    is_waiting: false,
    should_mask_input: true,
};
/// Whether the wrapper leads a separate process group for each piped command.
pub const USES_COMMAND_GROUPS: bool = false;

/// The executor's stop reaches the wrapper and its inner console through its job.
pub const EXECUTOR_STOPS_RELAYED_COMMAND_TREE: bool = true;

/// Whether the wrapper removes login flags. Native command arguments are passed through.
pub const WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN: bool = false;

type ReadingFrame = [u8; 5];

struct ConsoleActivity {
    last_activity: Instant,
    reading: RelayedInputWait,
    has_ended: bool,
    response: Option<io::Result<ReadingFrame>>,
}

struct Observation {
    activity: Mutex<ConsoleActivity>,
    changed: Condvar,
    publication: Mutex<()>,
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

/// Runs the relayed command in a nested console and reports its leader's exit and input state.
/// Piped starts bypass the console. Startup and forwarding errors reach the caller.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the shared signature takes ownership of the restart callback used on POSIX"
)]
pub fn run_relayed_terminal(
    command: RelayedTerminalCommand<'_>,
    observer: &Arc<dyn RelayedTerminalObserver>,
) -> io::Result<ExitStatus> {
    if command.restart.is_none() {
        return crate::windows::command_wrapper::launch::run_piped(
            command.command,
            command.argument_zero,
            command.memory_group.as_deref(),
            observer,
        );
    }
    let observes_input = observer.observes_input();
    if observes_input {
        observer.input_read(RelayedTerminalReading::InputWait(UNKNOWN_INPUT));
    }
    let observed = observes_input.then(|| Arc::new(Observation::new()));
    let mut observing = None;
    let active = observed.clone();
    let activity_observer = Arc::clone(observer);
    let status = run_command_console(
        command.command,
        command.argument_zero,
        command.memory_group.as_deref(),
        |process_id| {
            observer.started();
            if let Some(observed) = &observed {
                observed.note_activity(observer.as_ref());
                let pinned = pin_process_for_inspection(process_id).and_then(|pinned| {
                    pinned.ok_or_else(|| io::Error::other("cannot pin the console child"))
                });
                match pinned {
                    Ok(process) => {
                        let observed = Arc::clone(observed);
                        let observer = Arc::clone(observer);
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
        move || {
            if let Some(observed) = &active {
                observed.note_activity(activity_observer.as_ref());
            }
        },
    );
    if let Some(observing) = observing {
        if let Some(observed) = &observed {
            observed.end();
        }
        let done = observing.and_then(|thread| {
            // A thread's panic payload can be any type and need not be displayable.
            thread
                .join()
                .map_err(|_panic_payload| io::Error::other("the console observer panicked"))?
        });
        if let Err(error) = done {
            observer.warn(&format!("the command console observation failed: {error}"));
        }
    }
    status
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

impl Observation {
    fn new() -> Self {
        Self {
            activity: Mutex::new(ConsoleActivity {
                last_activity: Instant::now(),
                reading: UNKNOWN_INPUT,
                has_ended: false,
                response: None,
            }),
            changed: Condvar::new(),
            publication: Mutex::new(()),
        }
    }

    fn note_activity(&self, observer: &dyn RelayedTerminalObserver) {
        let mut activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if activity.reading.is_waiting {
            drop(activity);
            self.report(observer, |activity| {
                activity.last_activity = Instant::now();
                RelayedInputWait {
                    is_waiting: false,
                    ..activity.reading
                }
            });
            self.changed.notify_one();
        } else {
            activity.last_activity = Instant::now();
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
        reading: impl FnOnce(&mut ConsoleActivity) -> RelayedInputWait,
    ) {
        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut activity = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        if activity.has_ended {
            return;
        }
        let reading = reading(&mut activity);
        let changed = activity.reading != reading;
        activity.reading = reading;
        drop(activity);
        if changed {
            observer.input_read(RelayedTerminalReading::InputWait(reading));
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
    let mut last_activity = now;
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
        let active_at = activity.last_activity;
        if last_activity != active_at {
            last_activity = active_at;
            gap = FIRST_FULL_INPUT_WAIT_GAP;
            next_full = active_at + gap;
            checks = 0;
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
        let mode_due = (active_at + cheap_input_check_delay(checks)).min(next_mode_limit);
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
            .read(observed, &[if reads_wait { READ_WAIT } else { READ_MODE }]);
        let next = match response {
            Ok(Some(reading)) => reading,
            Ok(None) => return Ok(()),
            Err(error) => {
                observed.report(observer, |_| UNKNOWN_INPUT);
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
        observed.report(observer, |activity| {
            let is_waiting = if reads_wait {
                next.is_waiting
            } else {
                next.should_mask_input.is_some() && activity.reading.is_waiting
            };
            RelayedInputWait {
                is_waiting: is_waiting && activity.last_activity == active_at,
                should_mask_input: next
                    .should_mask_input
                    .unwrap_or(!reads_wait || activity.reading.should_mask_input),
            }
        });
    }
}

impl ConsoleObserver {
    fn start(program: &Path, process_id: u32, observed: &Arc<Observation>) -> io::Result<Self> {
        let mut child = Command::new(program)
            .arg(COMMAND_CONSOLE_WAIT_ARGUMENT)
            .arg(process_id.to_string())
            .env_clear()
            .creation_flags(DETACHED_PROCESS)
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

    fn read(&mut self, observed: &Observation, request: &[u8]) -> io::Result<Option<ProbeReading>> {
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
            .write_all(request)?;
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
                        0 if request[0] == INTERRUPT_SHELL => io::Error::other(
                            "the console could not safely interrupt this command alone",
                        ),
                        0 if request[0] == KILL_SHELL_PROGRAMS => {
                            io::Error::other("the interrupted programs could not be ended")
                        }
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
            .map_err(|_panic_payload| io::Error::other("the console observer reader panicked"))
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

fn write_readings(process_id: u32) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut request = [0];
    let mut interrupted: Option<Vec<PinnedProcess>> = None;
    while input.read(&mut request)? != 0 {
        let mut start = [0; FILE_TIME_BYTES];
        if matches!(request[0], READ_SHELL_WAIT | INTERRUPT_SHELL) {
            input.read_exact(&mut start)?;
        }
        let (flags, error) = match request[0] {
            INTERRUPT_SHELL => {
                let mut end = [0; FILE_TIME_BYTES];
                input.read_exact(&mut end)?;
                if interrupted.is_none() {
                    match interrupt_shell(
                        process_id,
                        u64::from_le_bytes(start),
                        u64::from_le_bytes(end),
                    ) {
                        Ok(programs) => {
                            interrupted = Some(programs);
                            (0, None)
                        }
                        Err(error) => (0, Some(error)),
                    }
                } else {
                    (0, None)
                }
            }
            KILL_SHELL_PROGRAMS => {
                let programs = interrupted.as_deref().ok_or_else(|| {
                    io::Error::new(ErrorKind::InvalidInput, "no shell command was interrupted")
                })?;
                (0, kill_shell_programs(process_id, programs).err())
            }
            READ_MODE => match read_console_input_mode(process_id) {
                Ok(mode) => (mode_flags(mode.accepts_input, mode.is_echo_off), None),
                Err(error) => (0, Some(error)),
            },
            READ_WAIT | READ_SHELL_WAIT => match if request[0] == READ_SHELL_WAIT {
                read_shell_input_wait(process_id, u64::from_le_bytes(start))
            } else {
                read_console_input_wait(process_id)
            } {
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

/// A single detached observer for the life of a command in a shared shell. Its child exits
/// when the command drops the request pipe.
pub struct ShellConsole {
    started: u64,
    observer: Arc<tokio::sync::Mutex<Option<ShellObserver>>>,
}

impl Default for ShellConsole {
    fn default() -> Self {
        Self {
            started: file_time(SystemTime::now()).cast_unsigned(),
            observer: Arc::default(),
        }
    }
}

struct ShellObserver {
    helper: ConsoleObserver,
    observed: Arc<Observation>,
}

impl Drop for ShellObserver {
    fn drop(&mut self) {
        self.observed.end();
        // A native probe may be blocked and unable to read EOF on its pipe.
        if let Err(error) = self.helper.child.kill() {
            tracing::warn!(%error, "the shell console observer could not be stopped");
        }
    }
}

impl ShellConsole {
    /// Interrupts this line's programs or ends the ones the helper pinned at the interrupt.
    /// The returned shell mode id routes an escalation back to this command's helper.
    pub async fn stop(
        &self,
        spawner: &crate::Spawner,
        program: &str,
        process_id: u32,
        previous: Option<u32>,
    ) -> io::Result<Option<u32>> {
        let operation = match previous {
            None => INTERRUPT_SHELL,
            Some(id) if id == process_id => KILL_SHELL_PROGRAMS,
            Some(_) => return Err(io::Error::other("the shell process changed")),
        };
        let reading = self
            .request(spawner, program, process_id, operation)
            .await?;
        if let Some(error) = reading.error {
            return Err(error);
        }
        Ok(Some(process_id))
    }

    /// Reads the shell console mode, and the job's pending reads for a full check. The same
    /// helper protocol and ownership checks protect both wrapper and shared shell commands.
    pub async fn read(
        &self,
        spawner: &crate::Spawner,
        program: &str,
        process_id: u32,
        full: bool,
    ) -> io::Result<Option<crate::InputWaitReading>> {
        let operation = if full { READ_SHELL_WAIT } else { READ_MODE };
        let reading = self
            .request(spawner, program, process_id, operation)
            .await?;
        if let Some(error) = reading.error {
            tracing::debug!(%error, "a shell console wait could not be confirmed");
        }
        Ok(Some(crate::InputWaitReading {
            accepts_input: true,
            is_echo_off: reading.should_mask_input.unwrap_or(true),
            is_waiting: reading.is_waiting,
            is_waiting_in_select: false,
        }))
    }

    async fn request(
        &self,
        spawner: &crate::Spawner,
        program: &str,
        process_id: u32,
        operation: u8,
    ) -> io::Result<ProbeReading> {
        // Freeze the eligible interval before a queued check or helper startup can delay
        // delivery. A later command must not enter the set being interrupted.
        let requested =
            (operation == INTERRUPT_SHELL).then(|| file_time(SystemTime::now()).cast_unsigned());
        let mut observer = Arc::clone(&self.observer).lock_owned().await;
        if observer.is_none() {
            if operation == KILL_SHELL_PROGRAMS {
                return Err(io::Error::other(
                    "the interrupted programs are no longer pinned",
                ));
            }
            let program = std::path::PathBuf::from(program);
            *observer = Some(
                spawner
                    .run(move || {
                        let observed = Arc::new(Observation::new());
                        let helper = ConsoleObserver::start(&program, process_id, &observed)?;
                        Ok::<_, io::Error>(ShellObserver { helper, observed })
                    })
                    .await??,
            );
        }
        let started = self.started;
        tokio::task::spawn_blocking(move || {
            let ShellObserver { helper, observed } = observer.as_mut().expect("the helper started");
            let mut frame = [operation; 1 + 2 * FILE_TIME_BYTES];
            let start_end = 1 + FILE_TIME_BYTES;
            if matches!(operation, READ_SHELL_WAIT | INTERRUPT_SHELL) {
                frame[1..start_end].copy_from_slice(&started.to_le_bytes());
            }
            let request = if let Some(requested) = requested {
                frame[start_end..].copy_from_slice(&requested.to_le_bytes());
                &frame[..]
            } else if operation == READ_SHELL_WAIT {
                &frame[..start_end]
            } else {
                &frame[..1]
            };
            let result = helper.read(observed, request).and_then(|reading| {
                reading.ok_or_else(|| io::Error::other("the shell console observer ended"))
            });
            // A timeout loses framing. Never mistake its eventual reply for a later stop.
            if result.is_err() {
                *observer = None;
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }
}
