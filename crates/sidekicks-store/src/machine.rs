//! The machine the daemon runs on: its id, owner and name, its two keys for other devices, its
//! registrations, its hosted sign-in, and their tables.

pub mod hosted_account;
pub mod identity_key;
pub mod local;
pub mod registry;
pub(crate) mod schema;
