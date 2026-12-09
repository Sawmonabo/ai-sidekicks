//! A stored path carried from a folder that moved into the folder's new place.

use std::path::Path;

use crate::trust_envelope::is_contained_within;

/// `path` in `new_root` where it sits in `old_root`, compared by components as the trust envelope
/// compares them, its components below the root kept as they are; `None` when it sits outside.
pub(crate) fn rebased_path(path: &Path, old_root: &Path, new_root: &Path) -> Option<String> {
    if !is_contained_within(path, old_root) {
        return None;
    }
    let mut rebased = new_root.to_path_buf();
    rebased.extend(path.components().skip(old_root.components().count()));
    Some(rebased.to_string_lossy().into_owned())
}
