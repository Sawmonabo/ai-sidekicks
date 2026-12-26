//! The volume holding a path: the folder it is mounted at and the id that tells it from another
//! volume across mounts and restarts, each system's module reading both; and this user's own
//! folder on a volume, for what must sit on the same volume as a file but outside its checkout.

use std::fmt;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::run_folder::RUN_FOLDER_NAME;

/// These platforms do not create per-command mount namespaces.
#[cfg(not(target_os = "linux"))]
pub fn find_process_mount<'a>(
    _paths: impl Iterator<Item = &'a Path>,
) -> io::Result<Option<crate::PinnedProcess>> {
    Ok(None)
}

/// Whether `path` is `root` or below it, including another mount of the
/// same folder. Both paths must have been resolved through links first.
/// Allows missing descendants. Fails on an unreadable or incomplete mount
/// table. Blocks on disk.
pub fn contains_location(root: &Path, path: &Path) -> io::Result<bool> {
    if !root.is_absolute() || !path.is_absolute() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let rules = crate::PathRules::NATIVE;
    if rules
        .comparable_components(path)
        .starts_with(&rules.comparable_components(root))
    {
        return Ok(true);
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::mount_info::contains_alias(root, path)
    }
    #[cfg(not(target_os = "linux"))]
    Ok(false)
}

/// Refuses a mount at or below a real folder before moving or removing its contents.
/// Windows volume mount points are junctions, which the tree remover never follows.
pub fn check_no_nested_mounts(folder: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    check_mount_path(folder, folder)?;
    #[cfg(target_os = "macos")]
    for entry in walkdir::WalkDir::new(folder).follow_root_links(false) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            check_mount_path(entry.path(), entry.path())?;
        }
    }
    #[cfg(target_os = "windows")]
    let _ = folder;
    Ok(())
}

/// Refuses a mount from `root` through `folder`, both real existing folders. Use before
/// editing direct entries in a private folder whose links and junctions were already checked.
/// Linux also checks mounts on files beneath the folder, including same-volume bind mounts.
pub fn check_mount_path(root: &Path, folder: &Path) -> io::Result<()> {
    if !folder.starts_with(root) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(target_os = "linux")]
    {
        use crate::linux::mount_info::{checked_mount_table, mount_entries};

        let table = checked_mount_table()?;
        if mount_entries(&table).any(|entry| {
            entry.mount_point.starts_with(folder)
                || entry.mount_point.starts_with(root) && folder.starts_with(&entry.mount_point)
        }) {
            return Err(io::Error::other("the folder contains a mount point"));
        }
    }
    #[cfg(target_os = "macos")]
    if crate::macos::volume::read_mount_point(folder)?.starts_with(root) {
        return Err(io::Error::other("the folder contains a mount point"));
    }
    Ok(())
}

/// The volume holding a path, as [`read_volume`](crate::read_volume) reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// The folder the volume is mounted at, in [`real_path`](crate::real_path)'s form.
    pub top: PathBuf,
    /// What tells this volume from another across mounts and restarts.
    pub id: VolumeId,
}

/// What tells one volume from another across mounts and restarts, as text a stored row keeps: on
/// macOS the volume's UUID, uppercase and hyphenated; on Linux the mount's source, root and file
/// system type, plus the instance id for tmpfs; on Windows the volume GUID path
/// (`\\?\Volume{…}\`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct VolumeId(String);

/// Text that is no [`VolumeId`]: an empty one.
#[derive(Debug, thiserror::Error)]
#[error("a volume id is never empty")]
pub struct NotAVolumeId;

/// What tells the disk holding a path from another, as [`read_volume_identity`] reads it: its
/// volume's id, or, for a network share, which has none, the share's root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VolumeIdentity {
    /// A volume with an id.
    Volume(VolumeId),
    /// A network share on macOS or Windows, by its root in [`real_path`](crate::real_path)'s form:
    /// its mount point on macOS, `\\server\share\` or a mapped drive's root on Windows.
    Share(PathBuf),
}

/// What tells the disk holding `path`, a real path as [`real_path`](crate::real_path) gives it,
/// from another: its volume's id as [`read_volume`](crate::read_volume) reads it, or the share's
/// root where the volume is a network share with no id on macOS or Windows. Two paths read the
/// same identity when they sit on one volume or one share. Fails as
/// `read_volume` does, but never with `Unsupported` for a share.
pub fn read_volume_identity(path: &Path) -> io::Result<VolumeIdentity> {
    match crate::read_volume(path) {
        Ok(volume) => Ok(VolumeIdentity::Volume(volume.id)),
        #[cfg(target_os = "macos")]
        Err(error) if error.kind() == ErrorKind::Unsupported => {
            crate::macos::volume::read_mount_point(path).map(VolumeIdentity::Share)
        }
        #[cfg(target_os = "windows")]
        Err(error) if error.kind() == ErrorKind::Unsupported => {
            crate::windows::volume::read_share_root(path).map(VolumeIdentity::Share)
        }
        Err(error) => Err(error),
    }
}

