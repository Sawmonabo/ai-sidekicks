//! What a command's wrapper asks of macOS and Linux: running a program in its own place, handing a
//! secret across that start, passing its stop signals on and its child's end on as its own, and
//! driving the terminal of its own it starts a command in from its standard input.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Read as _};
use std::num::NonZeroUsize;
use std::os::fd::{AsRawFd as _, BorrowedFd};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::Once;
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcgetsid, tcsetattr};
use nix::unistd::{Pid, isatty, tcgetpgrp, tcsetpgrp};
use polling::{Event, Events, PollMode, Poller};
use secrecy::{ExposeSecret as _, SecretBox};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::CommandConsoleInput;
use crate::posix::ctrl_c::end_by_default_action;
use crate::posix::process::group::{signal_group, signal_group_once};
use crate::posix::secret_pipe::make_secret_pipe;
use crate::posix::shell_start::take_controlling_terminal;
use crate::posix::terminal::inner::start_inner_terminal;
use crate::posix::terminal::posix_signal;
use crate::posix::terminal::pty::Pty;
use crate::posix::terminal::read_terminal_master;
use crate::terminal::{InnerTerminal, TerminalDevice, TerminalMasterReading, TerminalSignal};

/// Whether relayed commands use the native console runner. POSIX uses a pseudoterminal.
pub const RUNS_COMMAND_CONSOLE: bool = false;

/// Whether the executor's stop reaches a relayed wrapper's separate command session.
pub const EXECUTOR_STOPS_RELAYED_COMMAND_TREE: bool = false;

/// Whether the wrapper runs provider login-shell lines in an ordinary non-login shell instead.
pub const WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN: bool = true;

/// The terminal's explicit end-of-input control character.
pub const COMMAND_TERMINAL_END_OF_INPUT: &str = "\u{4}";

/// Whether the command wrapper supports a start with the given terminal setting.
pub const fn wraps_relayed_command(_has_terminal: bool) -> bool {
    true
}

/// The pseudoterminal controller shared by the wrapper's input, stop and observation threads.
pub struct CommandPseudoterminal(InnerTerminal);

impl CommandPseudoterminal {
    /// Starts a command's wrapper in its own pseudoterminal with the given terminal size.
    pub fn start(
        program: &Path,
        argument_zero: &OsStr,
        arguments: &[String],
        size: WindowSize,
    ) -> io::Result<Self> {
        start_inner_terminal(program, argument_zero, arguments, size).map(Self)
    }

    /// The process leading the terminal session.
    pub fn process_id(&self) -> u32 {
        self.0.process_id
    }

    /// The device for the command's program side of the pseudoterminal.
    pub fn device(&self) -> TerminalDevice {
        self.0.device
    }

    /// Opens the blocking input and output stream of the pseudoterminal.
    pub fn open_master(&self) -> io::Result<File> {
        blocking_terminal_master(&self.0.pty)
    }

    /// Passes a stop signal to the terminal's foreground group.
    pub fn signal_foreground(&self, signal: TerminalSignal) -> io::Result<()> {
        signal_foreground_group(&self.0.pty, signal)
    }

    /// Ends the whole terminal session.
    pub fn stop(&self) -> io::Result<()> {
        end_terminal_session(&self.0.pty)
    }

    /// Reaps the command and returns its wait status.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        wait_for_terminal_command(&self.0.pty)
    }

    /// Reads the master's echo and whether command output or input is pending.
    pub fn read_master(&self, peer_failure: &Once) -> io::Result<TerminalMasterReading> {
        read_terminal_master(&self.0.pty, peer_failure)
    }
}

/// A nested native console is unavailable on this system; fails with `Unsupported`.
pub fn run_observed_command_console(
    _command: &Command,
    _argument_zero: Option<&OsStr>,
    _on_started: impl FnOnce(),
    _on_read: Option<impl FnMut(io::Result<CommandConsoleInput>) + Send + 'static>,
) -> io::Result<ExitStatus> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "a nested console is unavailable",
    ))
}

/// No command console helper runs on this system; always returns `None`.
pub fn run_command_console_helper(_arguments: &[OsString]) -> Option<ExitCode> {
    None
}

/// Replaces this process with the program `command` starts, which takes the signal actions a
/// started program takes (`SIGPIPE` back at its default); returns only on failure, with the exec's
/// error.
pub fn exec_command(command: &mut Command) -> io::Error {
    command.exec()
}

/// No monitor SID is required for command parties on POSIX.
pub fn command_party_monitor() -> io::Result<Option<OsString>> {
    Ok(None)
}

