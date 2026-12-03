//! A shell's output on the daemon's side: the daemon's own copy of its screen, which answers the
//! questions a program asks its terminal, and the one feed each watcher reads the output through.

pub(crate) mod screen;
pub mod stream;
