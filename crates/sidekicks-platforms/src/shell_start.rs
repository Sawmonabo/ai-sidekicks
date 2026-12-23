//! The launch the daemon sends to its shell mode on a private connection. The mode closes
//! the connection when it starts the program, or reports a startup failure on the way back.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::terminal::TerminalStartFailure;
use sidekicks_contracts::wire::text::NonEmptyText;
use tokio::io::{AsyncRead, AsyncReadExt as _};

#[cfg(unix)]
use crate::posix::shell_start::resource_failure;
#[cfg(target_os = "windows")]
use crate::windows::shell_start::resource_failure;

/// The environment variable that names the `shell` mode's end of the daemon's start confirmation:
/// the inherited descriptor's number on macOS and Linux, the named pipe's name on Windows. It is
/// the only entry the mode's own environment needs.
pub const SHELL_START_CONFIRMATION: &str = "SIDEKICKS_SHELL_START_CONFIRMATION";

/// Whether the `shell` mode stays a process of its own in the folder it was spawned in, with the
/// shell its child started in the shell's folder: on Windows; on macOS and Linux the mode enters
/// the shell's folder and becomes the shell.
pub const DOES_SHELL_MODE_KEEP_ITS_FOLDER: bool = cfg!(target_os = "windows");

/// Reads the file system location the shell encoded as UTF-8 and base64 in its prompt mark.
pub fn shell_prompt_folder(encoded: &[u8]) -> Option<PathBuf> {
    let path = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
    (crate::PathRules::NATIVE.names_complete_location(&path) && !path.contains('\0'))
        .then(|| PathBuf::from(path))
}

/// The most bytes one shell launch frame holds, so a reader never allocates past it: far above one
/// launch with the largest environment a system lets a program start with.
pub(crate) const SHELL_LAUNCH_MAX_BYTES: usize = 16 * 1024 * 1024;

/// One shell the `shell` mode starts: the program, its arguments, the folder it starts in and
/// exactly its environment. It derives no `Debug`, since the environment may hold secrets.
pub struct ShellStart {
    /// The shell's program: an absolute path, or a bare name looked up on the environment's `PATH`.
    pub program: String,
    /// The arguments the program starts with, in order.
    pub arguments: Vec<String>,
    /// Text the program parses itself, written after the arguments exactly as given on Windows;
    /// macOS and Linux, which hand a program its arguments unparsed, pass it as one last argument.
    pub raw_command_tail: Option<String>,
    /// The folder the shell starts in: on macOS and Linux the mode enters it before its exec, and
    /// on Windows the shell is started in it while the mode keeps the folder it was spawned in.
    pub folder: PathBuf,
    /// Exactly the shell's environment, in order, one entry per name; a name is never empty and
    /// holds no `=`, and no name or value holds a NUL.
    pub environment: Vec<(String, String)>,
}

/// A failed launch reported to the daemon. Only the cause reaches the terminal tab.
#[derive(Debug, thiserror::Error, Serialize, Deserialize)]
#[error("{detail}")]
pub struct ShellLaunchFailure {
    /// The cause for the terminal tab.
    pub cause: TerminalStartFailure,
    detail: String,
}