/// No process access list has to be set on POSIX before generating the party key.
pub fn protect_command_party(_monitor: Option<&OsStr>) -> io::Result<()> {
    Ok(())
}

/// Replaces this process with `program`, passing `arguments` including its argument zero, `secret`
/// waiting for it on a pipe whose descriptor `secret_variable` names in its environment, so the
/// secret shows in no argument and no environment another process reads. Returns only on failure,
/// with the pipe's or the exec's error.
pub fn restart_with_secret(
    program: &Path,
    arguments: &[OsString],
    secret_variable: &str,
    secret: SecretBox<[u8]>,
    _monitor: Option<&OsStr>,
    _report_exit_early: bool,
) -> io::Error {
    let mut command = Command::new(program);
    if let Some((name, words)) = arguments.split_first() {
        command.arg0(name).args(words);
    }
    let reader = match make_secret_pipe(secret.expose_secret()) {
        Ok(reader) => reader,
        Err(error) => return error,
    };
    drop(secret);
    command.env(secret_variable, reader.as_raw_fd().to_string());
    command.exec()
}

/// Reads to its end and closes the descriptor a start through [`restart_with_secret`] or
/// [`SecretPipe::spawn_with_secret`](crate::SecretPipe::spawn_with_secret) left open, named by
/// `descriptor` as its variable holds it. Fails with `InvalidInput` for a value that names no
/// descriptor, else with the read's error.
pub fn take_inherited_secret(descriptor: &OsStr) -> io::Result<SecretBox<[u8]>> {
    let number: i32 = descriptor
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|number| *number > 2)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no secret descriptor named"))?;
    // Opening the descriptor's own path makes a second descriptor on the pipe, so the inherited
    // one is closed by its number without taking it as owned.
    let mut secret = Vec::new();
    File::open(format!("/dev/fd/{number}"))?.read_to_end(&mut secret)?;
    nix::unistd::close(number).map_err(io::Error::from)?;
    Ok(SecretBox::new(secret.into_boxed_slice()))
}

/// Starts `command` under `name` as the name its program reads as its own. Never fails on macOS
/// and Linux.
pub fn name_program(command: &mut Command, name: &OsStr) -> io::Result<()> {
    command.arg0(name);
    Ok(())
}

/// Hands each `SIGINT`, `SIGTERM` and `SIGHUP` this process receives to `pass_on` on a thread of
/// its own, in place of the signal's own action, for the process's whole life. Fails when the
/// handlers or the thread cannot be made.
pub fn pass_on_stop_signals(
    mut pass_on: impl FnMut(TerminalSignal) + Send + 'static,
) -> io::Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    std::thread::Builder::new()
        .name("stop signals".to_owned())
        .spawn(move || {
            for signal in signals.forever() {
                let signal = match signal {
                    SIGINT => TerminalSignal::Interrupt,
                    SIGTERM => TerminalSignal::Terminate,
                    _ => TerminalSignal::Hangup,
                };
                pass_on(signal);
            }
        })?;
    Ok(())
}

/// Starts the child `command` makes in a process group of its own, which it leads, so a signal the
/// wrapper's own group takes reaches it only as the wrapper passes it on.
pub fn start_in_own_group(command: &mut Command) {
    command.process_group(0);
}

/// Runs the program `command` starts as the foreground job of the terminal on this process's
/// standard input, as a job-control shell runs one: this process, its session's leader, first
/// takes that terminal as its controlling one, then the job runs in a process group of its own,
/// which it leads, made the terminal's foreground group by the child before its exec, so a typed
/// stop stops it. Waits past a stop and answers the job's exit. Fails with the system's error when
/// the terminal cannot be taken, the group or the terminal's foreground cannot be set, or the
/// program cannot start.
pub fn run_foreground_job(command: &mut Command) -> io::Result<ExitStatus> {
    take_controlling_terminal()?;
    // Blocked, never ignored, since an ignored action would outlive the exec; the child inherits
    // the block for its own call and puts the mask back before its exec.
    let saved = block_terminal_output_stop()?;
    start_in_own_group(command);
    // SAFETY: the closure runs in the forked child before its exec and makes only
    // async-signal-safe calls, `getpid`, `tcsetpgrp` and `pthread_sigmask`, on its stack alone.
    unsafe {
        command.pre_exec(move || {
            let taken = tcsetpgrp(standard_input(), Pid::this());
            pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&saved), None)?;
            taken.map_err(io::Error::from)
        });
    }
    let spawned = command.spawn();
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&saved), None).map_err(io::Error::from)?;
    // Std's wait reports no stop, so a stopped job keeps the wait and the terminal.
    spawned?.wait()
}

