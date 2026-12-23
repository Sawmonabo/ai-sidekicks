//! A repository's git folder as a session's sandboxed commands meet it: the names every driver's
//! sandbox keeps a command from writing, the empty folders and files a provider's sandbox leaves
//! behind, the record taken before a session's first command, and the sweep that removes what a
//! session left once no command of any session on that folder can still run.

pub(crate) mod distribution;
pub mod leftovers;
pub mod protected_set;
pub mod start_record;
pub mod sweep;
