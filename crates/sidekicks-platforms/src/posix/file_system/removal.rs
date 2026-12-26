//! Empty a selected tree one entry at a time. Keep the original root and
//! recent streams open, with no list of siblings or recursion on the stack.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use super::{entry_names, open_tree_folder, unlink_entry};
use crate::held_folder::FolderRemoval;
use crate::{DirectoryIdentity, FileFacts, file_facts_of};

// A stream and its directory cost two descriptors. Keep the common shallow
// walk open and reserve the remaining slots for ambiguous generations.
const RECENT_PARENTS: usize = 8;
const MAX_PARENTS: usize = 32;

struct Parent<I> {
    child: OsString,
    directory: Selection,
    entries: Option<I>,
    remaining: Option<usize>,
}

enum Selection {
    Held(File, FileFacts),
    Suspended(DirectoryIdentity, FileFacts),
}

/// Remove descendants through their original parents. Fail on a changed
/// selection, an unreadable child or a refusal to remove an entry.
pub(super) fn empty_tree(root: &File, removal: FolderRemoval<'_>) -> io::Result<()> {
    let mut folder = root.try_clone()?;
    let mut entries = entry_names(folder.try_clone()?)?;
    let mut remaining: Option<usize> = None;
    let mut parents = Vec::<Parent<_>>::new();
    let mut held = 0;
    loop {
        let Some(name) = entries.next().transpose()? else {
            if remaining.is_some_and(|count| count != 0) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let Some(parent) = parents.pop() else {
                return Ok(());
            };
            let original = parent.directory.resume(&mut parents, &mut held)?;
            unlink_entry(&original, &parent.child, &folder, UnlinkatFlags::RemoveDir)?;
            folder = original;
            // The reopened descriptor has its own position. Everything we
            // already visited is gone, including the child just unlinked.
            entries = match parent.entries {
                Some(stream) => stream,
                None => entry_names(folder.try_clone()?)?,
            };
            remaining = parent.remaining;
            continue;
        };
        if let Some(count) = &mut remaining {
            *count = count.checked_sub(1).ok_or(io::ErrorKind::InvalidData)?;
        }
        permit(&folder, &name, removal, parents.is_empty())?;
        let stat = fstatat(&folder, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            unlinkat(&folder, name.as_os_str(), UnlinkatFlags::NoRemoveDir)?;
            continue;
        }

        let facts = file_facts_of(&folder)?;
        if let Some(index) = parents.len().checked_sub(RECENT_PARENTS)
            && index != 0
            && parents[index].suspend()?
        {
            held -= 1;
        }
        if held == MAX_PARENTS {
            return Err(io::Error::other(
                "removal cannot safely release another open directory",
            ));
        }
        let child = open_tree_folder(&folder, Path::new(&name))?;
        let opened = fstat(&child)?;
        if opened.st_dev != stat.st_dev || opened.st_ino != stat.st_ino {
            return Err(io::ErrorKind::InvalidData.into());
        }
        parents.push(Parent {
            child: name,
            directory: Selection::Held(folder, facts),
            entries: Some(entries),
            remaining: remaining.take(),
        });
        held += 1;
        folder = child;
        entries = entry_names(folder.try_clone()?)?;
    }
}

impl<I: Iterator<Item = io::Result<OsString>>> Parent<I> {
    fn suspend(&mut self) -> io::Result<bool> {
        let (Selection::Held(folder, facts), Some(entries)) = (&self.directory, &mut self.entries)
        else {
            return Ok(false);
        };
        let id = DirectoryIdentity::from_open_directory(folder)?;
        if id.is_ambiguous() {
            // An inode alone can be reused before we get back here.
            return Ok(false);
        }
        // Count the unread tail only once. Every subsequent listing must
        // spend that same allowance, even on disks with coarse timestamps.
        if self.remaining.is_none() {
            let mut count = 0_usize;
            for entry in entries {
                entry?;
                verify_contents(folder, *facts)?;
                count = count.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
            }
            self.remaining = Some(count);
        }
        verify_contents(folder, *facts)?;
        self.directory = Selection::Suspended(id, *facts);
        self.entries = None;
        Ok(true)
    }
}

impl Selection {
    fn resume<I>(self, parents: &mut [Parent<I>], held: &mut usize) -> io::Result<File> {
        let (identity, facts) = match self {
            Self::Held(folder, previous) => {
                verify_contents(&folder, previous)?;
                *held -= 1;
                return Ok(folder);
            }
            Self::Suspended(identity, facts) => (identity, facts),
        };

        // Start at the closest retained directory. Reopen one name at a
        // time, including on paths longer than the system's path limit.
        let start = parents
            .iter()
            .rposition(|parent| matches!(parent.directory, Self::Held(..)))
            .expect("the root stays open");
        let (first, rest) = parents[start..]
            .split_first_mut()
            .expect("a retained parent");
        let Self::Held(root, previous) = &first.directory else {
            unreachable!("the selected parent is held");
        };
        verify_contents(root, *previous)?;
        let mut folder = open_tree_folder(root, Path::new(&first.child))?;
        let middle = rest.len() / 2;
        for (index, parent) in rest.iter_mut().enumerate() {
            let Self::Suspended(id, previous) = &parent.directory else {
                unreachable!("we started from the closest held parent");
            };
            verify_reopened(&folder, *id, *previous)?;
            let child = open_tree_folder(&folder, Path::new(&parent.child))?;
            // Keep a midpoint when there is room. The next ascent then
            // avoids retracing the entire path for every single level.
            if index == middle && *held + RECENT_PARENTS < MAX_PARENTS {
                parent.directory = Self::Held(folder, *previous);
                *held += 1;
            }
            folder = child;
        }
        verify_reopened(&folder, identity, facts)?;
        Ok(folder)
    }
}

fn verify_reopened(folder: &File, identity: DirectoryIdentity, facts: FileFacts) -> io::Result<()> {
    if DirectoryIdentity::from_open_directory(folder)? != identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    verify_contents(folder, facts)
}

fn verify_contents(folder: &File, facts: FileFacts) -> io::Result<()> {
    // Emptying the child does not change this parent's entries. Reject
    // changes before starting a new listing or removing the held child.
    if file_facts_of(folder)? != facts {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn permit(folder: &File, name: &OsStr, removal: FolderRemoval<'_>, root: bool) -> io::Result<()> {
    match removal {
        FolderRemoval::EmptyOnly => return Err(io::ErrorKind::DirectoryNotEmpty.into()),
        FolderRemoval::Tree(Some(reserved)) if root => {
            // Also ask the file system about aliases, including on case-folding volumes.
            if name.eq_ignore_ascii_case(reserved) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            match fstatat(folder, reserved, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Err(Errno::ENOENT) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            }
        }
        FolderRemoval::Tree(_) => {}
        FolderRemoval::CopyStage => {
            // Only change a directory we opened beneath the claimed
            // unpublished stage. A file may have outside hard links.
            let mut mode = folder.metadata()?.permissions();
            if mode.mode() & 0o300 != 0o300 {
                mode.set_mode(mode.mode() | 0o300);
                folder.set_permissions(mode)?;
            }
        }
    }
    Ok(())
}
