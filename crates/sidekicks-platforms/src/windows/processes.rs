//! This process's user's processes, which Windows does not list: the daemon's job ends every
//! process it started when the daemon ends, so no search for them runs.

use std::io::{self, ErrorKind};

/// Lists no processes. Always fails with `Unsupported`.
pub fn list_user_process_ids() -> io::Result<Vec<u32>> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "Windows lists no user's processes here",
    ))
}

/// Reads the working directory of a selected process without requesting its environment.
/// Reports `NotFound` if the process exited or the system hides its folder.
pub fn read_process_working_folder(process_id: u32) -> io::Result<std::path::PathBuf> {
    let mut table = crate::ProcessTable::default();
    let folders = table.working_folders([process_id]);
    let path = folders.get(&process_id).ok_or(ErrorKind::NotFound)?;
    crate::real_path(path)
}
