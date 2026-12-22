//! The lifecycle a command wrapper observes while the system runs a relayed terminal command.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use crate::InputTerminal;

/// Starts the wrapper again when the terminal needs a session leader to launch the command.
pub struct TerminalWrapperRestart {
    /// The wrapper's absolute program path.
    pub program: PathBuf,
    /// The name that selects the wrapper's own mode.
    pub argument_zero: OsString,
    /// The wrapper mode's own arguments and the command it starts.
    pub arguments: Vec<String>,
}

/// A relayed terminal command and the information a platform may require to launch it.
pub struct RelayedTerminalCommand<'command> {
    /// The program, arguments, working directory and environment changes.
    pub command: &'command Command,
    /// The command's own name when supplied by the caller.
    pub argument_zero: Option<&'command OsStr>,
    /// The job to join at launch when the platform cannot inherit the command's limit.
    pub memory_group: Option<String>,
    /// A terminal restart, absent for commands inheriting ordinary pipes.
    pub restart: Option<Box<dyn FnOnce() -> io::Result<TerminalWrapperRestart> + 'command>>,
}

/// Input observations a relayed terminal can read without touching the person's input bytes.
pub enum RelayedTerminalReading {
    /// A pseudoterminal master's facts and the end of the command's output already forwarded.
    Terminal {
        /// The terminal and its current input settings.
        terminal: InputTerminal,
        /// The last output bytes that reached the original terminal.
        output_tail: String,
    },
    /// A confirmed input wait and how the caller should display input.
    InputWait(RelayedInputWait),
}

/// A relayed command's confirmed wait and whether its input must be masked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayedInputWait {
    /// Whether the command is confirmed blocked on input.
    pub is_waiting: bool,
    /// Whether the application must mask the person's input.
    pub should_mask_input: bool,
}

/// Stops the terminal session and calls the wrapper's acknowledgment before letting its exit go.
pub type RelayedTerminalStop = Box<dyn Fn(&dyn Fn()) -> io::Result<()> + Send>;

/// The wrapper's side of relaying a terminal. Callbacks may run on helper threads.
pub trait RelayedTerminalObserver: Send + Sync + 'static {
    /// Reports that the command started.
    fn started(&self);
    /// Reports the actual command's end, which may precede transport shutdown.
    fn exited(&self, status: ExitStatus);
    /// Whether to start observation of the command's input.
    fn observes_input(&self) -> bool;
    /// Reports a changed input observation.
    fn input_read(&self, reading: RelayedTerminalReading);
    /// Registers a stop where the executor's stop does not end the command's session.
    fn follow_stops(&self, stop: RelayedTerminalStop);
    /// Reports an operation that could not be completed while the command was active.
    fn warn(&self, message: &str);
}
