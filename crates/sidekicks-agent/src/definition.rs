//! Saved agent definitions: the reusable agents a machine and a project keep, their files in each
//! form, the table of their records and the store over it, the record rule a provider's file
//! keeps, the one watch over the registries' folders, and the tool catalog an allowlist names
//! from.

pub mod file;
pub(crate) mod record;
pub mod schema;
mod store;
pub mod tool_catalog;
#[expect(
    dead_code,
    reason = "the daemon's start, the agent registry and the skills registry"
)]
mod watch;
