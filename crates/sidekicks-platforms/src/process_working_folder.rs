//! A process's working folder on the systems that have no reader of it yet.

use std::io;
use std::path::PathBuf;

/// The working folder of process `process_id`: `None` here, where no reader exists yet. Never
/// fails.
pub fn read_process_working_folder(_process_id: u32) -> Option<io::Result<PathBuf>> {
    None
}
