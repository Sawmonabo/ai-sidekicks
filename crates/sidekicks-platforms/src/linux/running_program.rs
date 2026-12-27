//! The running program's mapped image and its path as Linux names it.

use std::io;
use std::path::Path;

/// Reads this process's mapped executable even after its original path is replaced.
/// Fails if procfs cannot identify it.
pub(crate) fn mapped_image() -> io::Result<crate::EntryIdentity> {
    let metadata = std::fs::metadata("/proc/self/exe")?;
    Ok(crate::posix::entry_identity::identity_of(&metadata))
}

/// Whether Linux's link to the running program names a file since replaced or removed, which the
/// kernel marks by ending the path with ` (deleted)`.
pub(crate) fn is_program_path_marked_replaced(program: &Path) -> bool {
    program
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(b" (deleted)")
}
