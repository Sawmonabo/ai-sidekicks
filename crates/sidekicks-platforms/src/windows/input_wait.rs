//! Whether a command waits on its console's input, as Windows shows it: a console has no master a
//! terminal reading comes from, so the console helper's reading of the console is the input wait's
//! source.

use std::io::{self, ErrorKind};

use windows_sys::Win32::System::Console::{CTRL_C_EVENT, GenerateConsoleCtrlEvent};

use crate::input_wait::{InputTerminal, InputWaitReading};
use crate::spawner::Spawner;
use crate::terminal::ConsoleReading;
use crate::windows::pinned_process::PinnedProcess;
use crate::windows::terminal::{ConsoleAttachment, console_process_ids, is_console_echo_off};

mod command;
mod thread;

/// How an owned Windows command's console takes input, independently of any blocked read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConsoleInputMode {
    /// Whether the command still has an attached input console.
    pub(crate) accepts_input: bool,
    /// Whether the console's input echo is off.
    pub(crate) is_echo_off: bool,
}

/// The input mode and wait evidence sampled on the same owned command console.
#[derive(Debug)]
pub(crate) struct ConsoleInputObservation {
    /// The input mode, available even when the wait cannot be determined.
    pub(crate) mode: ConsoleInputMode,
    /// Whether a thread was waiting on console input, or why the wait could not be determined.
    pub(crate) wait: io::Result<bool>,
}

/// Reads the input mode of a command started by this helper's own wrapper. Only call in a
/// dedicated helper process which the wrapper can stop if a native console call blocks.
pub(crate) fn read_console_input_mode(pid: u32) -> io::Result<ConsoleInputMode> {
    read_owned_console(pid, |_| read_mode())
}

/// Reads a command's input mode and pending reads on its own Windows console. Only call in a
/// dedicated helper process which the wrapper can stop if a native console call blocks.
pub(crate) fn read_console_input_wait(pid: u32) -> io::Result<ConsoleInputObservation> {
    read_wait(pid, None)
}

/// Reads only this line's console programs, including the shell for a built-in input prompt.
pub(crate) fn read_shell_input_wait(pid: u32, started: u64) -> io::Result<ConsoleInputObservation> {
    read_wait(pid, Some(started))
}

fn read_wait(pid: u32, started: Option<u64>) -> io::Result<ConsoleInputObservation> {
    read_owned_console(pid, |command| {
        let mode = read_mode()?;
        let wait = (|| {
            let members = command.pin_members(console_process_ids(None)?)?;
            let foreground;
            let readers = if let Some(started) = started {
                foreground = command.shell_members(&members, started, u64::MAX)?;
                &foreground[..]
            } else {
                &members[..]
            };
            let waiting = thread::has_pending_console_read(command, readers)?;
            command::OwnedCommand::check_members(&members, &console_process_ids(None)?)?;
            Ok(waiting)
        })();
        Ok(ConsoleInputObservation { mode, wait })
    })
}

/// Saves the command's live console processes before interrupting it. The helper retains their
/// handles across the grace period, so a later command cannot inherit an escalation.
pub(crate) fn interrupt_shell(
    pid: u32,
    started: u64,
    requested: u64,
) -> io::Result<Vec<PinnedProcess>> {
    read_owned_console(pid, |command| {
        let members = command.pin_members(console_process_ids(None)?)?;
        let foreground = command.shell_members(&members, started, requested)?;
        for member in &foreground {
            command.check_access(member)?;
        }
        let programs = foreground[1..].to_vec();
        command::OwnedCommand::check_members(&members, &console_process_ids(None)?)?;
        // Windows broadcasts Ctrl+C even to other console groups. If a previous command
        // still has programs attached, only the targeted escalation can safely reach this one.
        if foreground.len() + 1 == members.len() {
            // SAFETY: the helper is attached to the verified command's console and ignores
            // its own event. Both arguments are plain values.
            if unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
        } else if programs.is_empty() {
            return Err(io::Error::other(
                "a console interrupt would reach a background program",
            ));
        }
        Ok(programs)
    })
}

/// Ends only programs pinned at the interrupt that still belong to this console.
pub(crate) fn kill_shell_programs(pid: u32, programs: &[PinnedProcess]) -> io::Result<()> {
    read_owned_console(pid, |command| {
        let attached = console_process_ids(None)?;
        for program in programs.iter().rev() {
            if attached.contains(&program.id())
                && let Some(record) = program.record()?
                && let Some(target) = record.pin()?
            {
                command.check_access(program)?;
                target.kill()?;
            }
        }
        Ok(())
    })
}

/// Reads a wait from a terminal's master, which a console does not have: its wait is the console
/// helper's [`ConsoleReading`] instead. Always fails with `Unsupported`.
pub async fn read_input_wait(
    _spawner: &Spawner,
    _terminal: &InputTerminal,
) -> io::Result<InputWaitReading> {
    Err(console_read_only())
}

/// Checks a wait on a terminal's master, which a console does not have. Always fails with
/// `Unsupported`.
pub async fn may_wait_for_input(_spawner: &Spawner, _terminal: &InputTerminal) -> io::Result<bool> {
    Err(console_read_only())
}

impl From<&ConsoleReading> for InputWaitReading {
    /// The console helper's reading as an input wait: input is taken while a process holds the
    /// console, and echo is off while the console does not echo input. A wait is never confirmed,
    /// since no thread's pending console read is read here, so the command keeps its input line and
    /// only the waiting mark is missing.
    fn from(console: &ConsoleReading) -> Self {
        Self {
            is_waiting: false,
            is_waiting_in_select: false,
            accepts_input: !console.process_ids.is_empty(),
            is_echo_off: !console.is_echo_input,
        }
    }
}

fn read_owned_console<T>(
    pid: u32,
    read: impl FnOnce(&command::OwnedCommand) -> io::Result<T>,
) -> io::Result<T> {
    let command = command::OwnedCommand::open(pid)?;
    let attachment = ConsoleAttachment::attach(command.id())?;
    let reading = (|| {
        let reading = read(&command)?;
        command.check_liveness()?;
        Ok(reading)
    })();
    attachment.leave()?;
    reading
}

fn read_mode() -> io::Result<ConsoleInputMode> {
    Ok(ConsoleInputMode {
        accepts_input: true,
        is_echo_off: is_console_echo_off()?,
    })
}

fn console_read_only() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "a console's input wait is read by the console helper",
    )
}

#[cfg(test)]
mod tests;
