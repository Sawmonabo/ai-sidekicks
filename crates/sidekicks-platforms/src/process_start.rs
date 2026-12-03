//! What a process started with: its arguments and its environment, as each platform's module reads
//! them.

/// The arguments and environment a process started with, as the system shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStart {
    /// The process's arguments, its program's name as it was started first.
    pub arguments: Vec<String>,
    /// The environment it started with, one `NAME=value` entry each.
    pub environment: Vec<String>,
}
