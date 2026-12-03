//! Whether a command waits on its terminal's input: the terminal a wait is read on and the reading
//! every platform answers; each platform's module reads it the way that platform shows it.

use crate::terminal::{TerminalDevice, TerminalMasterReading};

/// The terminal a command's wait is read on: the device of its program side and what its master
/// shows, read by whoever holds the master.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputTerminal {
    /// The device number of the terminal's program side.
    pub device: TerminalDevice,
    /// What the terminal's master showed when the wait was read.
    pub master: TerminalMasterReading,
}

/// Whether a command waits on its terminal's input, whether it takes input at all, and whether
/// what is typed to it is echoed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a separate fact the command's line reads: its two waits, its input and its \
              echo"
)]
pub struct InputWaitReading {
    /// Whether a process of the terminal's foreground group is blocked reading the terminal.
    pub is_waiting: bool,
    /// Whether, when `is_waiting` is not set, a thread of the group waits in `select` or `poll`
    /// with the terminal among its readable descriptors as far as the read can tell, its process
    /// holding no socket, no pipe or FIFO open for reading and no kqueue, and on Linux no inotify,
    /// fanotify or epoll set, no event descriptor and no output unread on the master: a wait a
    /// consumer marks only with the output's own evidence, a prompt-like last line. It is set
    /// where the call's descriptors
    /// are hidden, as macOS hides them from every reader without root and Linux where Yama's ptrace
    /// scope is 2 or 3; elsewhere Linux reads them into `is_waiting`, and Windows never sets it.
    pub is_waiting_in_select: bool,
    /// Whether a process of the terminal's foreground group holds the terminal open for reading.
    pub accepts_input: bool,
    /// Whether the terminal's echo is off, the echo setting alone, which is what masks what is
    /// typed: a password prompt that reads in raw mode clears the line setting with the echo, so a
    /// full-screen program with echo off is masked too.
    pub is_echo_off: bool,
}

/// A Python reader the tests start, which prints `ready` and waits in `select` on the terminal; a
/// POSIX shell line, run only where an inner terminal starts.
#[cfg(any(test, feature = "test-support"))]
pub const SELECT_READER_SCRIPT: &str = "exec python3 -c \"import select, sys; \
     print('ready', flush=True); select.select([sys.stdin], [], [])\"";

/// The same reader holding a pipe open for reading, which its wait may be on instead.
#[cfg(all(test, unix))]
pub(crate) const PIPE_HOLDING_SELECT_READER_SCRIPT: &str = "exec python3 -c \"import os, select, \
     sys; read_end, write_end = os.pipe(); print('ready', flush=True); \
     select.select([sys.stdin], [], [])\"";
