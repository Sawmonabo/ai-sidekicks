//! A link made again at another path, pointing where the original points.

use std::io;
use std::path::Path;

use crate::held_folder::check_child_name;
use crate::regular_file_open::check_stays_beneath;
use crate::{HeldFolder, IdentifiedEntry, entry_identity};

/// Copy a selected link without following it, retaining its kind and literal
/// target, including dangling or relative names. Keep its original timestamps
/// when requested. Check the caller's ownership before exclusive publication.
/// Refuse a changed parent, source or staged entry and return `AlreadyExists`
/// on a destination collision.
pub fn recreate_link(
    (source_root, from, source): (&Path, &HeldFolder, &Path),
    (destination_root, to, destination): (&Path, &HeldFolder, &Path),
    entry: &IdentifiedEntry,
    preserve_times: bool,
    verify: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !entry.metadata.is_symlink() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let origin = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let landing = destination.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = link_name(source_root, source)?;
    let target = link_name(destination_root, destination)?;
    #[cfg(windows)]
    let _parents = {
        use crate::windows::file_system::hold_parents;
        (
            hold_parents(source_root, name, false)?,
            hold_parents(destination_root, target, false)?,
        )
    };
    let check = || {
        from.require_named_entry(origin)?;
        to.require_named_entry(landing)?;
        let current = entry_identity(source)?;
        if current.identity != entry.identity || !current.metadata.is_symlink() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    };
    check()?;
    match entry_identity(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let ready = || {
        verify()?;
        check()
    };
    #[cfg(unix)]
    let copy = crate::posix::file_system::links::copy(
        (
            &from.folder,
            Path::new(name.file_name().expect("checked source name")),
        ),
        (
            &to.folder,
            Path::new(target.file_name().expect("checked target name")),
        ),
        entry,
        preserve_times,
        ready,
    )?;
    #[cfg(windows)]
    let copy = crate::windows::file_system::links::copy(
        source,
        &to.folder,
        destination,
        entry,
        preserve_times,
        ready,
    )?;
    check()?;
    crate::entry_identity::require_named_entry(destination, &copy)
}

fn link_name<'a>(root: &Path, path: &'a Path) -> io::Result<&'a Path> {
    let relative = path
        .strip_prefix(root)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    check_stays_beneath(relative)?;
    check_child_name(relative.file_name().ok_or(io::ErrorKind::InvalidInput)?)?;
    Ok(relative)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::Path;

    use super::recreate_link;
    use crate::{HeldFolder, entry_identity, make_file_link};

    #[test]
    fn a_dangling_relative_link_is_made_again_as_written_and_never_over_an_entry() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let source_link = scratch.path().join("source-link");
        make_file_link(Path::new("../gone"), &source_link).expect("the source link is made");
        let destination = scratch.path().join("copy");

        let parent = HeldFolder::open_stored(scratch.path(), scratch.path()).expect("the parent");
        let entry = entry_identity(&source_link).expect("the source link");
        let copy = || {
            recreate_link(
                (scratch.path(), &parent, &source_link),
                (scratch.path(), &parent, &destination),
                &entry,
                false,
                || Ok(()),
            )
        };
        copy().expect("the link is made again");

        assert_eq!(
            fs::read_link(&destination).expect("the copy is a link"),
            Path::new("../gone")
        );
        let refusal = copy().expect_err("a link is never made over an entry");
        assert_eq!(refusal.kind(), io::ErrorKind::AlreadyExists);
    }
}
