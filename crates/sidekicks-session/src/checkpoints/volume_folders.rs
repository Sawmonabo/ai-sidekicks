//! A session's own folders on other volumes, as files: whether a folder's volume is mounted, the
//! removal of a purged session's folder with its user folder once that is empty, and the place in
//! the data folder that holds the clones a backup's restore brings back from other volumes. Every
//! call blocks on the file system, so the caller runs it off the async workers.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_platforms::{
    HeldFolder, VolumeId, check_mount_path, entry_identity, is_owned_by_user, read_volume,
    real_path, volume_user_folder_name,
};
use sidekicks_std::missing_entry::{MissingEntry as _, is_gone};

use crate::checkpoints::store::shadows::VolumeFolder;

/// The data folder's folder that holds, per session, the clones a restore brought back from other
/// volumes.
pub const RESTORED_CLONES_SEGMENT: &str = "restored-clones";

/// Whether a session's folder on another volume can be reached.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeFolderState {
    /// The folder's volume is mounted.
    Mounted {
        /// Whether the folder itself is there.
        is_present: bool,
    },
    /// The folder's volume is not mounted, or has no id to tell it by.
    Absent,
}

/// What [`remove_volume_folder`] did.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeFolderRemoval {
    /// The folder is gone, and its user folder with it once nothing else was in it.
    Removed,
    /// The folder's volume is absent, so nothing was removed.
    VolumeAbsent,
}

/// Reads whether `folder`'s volume is mounted, from the volume of the folder's nearest existing
/// path, the folder itself first: a path whose volume is the recorded one is mounted; another
/// volume, a volume with no id, or no existing path at all is absent. Blocks on the file system.
/// Fails with a path's read error other than its being gone, and with the volume read's error
/// other than `Unsupported`.
pub fn read_volume_folder_state(folder: &VolumeFolder) -> io::Result<VolumeFolderState> {
    let (state, _held) = checked_folder(folder)?;
    Ok(state)
}

/// Removes the session's clones on a mounted volume, then both folders if empty.
/// Rejects paths outside the current user's volume folder and leaves unknown entries intact.
pub fn remove_volume_folder(folder: &VolumeFolder) -> io::Result<VolumeFolderRemoval> {
    if volume_session(Path::new(folder.folder.as_str()))? != folder.session_id {
        return Err(ErrorKind::InvalidData.into());
    }
    remove_folder(&mut NativeVolumeFolderFiles, folder)
}