/// Why the `shell` mode could not prepare its own process to start a shell.
#[derive(Debug, thiserror::Error)]
pub enum ShellStartError {
    /// The daemon that opened the shell is no longer the mode's parent, so the shell would outlive
    /// it.
    #[error("the daemon that opened this shell is no longer its parent")]
    DaemonGone,
    /// The system refused to arm the parent-death signal or clear the huge-page switch.
    #[error("the system refused to arm the shell's process")]
    ArmingRefused(#[source] io::Error),
    /// The system refused to make the terminal the mode started on its controlling one.
    #[error("the system refused to make the shell's terminal its controlling one")]
    TerminalRefused(#[source] io::Error),
    /// The system refused to enter the shell's folder: it is gone, not a folder, or not open to
    /// the user.
    #[error("the system refused to enter the shell's folder")]
    FolderRefused(#[source] io::Error),
    /// The shell program could not be started.
    #[error("the system refused to start the shell program")]
    ProgramRefused(#[source] io::Error),
    /// The system refused to set `SIGPIPE` back to its default.
    #[error("the system refused to set SIGPIPE back to its default")]
    SignalResetRefused(#[source] io::Error),
    /// No confirmation and launch came from the daemon that opened the shell: the mode's
    /// environment names no end, another process wrote it, or it ended early; the mode starts
    /// nothing.
    #[error("the daemon that opened this shell did not confirm its start")]
    Unconfirmed(#[source] io::Error),
}

impl ShellStart {
    /// The shell bootstrap without a local person's terminal privileges.
    pub const SANDBOX_MODE: &str = "sandbox-shell";

    /// Starts and confirms a terminal mode on the spawner thread. A failed confirmation closes
    /// the transport before waiting for the mode to exit.
    pub fn open_terminal(
        program: &Path,
        arguments: &[String],
        folder: &Path,
        rows: u16,
        columns: u16,
    ) -> io::Result<(crate::ShellLaunchWriter, crate::Pty, u32)> {
        #[cfg(target_os = "linux")]
        if arguments
            .first()
            .is_some_and(|mode| mode == Self::SANDBOX_MODE)
        {
            return crate::linux::shell_start_confirmation::start_in_sandbox(
                program, arguments, folder, rows, columns,
            );
        }
        let confirmation = crate::ShellStartConfirmation::new()?;
        let pty = crate::start_terminal(&crate::TerminalStart {
            program,
            arguments,
            folder,
            rows,
            columns,
            confirmation: &confirmation,
        })?;
        let started = crate::child_process_id(&pty)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the system reported no process id for the shell mode",
                )
            })
            .and_then(move |process_id| {
                let mut confirmation = confirmation;
                confirmation.confirm(process_id)?;
                Ok((confirmation.launch_writer()?, process_id))
            });
        match started {
            Ok((writer, id)) => Ok((writer, pty, id)),
            Err(error) => {
                crate::release_terminal(pty, || {});
                Err(error)
            }
        }
    }

    /// Executes only a launch confirmed by the parent inside the provider's sandbox.
    pub fn run_in_sandbox(parent: u32) -> Result<(), ShellStartError> {
        #[cfg(target_os = "linux")]
        return crate::posix::shell_start::run_in_sandbox(parent);
        #[cfg(not(target_os = "linux"))]
        return crate::run_shell_start(parent);
    }

    /// The frame the daemon writes after the start's confirmation: its body's length as four
    /// little-endian bytes, then the launch's length-prefixed texts. Fails with
    /// `InvalidInput` for a folder that is not text, an environment entry with an empty name, an
    /// `=` in its name or a NUL, and a frame past its bound.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut frame = vec![0; size_of::<u32>()];
        check_environment(&self.environment)?;
        let folder = self.folder.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the shell folder {} is not text", self.folder.display()),
            )
        })?;
        put_text(&mut frame, &self.program)?;
        put_count(&mut frame, self.arguments.len())?;
        for argument in &self.arguments {
            put_text(&mut frame, argument)?;
        }
        frame.push(u8::from(self.raw_command_tail.is_some()));
        if let Some(tail) = &self.raw_command_tail {
            put_text(&mut frame, tail)?;
        }
        put_text(&mut frame, folder)?;
        put_count(&mut frame, self.environment.len())?;
        for (name, value) in &self.environment {
            put_text(&mut frame, name)?;
            put_text(&mut frame, value)?;
        }
        let body_length = frame.len() - size_of::<u32>();
        if body_length > SHELL_LAUNCH_MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the shell's launch is past the frame's bound",
            ));
        }
        let length = u32::try_from(body_length).expect("the bound fits four bytes");
        frame[..size_of::<u32>()].copy_from_slice(&length.to_le_bytes());
        Ok(frame)
    }

    /// Reads a frame from `reader`, written by [`Self::encode`]. Fails with `InvalidData` for a
    /// length past the bound, a text that is not UTF-8, an environment entry the mode could not
    /// hand on or bytes left over, and with the read's error, `UnexpectedEof` when the frame ends
    /// early.
    pub(crate) fn read_from(reader: &mut impl io::Read) -> io::Result<Self> {
        let mut length = [0; size_of::<u32>()];
        reader.read_exact(&mut length)?;
        let length = usize::try_from(u32::from_le_bytes(length)).map_err(io::Error::other)?;
        if length > SHELL_LAUNCH_MAX_BYTES {
            return Err(invalid_frame("its length is past the bound"));
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let mut cursor = body.as_slice();
        let shell = take_start(&mut cursor)?;
        if !cursor.is_empty() {
            return Err(invalid_frame("bytes follow the launch"));
        }
        Ok(shell)
    }
}

