//! Linux mount namespaces, read from `/proc/<pid>/mountinfo`. Each line describes
//! one mount, `<id> <parent> <device> <root> <mount point> <options> [<optional fields>] - <type>
//! <source> <options>`, a space, tab, newline or backslash in a path written as an octal escape.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, AsRawFd as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::linux::{is_gone, read_process_file, unescape_mount_point};
use crate::list_user_process_ids;

/// The mount table of this process's mount namespace, one mount per line with its root.
pub(crate) const MOUNT_INFO_PATH: &str = "/proc/self/mountinfo";

/// The mount containing this open entry. Keep the handle through comparison
/// with the live table so an unmounted entry's ID cannot be reused.
pub(crate) fn descriptor_mount_id(opened: impl AsFd) -> io::Result<String> {
    let descriptor = opened.as_fd();
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", descriptor.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// One mount of the table: where it sits, the folder of its file system it shows there, and what
/// it mounts, the last three as the table writes them, so text built from them holds no space.
pub(crate) struct MountEntry<'a> {
    /// The mount's id in the table.
    pub(crate) id: &'a str,
    /// The id of the mount it sits on, which is not in the table for the namespace's root.
    pub(crate) parent_id: &'a str,
    /// The file system's device numbers, unchanged by a bind mount.
    pub(crate) device: &'a str,
    /// The folder the mount sits at, decoded.
    pub(crate) mount_point: PathBuf,
    /// The folder of its file system the mount shows at its mount point, decoded.
    pub(crate) root: PathBuf,
    /// That root as the table writes it, still escaped.
    pub(crate) written_root: &'a str,
    /// The file system's type (`ext4`, `cgroup2`), as written.
    pub(crate) file_system_type: &'a str,
    /// What is mounted, a device or a name the file system takes, as written.
    pub(crate) source: &'a str,
    // A Plan 9 mount identifies a Windows drive through its superblock options.
    options: &'a str,
}

