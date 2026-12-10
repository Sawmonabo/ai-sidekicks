//! The switch of a session's own set of tool servers, for a driver that starts each session with
//! its own set, and when the switch reaches the provider, as the driver answers it.

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

use crate::driver::contract::error::DriverError;
use crate::driver::session_control::SessionToolServer;

/// The switch of a session's own set of tool servers.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
pub trait SessionMcpServers: Send + Sync {
    /// Switches `session_id`'s tool servers to `tool_servers`, the whole set with each server's
    /// switch: written first to the stored set of run `run_id`'s leg, which a relaunch reads, then
    /// carried to the live conversation, answering when the provider takes it; nothing another
    /// session reads changes. Fails only as the stored write fails, with nothing applied; once the
    /// set is stored, a live apply that cannot land now answers that the switch waits for the next
    /// turn, or the next start once closed.
    fn switch(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_servers: Vec<SessionToolServer>,
    ) -> BoxFuture<'_, Result<McpSessionSwitch, DriverError>>;
}

/// When a switch of a session's tool servers reaches the provider; the stored set holds the switch
/// in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpSessionSwitch {
    /// The live conversation runs with the switched set now.
    Applied,
    /// The live conversation takes the switched set before its next turn.
    AtNextTurn,
    /// The session has no live conversation; its next start or resume takes the switched set.
    AtNextStart,
}