impl ShellLaunchFailure {
    /// A failure while allocating the terminal itself at the system's PTY limit.
    #[cfg(unix)]
    pub(crate) fn terminal_limit(error: &io::Error) -> Self {
        Self {
            cause: TerminalStartFailure::SystemLimitReached {},
            detail: format!("the system could not allocate another terminal: {error}"),
        }
    }

    /// Classifies a failure while preserving the diagnostic for the daemon's log.
    pub fn from_error(error: &(dyn Error + 'static)) -> Self {
        let mut cause = TerminalStartFailure::Other {};
        let mut detail = error.to_string();
        let mut source = Some(error);
        while let Some(current) = source {
            if let Some(failure) = current.downcast_ref::<Self>() {
                cause = failure.cause.clone();
                break;
            }
            if let Some(system) = current.downcast_ref::<io::Error>() {
                cause = if matches!(
                    system.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                ) {
                    TerminalStartFailure::DiskFull {}
                } else if system.kind() == io::ErrorKind::OutOfMemory {
                    TerminalStartFailure::SystemLimitReached {}
                } else {
                    resource_failure(system).unwrap_or(cause)
                };
                if let Some(inner) = system.get_ref() {
                    source = Some(inner);
                    continue;
                }
            }
            source = current.source();
            if let Some(next) = source {
                detail.push_str(": ");
                detail.push_str(&next.to_string());
            }
        }
        Self { cause, detail }
    }

    /// Classifies an error reading or entering the session's own working folder.
    pub fn folder(error: &io::Error) -> Self {
        let cause = if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        ) {
            TerminalStartFailure::WorkingFolderGone {}
        } else if error.kind() == io::ErrorKind::PermissionDenied {
            TerminalStartFailure::WorkingFolderAccessDenied {}
        } else {
            return Self::from_error(error);
        };
        Self {
            cause,
            detail: format!("the shell could not enter its working folder: {error}"),
        }
    }
}

impl ShellStartError {
    /// Reports a failure to the daemon before closing the confirmation. Never writes to the PTY.
    pub(crate) fn report(&self, program: &str, mut writer: impl io::Write) -> Result<(), Self> {
        let failure = match self {
            Self::FolderRefused(error) => ShellLaunchFailure::folder(error),
            Self::ProgramRefused(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                ShellLaunchFailure {
                    cause: NonEmptyText::new(program.to_owned())
                        .map_or(TerminalStartFailure::Other {}, |program| {
                            TerminalStartFailure::ProgramNotFound { program }
                        }),
                    detail: format!("the shell program {program} could not be started: {error}"),
                }
            }
            Self::DaemonGone
            | Self::ArmingRefused(_)
            | Self::TerminalRefused(_)
            | Self::SignalResetRefused(_)
            | Self::ProgramRefused(_)
            | Self::Unconfirmed(_) => ShellLaunchFailure::from_error(self),
        };
        let reply = serde_json::to_vec(&failure)
            .map_err(|error| Self::Unconfirmed(io::Error::other(error)))?;
        writer.write_all(&reply).map_err(Self::Unconfirmed)
    }
}

/// The mode closes its private end when the shell starts. Only a failed launch sends a reply.
pub(crate) async fn read_launch_result(reader: impl AsyncRead + Unpin) -> io::Result<()> {
    let mut report = Vec::new();
    match reader
        .take(SHELL_LAUNCH_MAX_BYTES as u64)
        .read_to_end(&mut report)
        .await
    {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
        Err(error) => return Err(error),
    }
    if report.is_empty() {
        return Ok(());
    }
    let failure: ShellLaunchFailure = serde_json::from_slice(&report)?;
    Err(io::Error::other(failure))
}

/// Refuses an environment the `shell` mode could not hand on as given: an empty name, an `=` in a
/// name, or a NUL anywhere. The value may hold a secret, so the error names only the entry.
fn check_environment(environment: &[(String, String)]) -> io::Result<()> {
    for (index, (name, value)) in environment.iter().enumerate() {
        if name.is_empty() || name.contains('=') || name.contains('\0') || value.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "shell environment entry {index} has an empty name, an `=` in its name or \
                     a NUL"
                ),
            ));
        }
    }
    Ok(())
}

