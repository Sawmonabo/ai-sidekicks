//! Optional reads treat only `NotFound` as absence. Path checks can also recognize a name
//! the filesystem cannot hold.

use std::io;

/// A file-system result whose `NotFound` failure means nothing is at the path.
pub trait MissingEntry<T> {
    /// The value, `None` when the call failed with `NotFound`, or any other failure as it came.
    fn none_if_missing(self) -> io::Result<Option<T>>;
}

/// Whether `error` says the path names nothing: no entry there (`NotFound`), a component that is
/// a file and not a folder (`NotADirectory`), or a name the system cannot hold
/// (`InvalidFilename`), each of which every system reports for a path that cannot exist.
pub fn is_missing_entry(error: &io::Error) -> bool {
    sidekicks_platforms::is_path_gone(error) || error.kind() == io::ErrorKind::InvalidFilename
}

impl<T> MissingEntry<T> for io::Result<T> {
    fn none_if_missing(self) -> io::Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(failure) => Err(failure),
        }
    }
}
