//! Whether a command waits on its terminal's input: the terminal a wait is read on and the reading
//! every platform answers; each platform's module reads it the way that platform shows it.

use crate::terminal::{TerminalDevice, TerminalMasterReading};
use std::time::Duration;

/// The cheap checks' delays after the last output; past the last, one comes every gap.
const CHEAP_CHECK_DELAYS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];

/// The gap between cheap checks past their delays.
pub(crate) const CHEAP_INPUT_WAIT_GAP: Duration = Duration::from_millis(500);

/// When the cheap check numbered `checks_done` comes after the last output: 50, 100 and 200 ms,
/// then every 500 ms.
pub fn cheap_input_check_delay(checks_done: usize) -> Duration {
    if let Some(delay) = CHEAP_CHECK_DELAYS.get(checks_done) {
        return *delay;
    }
    let past = u32::try_from(checks_done + 1 - CHEAP_CHECK_DELAYS.len()).unwrap_or(u32::MAX);
    CHEAP_CHECK_DELAYS[CHEAP_CHECK_DELAYS.len() - 1] + CHEAP_INPUT_WAIT_GAP * past
}

/// The first gap after a positive cheap input check before reading threads in full.
pub const FIRST_FULL_INPUT_WAIT_GAP: Duration = Duration::from_secs(1);

/// The rolling window and upper delay of full input-wait reads.
pub const FULL_INPUT_WAIT_WINDOW: Duration = Duration::from_secs(60);

/// The maximum full input-wait reads per command in the rolling window.
pub const FULL_INPUT_WAITS_PER_WINDOW: usize = 6;

/// The command's confirmed wait and whether its input must be masked while echo is off or unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandConsoleInput {
    /// Whether a console reader is confirmed blocked on input.
    pub is_waiting: bool,
    /// Whether the application must mask the person's input.
    pub should_mask_input: bool,
}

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
