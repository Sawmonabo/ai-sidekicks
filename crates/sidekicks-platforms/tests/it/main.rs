//! The platforms crate's one integration binary.

#[cfg(unix)]
mod fork_count;
#[cfg(target_os = "macos")]
mod listening_sockets;
#[cfg(unix)]
mod no_fork;
#[cfg(unix)]
mod pipe_child;
#[cfg(unix)]
mod secret_pipe;
#[cfg(target_os = "macos")]
mod wake_helper;