/// Read the session named by a volume path using the owning system's user and path rules.
pub(super) fn volume_session(path: &Path) -> io::Result<SessionId> {
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid session folder on a volume");
    let user_folder = path.parent().ok_or_else(invalid)?;
    if !path.is_absolute()
        || user_folder.file_name().and_then(|name| name.to_str())
            != Some(volume_user_folder_name()?.as_str())
    {
        return Err(invalid());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    SessionId::new(name).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

/// Hold a registered session directory through listing or removal. Missing on
/// its own disk is final. An unavailable disk needs a later cleanup attempt.
pub(super) fn hold_registered_folder(
    session: SessionId,
    row: &VolumeFolder,
) -> io::Result<Option<HeldFolder>> {
    if row.session_id != session {
        return Err(ErrorKind::InvalidData.into());
    }
    match checked_folder(row)? {
        (VolumeFolderState::Mounted { .. }, held) => Ok(held),
        (VolumeFolderState::Absent, _) => Err(io::Error::new(
            ErrorKind::NotConnected,
            "the clone volume is unavailable",
        )),
    }
}

/// Prefer the clone on its registered disk. An absent registration, unavailable
/// volume or missing folder allows the caller to try a restored backup instead.
pub(super) fn open_registered_clone(
    session: SessionId,
    volumes: &[VolumeFolder],
    volume: &VolumeId,
    path: &Path,
    name: &Path,
) -> io::Result<Option<fs::File>> {
    let Some(row) = volumes
        .iter()
        .find(|row| &row.volume_id == volume && Path::new(row.folder.as_str()).join(name) == path)
    else {
        return Ok(None);
    };
    let held = match hold_registered_folder(session, row) {
        Ok(Some(held)) => held,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::NotConnected => return Ok(None),
        Err(error) => return Err(error),
    };
    let (file, _) = held
        .open_isolated_file(Path::new(row.folder.as_str()), name)?
        .ok_or(ErrorKind::NotFound)?;
    Ok(Some(file))
}

fn checked_folder(row: &VolumeFolder) -> io::Result<(VolumeFolderState, Option<HeldFolder>)> {
    let path = Path::new(row.folder.as_str());
    if volume_session(path)? != row.session_id {
        return Err(ErrorKind::InvalidData.into());
    }
    let state = read_state(&mut NativeVolumeFolderFiles, row)?;
    let held = if state == (VolumeFolderState::Mounted { is_present: true }) {
        Some(hold_clone_folder(path, &row.volume_id)?)
    } else {
        None
    };
    Ok((state, held))
}

fn hold_clone_folder(path: &Path, volume: &VolumeId) -> io::Result<HeldFolder> {
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    let held = HeldFolder::open(path)?;
    if real_path(path)? != path
        || read_volume(path)?.id != *volume
        || !is_owned_by_user(parent)?
        || !is_owned_by_user(path)?
    {
        return Err(io::Error::other(
            "the session's folder on a volume changed owners or paths",
        ));
    }
    check_mount_path(parent, path)?;
    held.require_named_entry(path)?;
    Ok(held)
}

/// Remove one isolated copy or clone in the selected directory while it still qualifies.
pub(super) fn remove_kept_file(
    held: &HeldFolder,
    path: &Path,
    name: &Path,
    check: impl FnOnce(&fs::File) -> io::Result<bool>,
) -> io::Result<()> {
    let (file, _) = held
        .open_isolated_file(path, name)?
        .ok_or(ErrorKind::NotFound)?;
    if held.remove_regular_file_while(path, name, &file, || check(&file))? {
        Ok(())
    } else {
        Err(io::Error::other(
            "the selected copy or clone changed before removal",
        ))
    }
}

/// `<data folder>/restored-clones/<session id>`: where a backup's restore puts, as plain copies,
/// the clones `session_id` kept on other volumes. The backup mirrors this folder, the undo reads a
/// shadow's restored copy here when its volume is absent, and the purge removes it.
pub fn restored_clones_folder(data_folder: &Path, session_id: &SessionId) -> PathBuf {
    data_folder
        .join(RESTORED_CLONES_SEGMENT)
        .join(session_id.text().as_str())
}

/// The folder of [`restored_clones_folder`] that holds the restored copies of the clones
/// `session_id` kept on volume `volume_id`, named by the SHA-256 of the id's text in lowercase hex;
/// each copy is named by its shadow's id. The backup mirrors it, the undo reads a shadow's restored
/// copy here when its volume is absent, and the purge removes it.
pub fn restored_clone_folder(
    data_folder: &Path,
    session_id: &SessionId,
    volume_id: &VolumeId,
) -> PathBuf {
    restored_clones_folder(data_folder, session_id).join(base16ct::lower::encode_string(
        &Sha256::digest(volume_id.to_string().as_bytes()),
    ))
}

/// The file-system calls a volume folder's read and removal make, apart so each can be shown with
/// answers a test chooses.
trait VolumeFolderFiles {
    /// Reads whether something is at `path`, a link not followed.
    fn read_entry(&mut self, path: &Path) -> io::Result<()>;

    /// The id of the volume holding `path`, read from its real path.
    fn read_volume_id(&mut self, path: &Path) -> io::Result<VolumeId>;

    /// Removes the session's clones, then the empty folder.
    fn remove_clones(&mut self, path: &Path, volume: &VolumeId) -> io::Result<()>;

    /// Removes the folder at `path` only when it is empty.
    fn remove_empty_folder(&mut self, path: &Path) -> io::Result<()>;
}

/// The system's own calls.
struct NativeVolumeFolderFiles;

impl VolumeFolderFiles for NativeVolumeFolderFiles {
    fn read_entry(&mut self, path: &Path) -> io::Result<()> {
        fs::symlink_metadata(path).map(drop)
    }

    fn read_volume_id(&mut self, path: &Path) -> io::Result<VolumeId> {
        Ok(read_volume(&real_path(path)?)?.id)
    }

    fn remove_clones(&mut self, path: &Path, volume: &VolumeId) -> io::Result<()> {
        let held = hold_clone_folder(path, volume)?;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_file()
                && name
                    .to_str()
                    .is_some_and(|name| UuidTextForm::new(name).is_ok())
            {
                remove_kept_file(&held, path, Path::new(&name), |_| Ok(true)).none_if_missing()?;
            }
        }
        held.remove_empty(path)
    }

    fn remove_empty_folder(&mut self, path: &Path) -> io::Result<()> {
        if !entry_identity(path)?.is_folder || real_path(path)? != path || !is_owned_by_user(path)?
        {
            return Err(io::Error::other(
                "the user folder on a volume changed owners or paths",
            ));
        }
        fs::remove_dir(path)
    }
}

// `folder`'s state, read through `files`.
fn read_state(
    files: &mut impl VolumeFolderFiles,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderState> {
    let recorded = Path::new(folder.folder.as_str());
    if !recorded.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the clone volume must be read on its own system",
        ));
    }
    let Some(existing) = nearest_existing_path(files, recorded)? else {
        return Ok(VolumeFolderState::Absent);
    };
    match files.read_volume_id(existing) {
        Ok(volume_id) if volume_id == folder.volume_id => Ok(VolumeFolderState::Mounted {
            is_present: existing == recorded,
        }),
        Ok(_) => Ok(VolumeFolderState::Absent),
        Err(error) if error.kind() == ErrorKind::Unsupported => Ok(VolumeFolderState::Absent),
        Err(error) => Err(error),
    }
}

