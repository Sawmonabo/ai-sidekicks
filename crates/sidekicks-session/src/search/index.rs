//! The search index: how a stored row maps to an index key and how rows are read for it, the
//! batches rows fill, the outbox that feeds it and its tables, applying the outbox, opening or
//! building the index, the `index` mode that builds it in a child process, and the live index the
//! daemon serves searches from.

pub mod applier;
pub(crate) mod batch_builder;
mod binding;
pub mod build_mode;
pub(crate) mod columns;
pub mod live;
pub mod outbox;
pub mod rebuild;
pub(crate) mod rows;
pub(crate) mod schema;
mod system_messages;