/// Pins a process with a mount on or inside one of these paths. This includes
/// commands that outlived their parent and sandboxes started outside the service. An unreadable
/// table or entry fails the check, so the caller can keep the paths for a later sweep.
pub fn find_process_mount<'a>(
    paths: impl Iterator<Item = &'a Path>,
) -> io::Result<Option<crate::PinnedProcess>> {
    let paths: HashSet<_> = paths.collect();
    let mut seen = HashSet::new();
    for process_id in list_user_process_ids()? {
        let namespace = match std::fs::metadata(format!("/proc/{process_id}/ns/mnt")) {
            Ok(metadata) => Some(metadata.ino()),
            Err(error) if is_gone(&error) => continue,
            // Some processes hide their namespace id but still publish their mount table.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
            Err(error) => return Err(error),
        };
        if namespace.is_some_and(|id| seen.contains(&id)) {
            continue;
        }
        let Some(bytes) = read_process_file(process_id, "mountinfo")? else {
            continue;
        };
        let table = std::str::from_utf8(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        for line in table.lines() {
            let mount = read_entry(line)
                .ok_or_else(|| io::Error::other("a process mount entry could not be read"))?;
            if [&mount.mount_point, &mount.root]
                .iter()
                .any(|path| path.ancestors().any(|parent| paths.contains(parent)))
            {
                let pinned = crate::pin_running_process(process_id)?.ok_or_else(|| {
                    io::Error::other("the sandbox mount owner changed during inspection")
                })?;
                return Ok(Some(pinned));
            }
        }
        if !table.is_empty()
            && let Some(id) = namespace
        {
            seen.insert(id);
        }
    }
    Ok(None)
}

/// Reads all mount rows for a decision that must not miss an alias. Fails
/// on a malformed row, unlike a best-effort volume lookup.
pub(crate) fn checked_mount_table() -> io::Result<String> {
    let table = std::fs::read_to_string(MOUNT_INFO_PATH)?;
    if table.is_empty() || table.lines().any(|line| read_entry(line).is_none()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(table)
}

/// Whether an alternate mount puts `path` inside `root`, including a
/// separately mounted subtree such as the Windows service's WSL data.
/// Fails when either selection cannot be identified.
pub(crate) fn contains_alias(root: &Path, path: &Path) -> io::Result<bool> {
    let table = checked_mount_table()?;
    let selected = mount_holding(&table, path).ok_or(io::ErrorKind::InvalidData)?;
    let owner = mount_holding(&table, root).ok_or(io::ErrorKind::InvalidData)?;
    if owner.contains(root, &selected, path)? {
        return Ok(true);
    }
    for nested in mount_entries(&table).filter(|mount| mount.mount_point.starts_with(root)) {
        if nested.contains(&nested.mount_point, &selected, path)?
            && mount_holding(&table, &nested.mount_point).is_some_and(|live| live.id == nested.id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

impl MountEntry<'_> {
    fn contains(&self, root: &Path, selected: &Self, path: &Path) -> io::Result<bool> {
        let root = self.root.join(
            root.strip_prefix(&self.mount_point)
                .map_err(io::Error::other)?,
        );
        let under = path
            .strip_prefix(&selected.mount_point)
            .map_err(io::Error::other)?;
        let path = selected.root.join(under);
        if self.device == selected.device && path.starts_with(&root) {
            return Ok(true);
        }
        // Two DrvFs mounts of the same drive need not share a Linux device
        // number. Compare the Windows locations including the mount roots.
        let Some(root) = self.windows_location(&root)? else {
            return Ok(false);
        };
        let Some(path) = selected.windows_location(&path)? else {
            return Ok(false);
        };
        let rules = crate::PathRules::Windows;
        Ok(rules
            .comparable_components(&path)
            .starts_with(&rules.comparable_components(&root)))
    }

    fn windows_location(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        if !super::is_drive_mount(self.file_system_type.as_bytes(), self.options.as_bytes()) {
            return Ok(None);
        }
        let source = if self.file_system_type == "virtiofs" {
            // WSL names a whole drive `drvfsC` here, while the private
            // DrvFs mount uses a Windows path. Native shares use arbitrary tags.
            let Some(drive) = self.source.strip_prefix("drvfs") else {
                return Ok(None);
            };
            if !matches!(drive.as_bytes(), [letter] if letter.is_ascii_alphabetic())
                || !super::is_wsl_kernel(&std::fs::read(super::KERNEL_RELEASE_PATH)?)
            {
                return Ok(None);
            }
            PathBuf::from(format!("{drive}:/"))
        } else {
            let source = decode(self.source);
            let source = source.to_str().ok_or(io::ErrorKind::InvalidData)?;
            PathBuf::from(source.replace('\\', "/"))
        };
        let relative = path.strip_prefix("/").map_err(io::Error::other)?;
        Ok(Some(source.join(relative)))
    }
}

/// Each mount the table text `mount_info` lists, in its order; a line without the ` - ` separator
/// or with too few fields is skipped.
pub(crate) fn mount_entries(mount_info: &str) -> impl Iterator<Item = MountEntry<'_>> {
    mount_info.lines().filter_map(read_entry)
}

/// The Windows roots visible to this distribution, including bind-mounted subtrees.
/// Keep overlaid mount points under them so an unrelated Linux file remains local.
pub(crate) fn drive_locations() -> io::Result<Vec<(PathBuf, Option<PathBuf>)>> {
    let table = checked_mount_table()?;
    let mut drives = Vec::new();
    for entry in mount_entries(&table) {
        if let Some(root) = entry.windows_location(&entry.root)?
            && mount_holding(&table, &entry.mount_point).is_some_and(|top| top.id == entry.id)
        {
            drives.push((entry.mount_point, Some(root)));
        }
    }
    let mut covered = Vec::new();
    for entry in mount_entries(&table) {
        if drives
            .iter()
            .any(|(point, _)| entry.mount_point.starts_with(point))
            && entry.windows_location(&entry.root)?.is_none()
            && mount_holding(&table, &entry.mount_point).is_some_and(|top| top.id == entry.id)
        {
            covered.push((entry.mount_point, None));
        }
    }
    drives.extend(covered);
    drives.sort_unstable_by_key(|(point, _)| std::cmp::Reverse(point.components().count()));
    Ok(drives)
}

/// The mount in `mount_info` a lookup of `path` ends in, mount points compared by components:
/// walking down from the namespace's root, each step takes the mount sitting on the one before
/// whose mount point holds the path and comes first along it, so a mount over an ancestor folder
/// hides one mounted deeper before it, and a mount stacked on a point hides the one beneath.
/// `None` when no mount holds it.
pub(crate) fn mount_holding<'a>(mount_info: &'a str, path: &Path) -> Option<MountEntry<'a>> {
    let mut entries: Vec<MountEntry<'a>> = mount_entries(mount_info)
        .filter(|entry| path.starts_with(&entry.mount_point))
        .collect();
    let ids: Vec<&str> = mount_entries(mount_info).map(|entry| entry.id).collect();
    let mut holding: Option<MountEntry<'a>> = None;
    loop {
        let parent_id = holding.as_ref().map(|entry| entry.id);
        let next = entries
            .iter()
            .enumerate()
            // The first step takes the shallowest of the mounts whose parent the table does not
            // list as the namespace's root.
            .filter(|(_, entry)| match parent_id {
                Some(parent_id) => entry.parent_id == parent_id,
                None => !ids.contains(&entry.parent_id),
            })
            .min_by_key(|(_, entry)| entry.mount_point.components().count())
            .map(|(index, _)| index);
        match next {
            Some(index) => holding = Some(entries.swap_remove(index)),
            None => return holding,
        }
    }
}

// One line's mount: before the separator the first field is its id, the second its parent's, the
// fourth the root and the fifth the mount point, ahead of any optional field; after it, the type
// and then the source.
fn read_entry(line: &str) -> Option<MountEntry<'_>> {
    let (mount_fields, file_system_fields) = line.split_once(" - ")?;
    let mut mount_fields = mount_fields.split(' ');
    let id = mount_fields.next()?;
    let parent_id = mount_fields.next()?;
    let device = mount_fields.next()?;
    let written_root = mount_fields.next()?;
    let written_mount_point = mount_fields.next()?;
    let mut file_system_fields = file_system_fields.split(' ');
    let file_system_type = file_system_fields.next()?;
    let source = file_system_fields.next()?;
    let options = file_system_fields.next()?;
    Some(MountEntry {
        id,
        parent_id,
        device,
        mount_point: decode(written_mount_point),
        root: decode(written_root),
        written_root,
        file_system_type,
        source,
        options,
    })
}