// The first of `path` and its ancestors that exists, `None` when none does.
fn nearest_existing_path<'path>(
    files: &mut impl VolumeFolderFiles,
    path: &'path Path,
) -> io::Result<Option<&'path Path>> {
    for ancestor in path.ancestors() {
        match files.read_entry(ancestor) {
            Ok(()) => return Ok(Some(ancestor)),
            Err(error) if is_gone(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

// Removes `folder` through `files` when its volume is mounted.
fn remove_folder(
    files: &mut impl VolumeFolderFiles,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderRemoval> {
    let is_present = match read_state(files, folder)? {
        VolumeFolderState::Mounted { is_present } => is_present,
        VolumeFolderState::Absent => return Ok(VolumeFolderRemoval::VolumeAbsent),
    };
    let path = Path::new(folder.folder.as_str());
    if is_present {
        files.remove_clones(path, &folder.volume_id)?;
    }
    let user_folder = path
        .parent()
        .expect("a session's folder sits in its user folder");
    // Another session's folder keeps the user folder.
    match files.remove_empty_folder(user_folder) {
        Err(error)
            if !matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(error)
        }
        Ok(()) | Err(_) => Ok(VolumeFolderRemoval::Removed),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, ErrorKind};
    use std::path::{Path, PathBuf};

    use rstest::rstest;
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_platforms::VolumeId;

    use super::{VolumeFolderFiles, VolumeFolderRemoval, remove_folder};
    use crate::checkpoints::store::shadows::VolumeFolder;

    const RECORDED_VOLUME: &str = "recorded-volume";
    const SESSION_FOLDER: &str = "/volume/user/session";
    const USER_FOLDER: &str = "/volume/user";

    // What the fake's volume read answers.
    #[derive(Clone, Copy, Debug)]
    enum VolumeAnswer {
        Id(&'static str),
        Fails(ErrorKind),
    }

    // A removal the fake was asked for.
    #[derive(Debug, PartialEq, Eq)]
    enum Removal {
        Tree(PathBuf),
        EmptyFolder(PathBuf),
    }

    // Files where only `present` exist, every volume read answers `volume`, the user folder's
    // removal answers `user_folder_removal`, and each removal asked for is kept in `removals`.
    struct FakeFiles {
        present: Vec<PathBuf>,
        volume: VolumeAnswer,
        user_folder_removal: Option<ErrorKind>,
        removals: Vec<Removal>,
    }

    impl VolumeFolderFiles for FakeFiles {
        fn read_entry(&mut self, path: &Path) -> io::Result<()> {
            if self.present.iter().any(|present| present == path) {
                return Ok(());
            }
            Err(io::Error::from(ErrorKind::NotFound))
        }

        fn read_volume_id(&mut self, _path: &Path) -> io::Result<VolumeId> {
            match self.volume {
                VolumeAnswer::Id(id) => Ok(id.parse().expect("a volume id")),
                VolumeAnswer::Fails(kind) => Err(io::Error::from(kind)),
            }
        }

        fn remove_clones(&mut self, path: &Path, _volume: &VolumeId) -> io::Result<()> {
            self.removals.push(Removal::Tree(path.to_path_buf()));
            Ok(())
        }

        fn remove_empty_folder(&mut self, path: &Path) -> io::Result<()> {
            self.removals.push(Removal::EmptyFolder(path.to_path_buf()));
            self.user_folder_removal
                .map_or(Ok(()), |kind| Err(io::Error::from(kind)))
        }
    }

    // The fake needs absolute names on every platform, including a drive on Windows.
    fn absolute(path: &str) -> PathBuf {
        std::path::absolute(path).expect("the fake path resolves")
    }

    // Kills: a folder on an absent volume removed; a mounted volume's folder owed; the parent
    // removed as a tree, which would take other sessions' folders; `Unsupported`, or no ancestor
    // at all, read as a failure; a gone folder read as absent, which a purge run again would then
    // owe.
    #[rstest]
    #[case::present_on_the_recorded_volume(
        &[SESSION_FOLDER, USER_FOLDER, "/volume", "/"],
        VolumeAnswer::Id(RECORDED_VOLUME),
        None,
        Ok(VolumeFolderRemoval::Removed),
        vec![Removal::Tree(absolute(SESSION_FOLDER)), Removal::EmptyFolder(absolute(USER_FOLDER))],
    )]
    #[case::gone_with_its_ancestor_on_the_recorded_volume(
        &[USER_FOLDER, "/volume", "/"],
        VolumeAnswer::Id(RECORDED_VOLUME),
        None,
        Ok(VolumeFolderRemoval::Removed),
        vec![Removal::EmptyFolder(absolute(USER_FOLDER))],
    )]
    #[case::the_user_folder_holds_another_sessions_folder(
        &[SESSION_FOLDER, USER_FOLDER, "/volume", "/"],
        VolumeAnswer::Id(RECORDED_VOLUME),
        Some(ErrorKind::DirectoryNotEmpty),
        Ok(VolumeFolderRemoval::Removed),
        vec![Removal::Tree(absolute(SESSION_FOLDER)), Removal::EmptyFolder(absolute(USER_FOLDER))],
    )]
    #[case::the_nearest_ancestor_on_another_volume(
        &["/"],
        VolumeAnswer::Id("boot-volume"),
        None,
        Ok(VolumeFolderRemoval::VolumeAbsent),
        vec![],
    )]
    #[case::a_volume_with_no_id(
        &[SESSION_FOLDER, USER_FOLDER, "/volume", "/"],
        VolumeAnswer::Fails(ErrorKind::Unsupported),
        None,
        Ok(VolumeFolderRemoval::VolumeAbsent),
        vec![],
    )]
    #[case::no_ancestor(
        &[],
        VolumeAnswer::Id(RECORDED_VOLUME),
        None,
        Ok(VolumeFolderRemoval::VolumeAbsent),
        vec![],
    )]
    #[case::the_volume_read_fails(
        &[SESSION_FOLDER, USER_FOLDER, "/volume", "/"],
        VolumeAnswer::Fails(ErrorKind::PermissionDenied),
        None,
        Err(ErrorKind::PermissionDenied),
        vec![],
    )]
    fn a_folder_is_removed_only_on_its_mounted_volume(
        #[case] present: &[&str],
        #[case] volume: VolumeAnswer,
        #[case] user_folder_removal: Option<ErrorKind>,
        #[case] expected: Result<VolumeFolderRemoval, ErrorKind>,
        #[case] expected_removals: Vec<Removal>,
    ) {
        let mut files = FakeFiles {
            present: present.iter().map(|path| absolute(path)).collect(),
            volume,
            user_folder_removal,
            removals: Vec::new(),
        };
        let folder = VolumeFolder {
            session_id: super::SessionId::new("01900000-0000-7000-8000-000000000001")
                .expect("a session"),
            place: None,
            volume_id: RECORDED_VOLUME.parse().expect("a volume id"),
            folder: FilesystemPath::new(
                absolute(SESSION_FOLDER)
                    .to_str()
                    .expect("a path is text")
                    .to_owned(),
            )
            .expect("a test path"),
        };

        let removal = remove_folder(&mut files, &folder).map_err(|error| error.kind());

        assert_eq!(removal, expected);
        assert_eq!(files.removals, expected_removals);
    }
}