// Writes a count as four little-endian bytes; fails past four bytes.
fn put_count(frame: &mut Vec<u8>, count: usize) -> io::Result<()> {
    let count =
        u32::try_from(count).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    frame.extend_from_slice(&count.to_le_bytes());
    Ok(())
}

// Writes a text's length, then its bytes.
fn put_text(frame: &mut Vec<u8>, text: &str) -> io::Result<()> {
    put_count(frame, text.len())?;
    frame.extend_from_slice(text.as_bytes());
    Ok(())
}

// Reads one launch from the front of `cursor`.
fn take_start(cursor: &mut &[u8]) -> io::Result<ShellStart> {
    let program = take_text(cursor)?;
    let argument_count = take_count(cursor)?;
    let arguments = (0..argument_count)
        .map(|_| take_text(cursor))
        .collect::<io::Result<Vec<_>>>()?;
    let raw_command_tail = match take_bytes(cursor, 1)? {
        [0] => None,
        [1] => Some(take_text(cursor)?),
        _ => return Err(invalid_frame("its raw tail's mark is neither 0 nor 1")),
    };
    let folder = PathBuf::from(take_text(cursor)?);
    let entry_count = take_count(cursor)?;
    let environment = (0..entry_count)
        .map(|_| Ok((take_text(cursor)?, take_text(cursor)?)))
        .collect::<io::Result<Vec<_>>>()?;
    check_environment(&environment)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(ShellStart {
        program,
        arguments,
        raw_command_tail,
        folder,
        environment,
    })
}

// Reads a count from the front of `cursor`.
fn take_count(cursor: &mut &[u8]) -> io::Result<usize> {
    let bytes = take_bytes(cursor, size_of::<u32>())?;
    let count = u32::from_le_bytes(bytes.try_into().expect("four bytes were taken"));
    usize::try_from(count).map_err(io::Error::other)
}

// Reads a text from the front of `cursor`.
fn take_text(cursor: &mut &[u8]) -> io::Result<String> {
    let length = take_count(cursor)?;
    let bytes = take_bytes(cursor, length)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

// Takes `length` bytes from the front of `cursor`; fails when fewer are left.
fn take_bytes<'frame>(cursor: &mut &'frame [u8], length: usize) -> io::Result<&'frame [u8]> {
    if cursor.len() < length {
        return Err(invalid_frame("it ends inside a value"));
    }
    let (taken, rest) = cursor.split_at(length);
    *cursor = rest;
    Ok(taken)
}

// A frame that is not one launch frame.
fn invalid_frame(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the shell's launch frame is malformed: {why}"),
    )
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use super::ShellStart;

    fn start(program: &str, environment: &[(&str, &str)]) -> ShellStart {
        ShellStart {
            program: program.to_owned(),
            arguments: vec!["-l".to_owned(), String::new()],
            raw_command_tail: Some("a \"b\" c".to_owned()),
            folder: PathBuf::from("/a folder"),
            environment: environment
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    // A shell receives each value exactly, including newlines and empty values.
    #[test]
    fn the_frame_carries_the_launch_exactly_and_refuses_a_broken_one() {
        let launch = start("zsh", &[("EQUATION", "a=b\nc"), ("EMPTY", "")]);
        let frame = launch.encode().expect("the launch encodes");
        let read = ShellStart::read_from(&mut frame.as_slice()).expect("the frame reads");
        assert_eq!(read.program, launch.program);
        assert_eq!(read.arguments, launch.arguments);
        assert_eq!(read.raw_command_tail, launch.raw_command_tail);
        assert_eq!(read.folder, launch.folder);
        assert_eq!(read.environment, launch.environment);
        let cut = &frame[..frame.len() - 1];
        assert_eq!(
            ShellStart::read_from(&mut &cut[..])
                .map(drop)
                .map_err(|error| error.kind()),
            Err(io::ErrorKind::UnexpectedEof)
        );
        let mut past_bound = frame.clone();
        past_bound[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            ShellStart::read_from(&mut past_bound.as_slice())
                .map(drop)
                .map_err(|error| error.kind()),
            Err(io::ErrorKind::InvalidData)
        );
        for (name, value) in [("", "x"), ("A=B", "x"), ("A\0", "x"), ("A", "x\0")] {
            let refused = start("zsh", &[(name, value)]);
            assert_eq!(
                refused.encode().map(drop).map_err(|error| error.kind()),
                Err(io::ErrorKind::InvalidInput)
            );
        }
    }
}
