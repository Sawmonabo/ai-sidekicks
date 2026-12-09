//! Whether a path lies in a trash, as the file manager answers it: the user's own trash or the one
//! on the volume holding the path, the trash a Finder delete moves an entry into.

use std::io;
use std::path::Path;
use std::ptr::NonNull;

use objc2_foundation::{
    NSFileManager, NSSearchPathDirectory, NSSearchPathDomainMask, NSURL, NSURLRelationship,
};

/// Whether `path`, a resolved path, lies inside the trash of the volume holding it. Fails with
/// `InvalidInput` when the path cannot be made a file address, and with the file manager's error
/// when it cannot answer.
pub(crate) fn is_in_trash(path: &Path) -> io::Result<bool> {
    let address = NSURL::from_directory_path(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` cannot be made a file address", path.display()),
        )
    })?;
    let mut relationship = NSURLRelationship::Other;
    // SAFETY: `relationship` is a live value the call writes its answer into. No domain is given,
    // so the file manager picks the trash of the volume holding the path.
    unsafe {
        NSFileManager::defaultManager().getRelationship_ofDirectory_inDomain_toItemAtURL_error(
            NonNull::from(&mut relationship),
            NSSearchPathDirectory::TrashDirectory,
            NSSearchPathDomainMask::empty(),
            &address,
        )
    }
    .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(relationship == NSURLRelationship::Contains)
}
