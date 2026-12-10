//! The MCP servers a provider declares and runs: the read of their declarations, the strip and
//! fold of a declared address, each session leg's status readings, the folder a sign-in through a
//! provider's own client runs in, and the write of a declaration and what the provider holds before
//! and after it; what one working server of a session offers to attach; the switch of a session's
//! own set of servers and when it reaches the provider; and the list and switch of a provider
//! whose switch is the project's.

pub mod address;
pub mod project_servers;
pub mod read;
pub mod resources;
pub mod session_switch;
pub mod sign_in_folder;
pub mod status;
pub mod write;
