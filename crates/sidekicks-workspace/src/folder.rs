//! The machine's folders: the key every folder comparison uses, whether a folder is known gone, the
//! listing another device's folder chooser reads, the folders the service reaches with the sessions
//! using each, and a stored path carried into a folder's new place.

pub(crate) mod absence;
pub mod canonical_path;
pub mod list;
pub(crate) mod moved_path;
pub mod usage;
