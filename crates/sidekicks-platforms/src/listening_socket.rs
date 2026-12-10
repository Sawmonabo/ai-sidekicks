//! A listening TCP socket on this machine and the process holding it, and the reader's absent form
//! on the systems that have none yet.

#[cfg(not(target_os = "macos"))]
use std::io;
use std::net::SocketAddr;

/// A listening TCP socket and the process holding it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListeningSocket {
    /// The address and port it is bound to.
    pub address: SocketAddr,
    /// The process holding it.
    pub process_id: u32,
}

/// The machine's listening TCP sockets: `None` here, where no reader exists yet, so a caller starts
/// no discovery loop. Never fails.
#[cfg(not(target_os = "macos"))]
pub fn read_listening_sockets() -> Option<io::Result<Vec<ListeningSocket>>> {
    None
}