/// This user's own folder on `volume`, made or found, owner-only and hidden: `.ai-sidekicks-<user>`
/// in the volume's top where the user may make it there, else in the highest folder above
/// `checkout` that the user owns on the volume, below its top. `volume` was read from a file's real
/// path and `checkout` is the checkout's real path. Answers `None` where the volume holds no such
/// place, as when the checkout is the volume's top; fails with any error but a place that refuses
/// the make or holds a link, a file or another user's folder at the name.
pub fn create_volume_folder(volume: &Volume, checkout: &Path) -> io::Result<Option<PathBuf>> {
    choose_volume_folder(
        &volume.top,
        checkout,
        |folder| match crate::read_volume(folder) {
            Ok(read) => Ok(read.id == volume.id),
            Err(error) if error.kind() == ErrorKind::Unsupported => Ok(false),
            Err(error) => Err(error),
        },
        crate::is_owned_by_user,
        crate::create_user_folder_in,
    )
}

/// The name of this user's own folder on a volume, `.ai-sidekicks-<user>`, where `user` is the user
/// as the system writes it: the numeric id on macOS and Linux, the SID text on Windows.
pub fn volume_user_folder_name() -> io::Result<String> {
    #[cfg(unix)]
    let user = nix::unistd::getuid();
    #[cfg(windows)]
    let user = crate::windows::process_user::read_user_sid_text()?;
    Ok(user_folder_name(user))
}

/// Recognize a volume folder recorded under a different login without touching its disk.
/// This shape alone never establishes ownership.
pub fn is_volume_user_folder_name(name: &str) -> bool {
    let Some(user) = name.strip_prefix(user_folder_name("").as_str()) else {
        return false;
    };
    #[cfg(unix)]
    {
        user.parse::<u32>().is_ok_and(|id| id.to_string() == user)
    }
    #[cfg(windows)]
    {
        user.strip_prefix("S-1-").is_some_and(|sid| {
            sid.contains('-') && sid.split('-').all(|part| part.parse::<u32>().is_ok())
        })
    }
}

/// The name used when creating a volume folder for the given system user.
pub(crate) fn user_folder_name(user: impl fmt::Display) -> String {
    format!(".{RUN_FOLDER_NAME}-{user}")
}

impl VolumeId {
    /// The id a system's volume read wrote as `text`, never empty.
    pub(crate) fn new(text: String) -> Self {
        Self(text)
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for VolumeId {
    type Err = NotAVolumeId;

    /// Reads an id back from its text; refuses empty text.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() {
            return Err(NotAVolumeId);
        }
        Ok(Self(text.to_owned()))
    }
}

