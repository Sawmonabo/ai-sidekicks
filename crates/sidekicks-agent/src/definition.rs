//! Saved agent definitions: the reusable agents a machine and a project keep, their files in each
//! form, the table of their records and the store over it, the record rule a provider's file
//! keeps, the one watch over the registries' folders, and the tool catalog an allowlist names
//! from.

pub mod file;
pub mod memory;
pub(crate) mod pack;
pub(crate) mod record;
pub mod registry;
mod resolver;
pub mod run_start_resolution;
pub mod schema;
pub(crate) mod store;
pub mod tool_catalog;
pub(crate) mod watch;

pub use store::AGENT_DEFINITION_STORE_STATEMENT_CAPACITY;
