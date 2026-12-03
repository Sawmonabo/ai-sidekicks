//! Whether a command waits on its console's input, as Windows shows it: a console has no master a
//! terminal reading comes from, so the console helper's reading of the console is the input wait's
//! source.

mod command;
#[cfg(test)]
mod tests;
mod thread;

use std::io::{self, ErrorKind};

use crate::input_wait::{InputTerminal, InputWaitReading};
use crate::spawner::Spawner;
use crate::terminal::ConsoleReading;
use crate::windows::pinned_process::PinnedProcess;
use crate::windows::terminal::{ConsoleAttachment, console_process_ids, is_console_echo_off};

/// How an owned Windows command's console takes input, independently of any blocked read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsoleInputMode {
    /// Whether the command still has an attached input console.
    pub accepts_input: bool,
    /// Whether the console's input echo is off.
    pub is_echo_off: bool,
}

/// Reads the input mode of a command started by this helper's own wrapper. Only call in a
/// dedicated helper process which the wrapper can stop if a native console call blocks.
pub fn read_console_input_mode(pid: u32) -> io::Result<ConsoleInputMode> {
    read_owned_console(pid, |_, _| {
        Ok(ConsoleInputMode {
            accepts_input: true,
            is_echo_off: is_console_echo_off()?,
        })
    })
}

/// Reads a command's input mode and pending reads on its own Windows console. Only call in a
/// dedicated helper process which the wrapper can stop if a native console call blocks.
pub fn read_console_input_wait(pid: u32) -> io::Result<InputWaitReading> {
    read_owned_console(pid, |command, members| {
        Ok(InputWaitReading {
            is_waiting: thread::has_pending_console_read(command, members)?,
            is_waiting_in_select: false,
            accepts_input: true,
            is_echo_off: is_console_echo_off()?,
        })
    })
}

fn read_owned_console<T>(
    pid: u32,
    read: impl FnOnce(&command::OwnedCommand, &[PinnedProcess]) -> io::Result<T>,
) -> io::Result<T> {
    let command = command::OwnedCommand::open(pid)?;
    let attachment = ConsoleAttachment::attach(pid)?;
    let reading = (|| {
        let members = command.pin_members(console_process_ids(None)?)?;
        let reading = read(&command, &members)?;
        command.check_members(&members, &console_process_ids(None)?)?;
        Ok(reading)
    })();
    attachment.leave()?;
    reading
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

fn console_read_only() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "a console's input wait is read by the console helper",
    )
}
