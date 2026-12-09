//! The reads on the person's own Codex folder: a read with no service of the daemon's there to run
//! on runs on a read's transient service on the folder, which holds the folder until it has
//! stopped, so at most one such service runs on the folder at a time, whatever it reads.

pub(crate) mod read;
pub(crate) mod stored_turns;
