//! Artifacts and plans: publishing, ingesting and storing what a run produces, with each payload's
//! media type read from its leading bytes and a picture's size from its header, and the record of
//! each plan an agent finished, and the ingest worker that draws a PDF's first page in a child
//! process. All producers share the daemon's upload ledger, content store and memory gate.

pub mod admission;
pub mod attachment_resolver;
pub mod chat_file_versions;
pub(crate) mod detection;
pub mod export;
pub(crate) mod id;
pub mod ingest;
pub mod ingest_worker;
pub mod list;
pub(crate) mod manifest_write;
pub mod payload_store;
pub mod picture_size;
pub mod plans;
pub mod publish;
pub mod read;
pub(crate) mod refusals;
pub mod schema;
mod spool;
pub mod staging;
#[cfg(any(test, feature = "test-support"))]
pub mod test_store;
pub mod validation;