/// Blocks `SIGTTOU` on the calling thread, which a group outside the terminal's foreground draws by
/// setting it, and answers the mask it had. Fails with the system's error.
fn block_terminal_output_stop() -> io::Result<SigSet> {
    let mut blocked = SigSet::empty();
    blocked.add(Signal::SIGTTOU);
    let mut saved = SigSet::empty();
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), Some(&mut saved))?;
    Ok(saved)
}

fn standard_input() -> BorrowedFd<'static> {
    // SAFETY: descriptor 0 is the process's standard input, which nothing here closes.
    unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) }
}

/// Sends `signal` to every process of the group `group` leads, a kill on macOS again until no
/// member is left, so a child forked as it is killed ends too, and after a hangup or a terminate
/// `SIGCONT` too, so a stopped job takes it; a group already gone is no failure. Fails with
/// `InvalidInput` for a group of 0 or past `i32::MAX`, with `TimedOut` when a macOS kill leaves
/// members past its bound, and with the system's error when a send is refused.
pub fn signal_command_group(group: u32, signal: TerminalSignal) -> io::Result<()> {
    if signal_group(group, posix_signal(signal))? {
        continue_stopped_after(group, signal)?;
    }
    Ok(())
}

/// Continues `group` after a hangup or a terminate, which a stopped process holds until it is
/// continued; an interrupt is left pending, as a shell leaves it. A group that has ended takes
/// nothing. Fails with the system's error when the send is refused.
fn continue_stopped_after(group: u32, signal: TerminalSignal) -> io::Result<()> {
    if matches!(signal, TerminalSignal::Hangup | TerminalSignal::Terminate) {
        signal_group_once(group, Signal::SIGCONT)?;
    }
    Ok(())
}

/// The number the system gives `signal`, as a child's end by it reads.
pub fn stop_signal_number(signal: TerminalSignal) -> Option<i32> {
    Some(posix_signal(signal) as i32)
}

/// Ends this process by `signal`'s default action, as a process that took it with no handler
/// ends. Returns only when the action could not be taken, with the system's error.
pub fn end_by_stop_signal(signal: TerminalSignal) -> io::Error {
    end_by_default_action(posix_signal(signal) as i32)
}

/// Ends this process the way its child whose exit is `status` ended: a signal's end raised again
/// as that signal's default action, else the child's own code. Answers the code to exit with, and
/// where the raise did not end the process the error that kept it from doing so, the code then 128
/// and the signal's number, as a shell reads it.
pub fn end_as_child_ended(status: ExitStatus) -> (ExitCode, Option<io::Error>) {
    if let Some(number) = status.signal() {
        let failure = end_by_default_action(number);
        return (
            ExitCode::from(u8::try_from(128 + number).unwrap_or(u8::MAX)),
            Some(failure),
        );
    }
    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from);
    (code, None)
}

