//! A session's own folders on other volumes, as files: whether a folder's volume is mounted, the
//! removal of a purged session's folder with its user folder once that is empty, and the place in
//! the data folder that holds the clones a backup's restore brings back from other volumes. Every
//! call blocks on the file system, so the caller runs it off the async workers.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_platforms::{
    EntryIdentity, HeldFolder, StageSelection, VolumeId, entry_changed_at, entry_identity,
    is_owned_by_user, is_path_gone, is_regular_write_stage, is_volume_user_folder_name,
    read_volume, real_path, volume_user_folder_name,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::check_clone_volume;

use crate::checkpoints::store::shadows::{VolumeFolder, VolumeFolderId};

/// The data folder's folder that holds, per session, the clones a restore brought back from other
/// volumes.
pub const RESTORED_CLONES_SEGMENT: &str = "restored-clones";

/// Whether a session's folder on another volume can be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeFolderState {
    /// The folder's volume is mounted.
    Mounted {
        /// Whether the folder itself is there.
        is_present: bool,
    },
    /// The folder's volume is not mounted, or has no id to tell it by.
    Absent,
    /// Restored from another login. Only the local restored copies can be used.
    OtherUser,
}

/// What [`remove_volume_folder`] did.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeFolderRemoval {
    /// No local removal remains, including a registration from a different login.
    Removed,
    /// The folder's volume is absent, so nothing was removed.
    VolumeAbsent,
}

/// Removes the session's clones on a mounted volume, then both folders if empty.
/// Never touches another login's volume folder and leaves unknown entries intact.
pub fn remove_volume_folder(folder: &VolumeFolder) -> io::Result<VolumeFolderRemoval> {
    if !is_local_folder(Path::new(folder.folder.as_str()), folder.session_id)? {
        return Ok(VolumeFolderRemoval::Removed);
    }
    remove_folder(&mut NativeVolumeFolderFiles, folder)
}

/// Check the registered session before distinguishing a different login from invalid placement.
pub(super) fn is_local_folder(path: &Path, session: SessionId) -> io::Result<bool> {
    let invalid = || io::Error::new(ErrorKind::InvalidData, "invalid session folder on a volume");
    let user = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    if !path.is_absolute()
        || path.file_name().and_then(|name| name.to_str()) != Some(session.text().as_str())
        || path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(invalid());
    }
    if user == volume_user_folder_name()? {
        Ok(true)
    } else if is_volume_user_folder_name(user) {
        Ok(false)
    } else {
        Err(invalid())
    }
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
    match read_volume_folder(row)? {
        (VolumeFolderState::OtherUser, _) => Ok(None),
        (VolumeFolderState::Mounted { .. }, held) => Ok(held),
        (VolumeFolderState::Absent, _) => Err(io::Error::new(
            ErrorKind::NotConnected,
            "the clone volume is unavailable",
        )),
    }
}

/// Prefer the clone on its registered disk. Only an unavailable volume or
/// missing clone or a different login permits this registration's restored copy.
pub(super) fn open_registered_clone(
    session: SessionId,
    row: &VolumeFolder,
    name: &Path,
) -> io::Result<Option<fs::File>> {
    if row.session_id != session {
        return Err(ErrorKind::InvalidData.into());
    }
    let (_, Some(held)) = read_volume_folder(row)? else {
        return Ok(None);
    };
    Ok(held
        .open_isolated_file(Path::new(row.folder.as_str()), name)?
        .map(|(file, _)| file))
}

