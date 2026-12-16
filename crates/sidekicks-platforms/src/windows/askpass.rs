//! Git and ssh ask their questions over a fresh, account-only local pipe per broker.

use std::io;
use std::path::{Path, PathBuf};

use interprocess::local_socket::tokio::Listener;

use crate::windows::private_pipe::random_pipe_name;
use crate::windows::socket::listener::bind_socket_listener;

/// Opens an exclusive pipe whose access list admits this account on this machine alone.
/// Fails if the system cannot draw a name or create the listener.
pub fn askpass_listener(_folder: &Path) -> io::Result<(Listener, PathBuf)> {
    let path = PathBuf::from(random_pipe_name(r"\\.\pipe\ai-sidekicks-askpass-")?);
    Ok((bind_socket_listener(&path)?, path))
}