/// The window size of the terminal this process's standard input is, read once; `None` when its
/// standard input is no terminal. Fails with the system's error on any other refusal.
pub fn read_standard_input_window_size() -> io::Result<Option<WindowSize>> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCGWINSZ` writes one `winsize` into the live value, which nothing else reads
    // until the call returns.
    let status = unsafe {
        libc::ioctl(
            libc::STDIN_FILENO,
            libc::c_ulong::from(libc::TIOCGWINSZ),
            &raw mut size,
        )
    };
    if status != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOTTY) => Ok(None),
            _ => Err(error),
        };
    }
    Ok(Some(WindowSize {
        num_lines: size.ws_row,
        num_cols: size.ws_col,
        cell_width: size.ws_xpixel.checked_div(size.ws_col).unwrap_or(0),
        cell_height: size.ws_ypixel.checked_div(size.ws_row).unwrap_or(0),
    }))
}

/// This process's standard input set raw, every byte passed through as typed, until
/// [`RawStandardInput::leave`] puts back the settings it had.
#[must_use = "the standard input stays raw until it is left"]
pub struct RawStandardInput {
    settings: Termios,
}

impl RawStandardInput {
    /// Sets this process's standard input raw; `None` when it is no terminal. Fails with the
    /// system's error when its settings cannot be read or set.
    pub fn enter() -> io::Result<Option<Self>> {
        let input = io::stdin();
        if !isatty(&input).map_err(io::Error::from)? {
            return Ok(None);
        }
        let settings = tcgetattr(&input).map_err(io::Error::from)?;
        let mut raw = settings.clone();
        cfmakeraw(&mut raw);
        tcsetattr(&input, SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        Ok(Some(Self { settings }))
    }

    /// Puts back the settings the standard input had. Fails with the system's error.
    pub fn leave(self) -> io::Result<()> {
        tcsetattr(io::stdin(), SetArg::TCSANOW, &self.settings).map_err(io::Error::from)
    }
}

/// Sends `signal` to the foreground process group of the terminal `pty` is the master of, and
/// after a hangup or a terminate `SIGCONT` too, stopped or not, so a stopped job takes it. Fails
/// with the system's error when the group cannot be read or a signal is refused; a group that has
/// ended takes nothing and is no failure.
fn signal_foreground_group(pty: &Pty, signal: TerminalSignal) -> io::Result<()> {
    let group = tcgetpgrp(pty.file()).map_err(io::Error::from)?;
    let group = u32::try_from(group.as_raw()).map_err(io::Error::other)?;
    if signal_group_once(group, posix_signal(signal))? {
        continue_stopped_after(group, signal)?;
    }
    Ok(())
}

/// Kills every process of the session the terminal `pty` is the master of started, its foreground
/// group and its leader's group, whatever signal they ignore. Fails with the system's error when
/// the terminal's groups cannot be read or a kill is refused.
fn end_terminal_session(pty: &Pty) -> io::Result<()> {
    let master = pty.file();
    let foreground = tcgetpgrp(master).map_err(io::Error::from)?;
    let session = tcgetsid(master).map_err(io::Error::from)?;
    for group in [foreground, session] {
        signal_group(
            u32::try_from(group.as_raw()).map_err(io::Error::other)?,
            Signal::SIGKILL,
        )?;
    }
    Ok(())
}

/// A second handle on the master of `pty` whose reads and writes wait, for a caller copying bytes
/// on threads of its own; the master's one open file is shared, so `pty`'s own handle waits too.
/// Fails with the system's error.
pub fn blocking_terminal_master(pty: &Pty) -> io::Result<File> {
    let master = pty.file().try_clone()?;
    let flags =
        OFlag::from_bits_retain(fcntl(&master, FcntlArg::F_GETFL).map_err(io::Error::from)?);
    fcntl(&master, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK)).map_err(io::Error::from)?;
    Ok(master)
}

/// A watch on a terminal's master for output its program wrote that no read has taken yet, which
/// another thread can wake; one poller, so a wait costs no thread and no spin.
pub struct TerminalOutputWatch {
    // Declared before the master, so it drops first, while the master it watches is still open.
    poller: Poller,
    // Held only to keep the registered handle open.
    _master: File,
}

/// The key the master is registered under, the only source the watch's poller holds.
const MASTER_KEY: usize = 0;

impl TerminalOutputWatch {
    /// Watches `master`, a terminal's master, through a handle of its own. Fails with the system's
    /// error.
    pub fn new(master: &File) -> io::Result<Self> {
        let master = master.try_clone()?;
        let poller = Poller::new()?;
        // SAFETY: the watch owns the master's handle and drops it after the poller, so the handle
        // stays open while it is registered.
        unsafe { poller.add_with_mode(&master, Event::readable(MASTER_KEY), PollMode::Level) }?;
        Ok(Self {
            poller,
            _master: master,
        })
    }

    /// Waits until the master holds unread output, answering true, or else, answering false, with
    /// no timeout until [`TerminalOutputWatch::wake`] is called and with one until it passes. A
    /// terminal whose program side all closed reads as holding some, since a read of it then
    /// answers at once. Fails with the system's error.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let give_up_at = timeout.map(|timeout| Instant::now() + timeout);
        let mut events = Events::with_capacity(NonZeroUsize::MIN);
        loop {
            events.clear();
            let remaining =
                give_up_at.map(|give_up_at| give_up_at.saturating_duration_since(Instant::now()));
            self.poller.wait(&mut events, remaining)?;
            if events.iter().any(|event| event.key == MASTER_KEY) {
                return Ok(true);
            }
            // Unbounded, a wake or a spurious return comes here; bounded, an early return waits on.
            if give_up_at.is_none_or(|give_up_at| Instant::now() >= give_up_at) {
                return Ok(false);
            }
        }
    }

    /// Wakes the current wait, or the next one where none is under way. Fails with the system's
    /// error.
    pub fn wake(&self) -> io::Result<()> {
        self.poller.notify()
    }
}

/// Waits for the command `pty` started to exit, past a stop or a continue, reaps it and answers
/// its status; the PTY's drop then sends it nothing. Blocks; fails with the system's error.
fn wait_for_terminal_command(pty: &Pty) -> io::Result<ExitStatus> {
    pty.reap()
}