/// Read the owning disk and hold a present folder through the caller's selection.
/// A different or unidentified volume is absent. Refuse unreadable folders and
/// paths outside the registered session's placement. Blocks on the file system.
pub fn read_volume_folder(
    row: &VolumeFolder,
) -> io::Result<(VolumeFolderState, Option<HeldFolder>)> {
    let path = Path::new(row.folder.as_str());
    if !is_local_folder(path, row.session_id)? {
        return Ok((VolumeFolderState::OtherUser, None));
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
    let held = HeldFolder::open(path)?;
    check_clone_volume(path, volume, &held)?;
    Ok(held)
}

/// A clone uses its minted shadow id verbatim. A differently cased spelling
/// can still be the live clone on a case-insensitive filesystem.
pub(super) fn is_clone_name(name: &str) -> bool {
    UuidTextForm::new(name).is_ok_and(|id| id.version() == 7 && id.text().as_str() == name)
}

fn is_denied_probe(name: &Path, probes: bool, error: &io::Error) -> bool {
    probes
        && error.kind() == ErrorKind::PermissionDenied
        && name.to_str().is_some_and(is_clone_name)
}

/// Inspect an orphan under its selected parent. Only a minted shadow name
/// in a clone keeper's directory can be an interrupted precision probe.
pub(super) fn open_kept_candidate(
    held: &HeldFolder,
    path: &Path,
    name: &Path,
    probes: bool,
) -> io::Result<Option<(EntryIdentity, SystemTime)>> {
    match held.open_isolated_file(path, name) {
        Ok(file) => file
            .map(|(file, facts)| Ok((facts.identity, entry_changed_at(&file.metadata()?)?)))
            .transpose(),
        Err(error) if is_denied_probe(name, probes, &error) => held
            .empty_temporary(path, name, None)?
            .map(Some)
            .ok_or(error),
        Err(error) => Err(error),
    }
}

/// Remove an orphan selected by the sweep or registered volume cleanup.
/// Keep unrelated access failures and refuse a changed or unsafe file.
pub(super) fn remove_orphan(
    held: &HeldFolder,
    path: &Path,
    name: &Path,
    probes: bool,
    check: impl Fn(EntryIdentity, SystemTime) -> io::Result<bool>,
) -> io::Result<()> {
    let selected = match held.open_isolated_file(path, name) {
        Ok(file) => file.ok_or(ErrorKind::NotFound)?,
        Err(error) if is_denied_probe(name, probes, &error) => {
            return held
                .empty_temporary(path, name, Some(&check))?
                .map(|_| ())
                .ok_or(error);
        }
        Err(error) => return Err(error),
    };
    let (file, facts) = selected;
    retire_file(held, path, name, &file, || {
        Ok(check(facts.identity, entry_changed_at(&file.metadata()?)?)?
            && sidekicks_platforms::file_facts_of(&file)? == facts)
    })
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
    retire_file(held, path, name, &file, || check(&file))
}

fn retire_file(
    held: &HeldFolder,
    path: &Path,
    name: &Path,
    file: &fs::File,
    check: impl FnOnce() -> io::Result<bool>,
) -> io::Result<()> {
    if held.remove_regular_file_while(path, name, file, check)? {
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

/// The restored copies for one registration. A session can use several folders on the same
/// volume, and restore can rewrite their home prefix. Hash the fixed-width registration id
/// and the disk id so the mirror and Undo agree without using a mutable path.
pub fn restored_clone_folder(
    data_folder: &Path,
    session_id: &SessionId,
    volume_id: &VolumeId,
    folder_id: VolumeFolderId,
) -> PathBuf {
    let digest = Sha256::new()
        .chain_update(folder_id.text().as_str().as_bytes())
        .chain_update(volume_id.to_string().as_bytes())
        .finalize();
    restored_clones_folder(data_folder, session_id).join(base16ct::lower::encode_string(&digest))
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
            if name.to_str().is_some_and(is_regular_write_stage) {
                held.remove_idle_stage(
                    path,
                    Path::new(&name),
                    StageSelection::Retirements,
                    |_, _| Ok(true),
                )?;
                continue;
            }
            if entry.file_type()?.is_file() && name.to_str().is_some_and(is_clone_name) {
                remove_orphan(&held, path, Path::new(&name), true, |_, _| Ok(true))
                    .none_if_missing()?;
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
            Err(error) if is_path_gone(&error) => {}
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
        VolumeFolderState::OtherUser => return Ok(VolumeFolderRemoval::Removed),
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
            folder_id: super::VolumeFolderId::mint(),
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
