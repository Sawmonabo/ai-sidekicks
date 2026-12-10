//! A child started with two pipes beside its standard streams, the browser's DevTools pipe: the
//! parent's halves and child handle its start answers. What it runs is a
//! [`crate::LastingCommand`]; on Windows the start appends
//! `--remote-debugging-io-pipes=<read>,<write>` to its arguments, naming the two inherited handles.

#[cfg(target_os = "linux")]
pub use crate::linux::pipe_child::PipeChildProcess;
#[cfg(target_os = "macos")]
pub use crate::macos::pipe_child::PipeChildProcess;
#[cfg(target_os = "windows")]
pub use crate::windows::pipe_child::PipeChildProcess;

/// The parent's write half of the pipe the child reads on descriptor 3.
#[cfg(unix)]
pub type PipeChildWriter = tokio::net::unix::pipe::Sender;

/// The parent's read half of the pipe the child writes on descriptor 4.
#[cfg(unix)]
pub type PipeChildReader = tokio::net::unix::pipe::Receiver;

/// The parent's write half of the pipe whose read handle the child inherits, named first in its
/// pipes argument.
#[cfg(windows)]
pub type PipeChildWriter = tokio::net::windows::named_pipe::NamedPipeServer;

/// The parent's read half of the pipe whose write handle the child inherits, named second in its
/// pipes argument.
#[cfg(windows)]
pub type PipeChildReader = tokio::net::windows::named_pipe::NamedPipeServer;

/// A started pipe child: the child, killed when this drops before its exit is read, and the
/// parent's halves of its two pipes, whose child ends the parent no longer holds, so the reader
/// reads end of file once the child has ended.
#[derive(Debug)]
pub struct PipeChild {
    /// The child.
    pub process: PipeChildProcess,
    /// Writes what the child reads.
    pub writer: PipeChildWriter,
    /// Reads what the child writes.
    pub reader: PipeChildReader,
}
