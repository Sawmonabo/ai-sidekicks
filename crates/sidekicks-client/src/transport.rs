//! Local sockets and authenticated channels share the same lane reader and writer, JSON-RPC
//! calls and subscription streams. Switching carriers below a channel preserves the link.

pub mod daemon_requests;
pub mod json_rpc;
pub mod link;
pub mod local_socket;
pub mod subscription;
