//! The answers the daemon gives Codex's hooks: the hooks entry's table, the dispatch to the
//! answerers, the daemon's own call checks over the runs the calls belong to, and the pauses.

pub(super) mod call_checks;
pub(super) mod pause;
pub(super) mod server;
pub(super) mod tools;