fn decode(written: &str) -> PathBuf {
    PathBuf::from(OsString::from_vec(unescape_mount_point(written.as_bytes())))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rstest::rstest;

    use super::mount_holding;

    const ROOT_LINE: &str = "21 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n";

    // Fails when a mount point is matched as a string prefix, the mount beneath a stacked one is
    // kept, a mount hidden under a later mount over an ancestor folder is taken for being deeper, a
    // field is read from the wrong place, a mount point is left escaped, or the root, type or
    // source is decoded, so an id built from them could hold a space.
    #[rstest]
    #[case::later_stacked_line(
        "30 21 0:40 / /mnt/s rw - tmpfs first rw\n31 30 0:41 / /mnt/s rw - tmpfs second rw",
        "/mnt/s/f",
        ("/mnt/s", "/", "tmpfs", "second")
    )]
    #[case::over_mount_on_an_ancestor(
        "30 21 8:2 / /mnt/data rw - xfs /dev/sdb1 rw\n31 21 0:40 / /mnt rw - tmpfs over rw",
        "/mnt/data/f",
        ("/mnt", "/", "tmpfs", "over")
    )]
    #[case::escaped_mount_point(
        "30 21 8:3 / /mnt/my\\040disk rw - ext4 /dev/sdc1 rw",
        "/mnt/my disk/f",
        ("/mnt/my disk", "/", "ext4", "/dev/sdc1")
    )]
    #[case::sibling_name_prefix(
        "30 21 8:2 / /mnt/a rw - xfs /dev/sdb1 rw",
        "/mnt/ab/f",
        ("/", "/", "ext4", "/dev/sda1")
    )]
    fn the_mount_a_path_reaches_is_found_with_its_id_parts_as_written(
        #[case] mounts: &str,
        #[case] path: &str,
        #[case] expected: (&str, &str, &str, &str),
    ) {
        let mount_info = format!("{ROOT_LINE}{mounts}\n");

        let entry = mount_holding(&mount_info, Path::new(path)).expect("a mount holds the path");

        assert_eq!(
            (
                entry.mount_point.as_path(),
                entry.written_root,
                entry.file_system_type,
                entry.source
            ),
            (Path::new(expected.0), expected.1, expected.2, expected.3)
        );
    }
}
