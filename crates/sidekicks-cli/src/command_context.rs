//! The output streams one run of the command line writes to: the real process streams in `main`,
//! buffers in a test. A command's result goes to `stdout`; every diagnostic goes to `stderr`.

use std::io::Write;

use sidekicks_platforms::DaemonInstance;

/// The daemon instance targeted by a run and the streams it writes to.
pub(crate) struct CommandContext<Output: Write, ErrorOutput: Write> {
    /// Which daemon instance the command can reach.
    pub(crate) instance: DaemonInstance,
    /// Where a command's result goes, written only once the command can no longer fail.
    pub(crate) stdout: Output,
    /// Where every refusal and failure goes.
    pub(crate) stderr: ErrorOutput,
    /// Whether text written to `stdout` may carry terminal styles.
    pub(crate) is_stdout_styled: bool,
    /// Whether text written to `stderr` may carry terminal styles.
    pub(crate) is_stderr_styled: bool,
}
