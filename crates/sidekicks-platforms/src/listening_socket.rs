//! A listening TCP socket and its owner on this machine.

use std::net::SocketAddr;

/// A listening TCP socket and the process holding it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListeningSocket {
    /// The address and port it is bound to.
    pub address: SocketAddr,
    /// The process holding it.
    pub process_id: u32,
}