// The folder `create_volume_folder` answers for the volume's top `top` and the checkout, given its
// three reads: whether a folder outside the top's path is on the volume, whether the user owns a
// folder, and the make of the user's folder in a place, `None` where the place refuses it.
fn choose_volume_folder(
    top: &Path,
    checkout: &Path,
    mut is_on_volume: impl FnMut(&Path) -> io::Result<bool>,
    mut is_owned: impl FnMut(&Path) -> io::Result<bool>,
    mut create_in: impl FnMut(&Path) -> io::Result<Option<PathBuf>>,
) -> io::Result<Option<PathBuf>> {
    // A top at or inside the checkout leaves no place on the volume outside it.
    if top.starts_with(checkout) {
        return Ok(None);
    }
    if let Some(folder) = create_in(top)? {
        return Ok(Some(folder));
    }
    let mut highest_owned = None;
    for folder in checkout.ancestors().skip(1) {
        if folder == top {
            break;
        }
        // A folder under the top by its path is on the volume, since a deeper mount would be the
        // top itself; any other, as a firmlink shows one, is read.
        if !folder.starts_with(top) && !is_on_volume(folder)? {
            break;
        }
        if is_owned(folder)? {
            highest_owned = Some(folder);
        }
    }
    match highest_owned {
        Some(folder) => create_in(folder),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};
    use std::path::{Path, PathBuf};

    use rstest::rstest;

    use super::choose_volume_folder;

    // What the walk's three reads answer: the folders outside the top's path read as on the
    // volume, the folders the user owns, the places whose make is refused, and the one whose make
    // fails.
    struct Reads {
        top: &'static str,
        checkout: &'static str,
        on_volume: &'static [&'static str],
        owned: &'static [&'static str],
        refused: &'static [&'static str],
        failing: Option<&'static str>,
    }

    // The folders each read was asked about, in order.
    struct Calls {
        made: &'static [&'static str],
        volume_reads: &'static [&'static str],
        ownership_reads: &'static [&'static str],
    }

    fn paths(listed: &[&str]) -> Vec<PathBuf> {
        listed.iter().map(PathBuf::from).collect()
    }

    // Fails when the guard on a top at or inside the checkout goes, the lowest owned folder is
    // taken, the walk goes past a folder off the volume, the top or the checkout is taken as the
    // owned folder, a make's error is answered as no place, or every folder's volume is read.
    #[rstest]
    #[case::checkout_is_the_top(
        Reads {
            top: "/v",
            checkout: "/v",
            on_volume: &[],
            owned: &["/"],
            refused: &[],
            failing: None,
        },
        Ok(None),
        Calls { made: &[], volume_reads: &[], ownership_reads: &[] }
    )]
    #[case::top_inside_the_checkout(
        Reads {
            top: "/w/proj/mnt", checkout: "/w/proj", on_volume: &[], owned: &["/w"], refused: &[],
            failing: None,
        },
        Ok(None),
        Calls { made: &[], volume_reads: &[], ownership_reads: &[] }
    )]
    #[case::top_makes(
        Reads {
            top: "/v", checkout: "/v/a/proj", on_volume: &[], owned: &["/v/a"], refused: &[],
            failing: None,
        },
        Ok(Some("/v")),
        Calls { made: &["/v"], volume_reads: &[], ownership_reads: &[] }
    )]
    #[case::highest_owned_below_the_top(
        Reads {
            top: "/v",
            checkout: "/v/a/b/c/proj",
            on_volume: &[],
            owned: &["/v", "/v/a", "/v/a/b", "/v/a/b/c/proj"],
            refused: &["/v"],
            failing: None,
        },
        Ok(Some("/v/a")),
        Calls {
            made: &["/v", "/v/a"],
            volume_reads: &[],
            ownership_reads: &["/v/a/b/c", "/v/a/b", "/v/a"],
        }
    )]
    #[case::firmlinked_folders(
        Reads {
            top: "/System/Volumes/Data",
            checkout: "/Users/u/proj",
            on_volume: &["/Users/u", "/Users"],
            owned: &["/Users/u", "/"],
            refused: &["/System/Volumes/Data"],
            failing: None,
        },
        Ok(Some("/Users/u")),
        Calls {
            made: &["/System/Volumes/Data", "/Users/u"],
            volume_reads: &["/Users/u", "/Users", "/"],
            ownership_reads: &["/Users/u", "/Users"],
        }
    )]
    #[case::no_owned_folder(
        Reads {
            top: "/v", checkout: "/v/a/proj", on_volume: &[], owned: &[], refused: &["/v"],
            failing: None,
        },
        Ok(None),
        Calls { made: &["/v"], volume_reads: &[], ownership_reads: &["/v/a"] }
    )]
    #[case::make_error(
        Reads {
            top: "/v", checkout: "/v/a/proj", on_volume: &[], owned: &["/v/a"], refused: &[],
            failing: Some("/v"),
        },
        Err(ErrorKind::StorageFull),
        Calls { made: &["/v"], volume_reads: &[], ownership_reads: &[] }
    )]
    fn the_folder_is_in_the_top_else_the_highest_owned_folder_on_the_volume(
        #[case] reads: Reads,
        #[case] expected: Result<Option<&str>, ErrorKind>,
        #[case] calls: Calls,
    ) {
        let is_listed =
            |listed: &[&str], folder: &Path| listed.iter().any(|entry| folder == Path::new(entry));
        let (mut made, mut volume_reads, mut ownership_reads) =
            (Vec::new(), Vec::new(), Vec::new());

        let chosen = choose_volume_folder(
            Path::new(reads.top),
            Path::new(reads.checkout),
            |folder| {
                volume_reads.push(folder.to_path_buf());
                Ok(is_listed(reads.on_volume, folder))
            },
            |folder| {
                ownership_reads.push(folder.to_path_buf());
                Ok(is_listed(reads.owned, folder))
            },
            |place| {
                made.push(place.to_path_buf());
                if reads
                    .failing
                    .is_some_and(|failing| place == Path::new(failing))
                {
                    Err(io::Error::from(ErrorKind::StorageFull))
                } else if is_listed(reads.refused, place) {
                    Ok(None)
                } else {
                    Ok(Some(place.to_path_buf()))
                }
            },
        );

        assert_eq!(
            chosen.map_err(|error| error.kind()),
            expected.map(|place| place.map(PathBuf::from))
        );
        assert_eq!(made, paths(calls.made));
        assert_eq!(volume_reads, paths(calls.volume_reads));
        assert_eq!(ownership_reads, paths(calls.ownership_reads));
    }
}
