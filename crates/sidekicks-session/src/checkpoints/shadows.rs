//! The shadows of files over 10 MiB, which are never hashed: each is a copy-on-write clone of the
//! file, taken from the open file after its facts are read, in the owner's `captures/large`
//! folder or, when the file sits on another volume, in the session's own folder on that volume. A
//! later capture compares the file's facts with the shadow's to tell whether it changed. Every call
//! blocks on the file system, so the caller runs it off the async workers.

use std::collections::HashMap;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::GuestFolders;
use sidekicks_platforms::{
    CloneRefusal, FILE_CHANGE_TIMES_MAY_MISS_WRITES, FileFacts, HeldFolder, RegularFileOpen,
    Volume, VolumeId, check_mount_path, check_private_run_folder, contains_location,
    create_volume_folder, file_facts, file_facts_of, is_path_gone, open_regular_file,
    read_descriptor_path, read_volume, real_path,
};
use sidekicks_std::file::clone_open_file::{CloneOpenFileError, clone_open_file_in};
use sidekicks_std::file::time_precision::{COARSEST_TIME_PRECISION, measure_time_precision};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;

use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, VolumeFolderId,
};
use crate::checkpoints::volume_folders::{
    hold_registered_folder, is_local_folder, open_registered_clone, remove_kept_file,
    restored_clone_folder,
};

/// The folder under the captures folder that holds the clones on the owner's volume.
const LARGE_SEGMENT: &str = "large";

/// The data root held since daemon startup or the guest connection's mount selection.
#[derive(Clone)]
pub(super) enum CaptureRoot {
    Native(RemovalRoot),
    Mounted(GuestFolders),
}

impl CaptureRoot {
    /// The base path used to derive the session's folder names.
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Native(data) => data.path(),
            Self::Mounted(folders) => &folders.mounted_data,
        }
    }

    /// Confirm the original store and any guest runtime at the boundaries of a disk operation.
    pub(super) fn verify(&self) -> io::Result<()> {
        match self {
            Self::Native(data) => data.verify(),
            Self::Mounted(folders) => folders.verify(),
        }
    }

    /// Recheck the original root before a file mutation. A guest can verify
    /// the mount by its held identity between full runtime checks.
    pub(super) fn verify_binding(&self) -> io::Result<()> {
        match self {
            Self::Native(data) => data.verify(),
            Self::Mounted(folders) => folders.open_mounted_folder(&folders.mounted_data).map(drop),
        }
    }

    /// Open through the original root, refusing links, changed mounts or a
    /// folder that no longer belongs to the mounted Windows store.
    pub(super) fn open_folder(&self, path: &Path) -> io::Result<HeldFolder> {
        let held = match self {
            Self::Native(data) => {
                data.verify()?;
                let held = HeldFolder::open_stored(data.path(), path)?;
                data.verify()?;
                held
            }
            Self::Mounted(folders) => folders.open_mounted_folder(path)?,
        };
        held.require_named_entry(path)?;
        Ok(held)
    }
}

/// Where one session's shadows are cloned: the owner's `captures/large` folder, and the session's
/// own folders on other volumes with each clone folder's time precision once probed. Made once per
/// session and kept for its life, so a folder is found or made and probed once.
pub struct ShadowPlaces {
    /// The session whose shadows these are.
    session_id: SessionId,
    /// The trusted root used to select this session's local folders on each access.
    data: CaptureRoot,
    /// `<owner>/captures/large`.
    capture_folder: PathBuf,
    /// The session's folders, `<user folder>/<session id>`, on each volume other than the owner's.
    session_folders: HashMap<VolumeId, Vec<VolumeFolder>>,
    /// The time precision of each folder a clone went to.
    time_precisions: HashMap<PathBuf, Duration>,
}

/// Whether a file changed since its shadow was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowComparison {
    /// Every fact is the shadow's, and no time is too close to the shadow's capture to trust.
    Unchanged,
    /// A fact differs or could not be read.
    Changed,
    /// The facts agree, but do not prove whether the bytes changed.
    Unverified,
}

impl ShadowPlaces {
    /// The places of `session_id`'s shadows under `data_folder`, knowing the session's folders on
    /// other volumes that its rows hold. Makes `captures/large` there, readable by its owner alone.
    /// Fails if the root changed, a registration belongs to another session or creation failed.
    pub fn open(
        data_folder: RemovalRoot,
        session_id: SessionId,
        volume_folders: Vec<VolumeFolder>,
    ) -> io::Result<Self> {
        Self::open_at(CaptureRoot::Native(data_folder), session_id, volume_folders)
    }

    /// Bind the selected store before creating or reading any local ancestor.
    /// Refuse a displaced root, unsafe folder or another session's registration.
    pub(super) fn open_at(
        data: CaptureRoot,
        session_id: SessionId,
        volume_folders: Vec<VolumeFolder>,
    ) -> io::Result<Self> {
        data.verify()?;
        let capture_folder = large_folder(&session_storage_folder(data.path(), &session_id));
        ensure_capture_folder(&data, &capture_folder)?;
        let mut session_folders: HashMap<VolumeId, Vec<VolumeFolder>> = HashMap::new();
        for known in volume_folders {
            if known.session_id != session_id {
                return Err(ErrorKind::InvalidData.into());
            }
            session_folders
                .entry(known.volume_id.clone())
                .or_default()
                .push(known);
        }
        Ok(Self {
            session_id,
            data,
            capture_folder,
            session_folders,
            time_precisions: HashMap::new(),
        })
    }

    /// Shadows the file at `relative` under the checkout's real path `checkout_real_path`, `path`
    /// being the two joined as its rows record it, at the capture's clock `taken_at`. The file's
    /// facts are read from the open file before the clone, so a write between the two reads as a
    /// change. A new destination must be registered durably before any clone can go there.
    /// Only an absent file returns None. A failed step keeps its reason in the shadow.
    pub(super) fn take_shadow(
        &mut self,
        checkout_real_path: &Path,
        relative: &Path,
        opened: io::Result<RegularFileOpen>,
        path: FilesystemPath,
        taken_at: jiff::Timestamp,
        register: &mut impl FnMut(&VolumeFolder) -> io::Result<()>,
    ) -> Option<Shadow> {
        let shadow_id = ShadowId::mint();
        let placed = self.place(shadow_id, checkout_real_path, relative, opened, register)?;
        let time_precision = match &placed.clone_folder {
            Some((folder, held)) => self.time_precision_of(folder, held),
            // Nothing may be written where no clone went, so its precision is not probed.
            None => COARSEST_TIME_PRECISION,
        };
        Some(Shadow {
            shadow_id,
            session_id: self.session_id,
            path,
            content: placed.content,
            facts: placed.facts,
            taken_at,
            time_precision,
        })
    }

    // Reads the open file's facts and clones it into the capture folder, else into the
    // session's folder on the file's volume, found or made. A shadow named `shadow_id` keeps its
    // clone under that name.
    fn place(
        &mut self,
        shadow_id: ShadowId,
        checkout: &Path,
        relative: &Path,
        opened: io::Result<RegularFileOpen>,
        register: &mut impl FnMut(&VolumeFolder) -> io::Result<()>,
    ) -> Option<PlacedShadow> {
        let file = match opened {
            Ok(RegularFileOpen::Opened(file)) => file,
            Ok(RegularFileOpen::Gone) => return None,
            Ok(RegularFileOpen::Link) => {
                log_failure(
                    relative,
                    "open",
                    &io::Error::new(
                        ErrorKind::InvalidInput,
                        "the path names a link, not a regular file",
                    ),
                );
                return Some(not_kept(
                    NotKeptReason::SymbolicLink,
                    file_facts(&checkout.join(relative)).ok(),
                ));
            }
            Ok(RegularFileOpen::SpecialFile) => {
                log_failure(
                    relative,
                    "open",
                    &io::Error::new(
                        ErrorKind::InvalidInput,
                        "the path names a special file, not a regular file",
                    ),
                );
                return Some(not_kept(
                    NotKeptReason::NotARegularFile,
                    file_facts(&checkout.join(relative)).ok(),
                ));
            }
            Err(error) => {
                log_failure(relative, "open", &error);
                return Some(not_kept(
                    NotKeptReason::Failed,
                    file_facts(&checkout.join(relative)).ok(),
                ));
            }
        };
        let facts = match file_facts_of(&file) {
            Ok(facts) => facts,
            Err(error) => {
                log_failure(relative, "read the facts of", &error);
                return Some(not_kept(NotKeptReason::Failed, None));
            }
        };
        let in_capture_folder = self
            .data
            .open_folder(&self.capture_folder)
            .map_err(CloneOpenFileError::Failed)
            .and_then(|held| {
                let path = clone_into(&file, &held, &self.capture_folder, shadow_id)?;
                Ok((path, held))
            });
        match in_capture_folder {
            Ok((clone_path, held)) => {
                return Some(PlacedShadow {
                    content: ShadowContent::Cloned {
                        clone_path,
                        volume_id: None,
                    },
                    facts: Some(facts),
                    clone_folder: Some((self.capture_folder.clone(), held)),
                });
            }
            Err(CloneOpenFileError::Refused(CloneRefusal::Unsupported)) => {
                return Some(not_kept(NotKeptReason::TooLarge, Some(facts)));
            }
            Err(CloneOpenFileError::Refused(CloneRefusal::AcrossVolumes)) => {}
            Err(CloneOpenFileError::Failed(error)) => {
                log_failure(relative, "clone", &error);
                return Some(not_kept(NotKeptReason::Failed, Some(facts)));
            }
        }
        let volume = match read_descriptor_path(&file).and_then(|path| read_volume(&path)) {
            Ok(volume) => volume,
            // A volume that names no id, as a network share, holds no folder of the session.
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                return Some(not_kept(NotKeptReason::TooLarge, Some(facts)));
            }
            Err(error) => {
                log_failure(relative, "read the volume of", &error);
                return Some(not_kept(NotKeptReason::Failed, Some(facts)));
            }
        };
        let (folder, held) = match self.session_folder(&volume, checkout, register) {
            Ok(Some(made)) => made,
            Ok(None) => return Some(not_kept(NotKeptReason::NoPlaceOnVolume, Some(facts))),
            Err(error) => {
                log_failure(
                    relative,
                    "make the session's folder on the volume of",
                    &error,
                );
                return Some(not_kept(NotKeptReason::Failed, Some(facts)));
            }
        };
        let cloned = clone_into(&file, &held, &folder, shadow_id);
        let content = match cloned {
            Ok(clone_path) => ShadowContent::Cloned {
                clone_path,
                volume_id: Some(volume.id),
            },
            Err(CloneOpenFileError::Refused(CloneRefusal::Unsupported)) => ShadowContent::NotKept {
                reason: NotKeptReason::TooLarge,
            },
            // The folder was read on the file's volume, so a clone refused across volumes is no
            // reason the file could not be kept but a failure.
            Err(CloneOpenFileError::Refused(CloneRefusal::AcrossVolumes)) => {
                log_failure(
                    relative,
                    "clone",
                    &io::Error::other("the session's folder is on another volume than the file"),
                );
                ShadowContent::NotKept {
                    reason: NotKeptReason::Failed,
                }
            }
            Err(CloneOpenFileError::Failed(error)) => {
                log_failure(relative, "clone", &error);
                ShadowContent::NotKept {
                    reason: NotKeptReason::Failed,
                }
            }
        };
        let clone_folder =
            matches!(content, ShadowContent::Cloned { .. }).then_some((folder, held));
        Some(PlacedShadow {
            content,
            facts: Some(facts),
            clone_folder,
        })
    }

    // The session's known folder on `volume_id` that lies outside `checkout`, whose own files
    // never hold a clone.
    fn known_folder(&self, volume_id: &VolumeId, checkout: &Path) -> io::Result<Option<PathBuf>> {
        for known in self.session_folders.get(volume_id).into_iter().flatten() {
            let path = Path::new(known.folder.as_str());
            // A different session may have purged the still-empty shared parent
            // after registration. Re-select it through the same placement policy.
            if is_local_folder(path, self.session_id)?
                && !path.starts_with(checkout)
                && let Some(parent) = path.parent()
                && parent.try_exists()?
            {
                return Ok(Some(path.to_path_buf()));
            }
        }
        Ok(None)
    }

    // Keep the original file open across the one registration. The session directory
    // may still be missing after a crash between that commit and its creation.
    fn session_folder(
        &mut self,
        volume: &Volume,
        checkout: &Path,
        register: &mut impl FnMut(&VolumeFolder) -> io::Result<()>,
    ) -> io::Result<Option<(PathBuf, HeldFolder)>> {
        let name = self.session_id.text();
        let (folder, known) = if let Some(path) = self.known_folder(&volume.id, checkout)? {
            (path, true)
        } else {
            let Some(parent) = create_volume_folder(volume, checkout)? else {
                return Ok(None);
            };
            (parent.join(name.as_str()), false)
        };
        let invalid = || io::Error::other("the session's volume folder changed");
        let parent = folder.parent().ok_or_else(invalid)?;
        let user = HeldFolder::open(parent)?;
        if !is_local_folder(&folder, self.session_id)?
            || real_path(parent)? != parent
            || contains_location(checkout, &folder)?
            || read_volume(parent)?.id != volume.id
        {
            return Err(invalid());
        }
        check_private_run_folder(parent).map_err(io::Error::other)?;
        let existing = if known {
            HeldFolder::open_beneath(parent, Path::new(name.as_str()))?
        } else {
            match fs::symlink_metadata(&folder) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
            }
            let row = VolumeFolder {
                folder_id: VolumeFolderId::mint(),
                session_id: self.session_id,
                place: None,
                volume_id: volume.id.clone(),
                folder: recorded_path(&folder)?,
            };
            check_mount_path(parent, parent)?;
            user.require_named_entry(parent)?;
            register(&row)?;
            let folders = self.session_folders.entry(volume.id.clone()).or_default();
            if !folders.iter().any(|saved| saved.folder == row.folder) {
                folders.push(row);
            }
            None
        };
        let held = match existing {
            Some(held) => held,
            None => user.create_held_private_child(parent, name.as_str().as_ref())?,
        };
        check_mount_path(parent, &folder)?;
        check_private_run_folder(&folder).map_err(io::Error::other)?;
        user.require_named_entry(parent)?;
        held.require_named_entry(&folder)?;
        Ok(Some((folder, held)))
    }

    /// Removes `shadow`'s clone, a clone already gone included; a shadow that kept none removes
    /// nothing. Fails with `InvalidInput`, removing nothing, for a clone outside the session's
    /// capture folder and its folders on other volumes, and with the removal's other errors.
    pub fn remove_shadow_clone(&self, shadow: &Shadow) -> io::Result<()> {
        let ShadowContent::Cloned {
            clone_path,
            volume_id,
        } = &shadow.content
        else {
            return Ok(());
        };
        let clone_path = Path::new(clone_path.as_str());
        let parent = clone_path.parent().ok_or(ErrorKind::InvalidInput)?;
        let name = clone_path.file_name().ok_or(ErrorKind::InvalidInput)?;
        if shadow.session_id != self.session_id
            || name.to_str() != Some(shadow.shadow_id.text().as_str())
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let selected = if let Some(volume) = volume_id {
            self.data.verify_binding()?;
            let row = self
                .session_folders
                .get(volume)
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| Path::new(row.folder.as_str()) == parent)
                })
                .ok_or(ErrorKind::InvalidInput)?;
            let Some(held) = hold_registered_folder(self.session_id, row)? else {
                return Ok(());
            };
            Ok(held)
        } else if parent == self.capture_folder {
            self.data.open_folder(parent)
        } else {
            return Err(ErrorKind::InvalidInput.into());
        };
        match selected.and_then(|held| {
            remove_kept_file(&held, parent, Path::new(name), |_| {
                self.data.verify_binding()?;
                Ok(true)
            })
        }) {
            Ok(()) => Ok(()),
            // A missing clone is harmless, but a displaced root also reports NotFound.
            Err(error) if is_path_gone(&error) => self.data.verify_binding(),
            Err(error) => Err(error),
        }
    }

    // The time precision of `folder`, probed at its first clone and kept; the coarsest where the
    // probe fails.
    fn time_precision_of(&mut self, folder: &Path, held: &HeldFolder) -> Duration {
        *self
            .time_precisions
            .entry(folder.to_path_buf())
            .or_insert_with(|| {
                // A system that must create a name before unlinking the probe
                // leaves an ordinary unnamed shadow if the process stops there.
                let probe = ShadowId::mint().text();
                held.temporary_file(folder, Path::new(probe.as_str()))
                    .and_then(|file| measure_time_precision(&file))
                    .unwrap_or_else(|error| {
                        tracing::warn!(
                            folder = %folder.display(),
                            error = &error as &(dyn Error + 'static),
                            "the shadow folder's time precision could not be measured"
                        );
                        COARSEST_TIME_PRECISION
                    })
            })
    }
}

/// Create missing ancestors only through their selected parent. A concurrent
/// creator can win the name, so open the result again from the trusted root.
/// Refuse unsafe or unreadable ancestors.
pub(super) fn ensure_capture_folder(data: &CaptureRoot, path: &Path) -> io::Result<HeldFolder> {
    match data.open_folder(path) {
        Ok(held) => return Ok(held),
        Err(error) if error.kind() == ErrorKind::NotFound && path != data.path() => {}
        Err(error) => return Err(error),
    }
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let selected = ensure_capture_folder(data, parent)?;
    if let Err(error) = selected.create_private_child(parent, name)
        && error.kind() != ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    data.open_folder(path)
}

/// `<owner>/captures/large`, the folder of `owner_folder`'s clones on its own volume, made or not.
pub fn large_folder(owner_folder: &Path) -> PathBuf {
    owner_folder.join(CAPTURES_SEGMENT).join(LARGE_SEGMENT)
}

/// Compares the live facts with `shadow`'s. Missing or different facts are changes. Matching
/// facts within the capture's time precision may conceal writes in the same filesystem tick.
pub fn compare_shadow(shadow: &Shadow, now: Option<FileFacts>) -> ShadowComparison {
    let (Some(then), Some(now)) = (shadow.facts, now) else {
        return ShadowComparison::Changed;
    };
    if then != now {
        return ShadowComparison::Changed;
    }
    // Measuring settable mtime precision does not measure the kernel's automatic inode updates.
    let precision = if FILE_CHANGE_TIMES_MAY_MISS_WRITES {
        shadow.time_precision.max(COARSEST_TIME_PRECISION)
    } else {
        shadow.time_precision
    };
    let precision = i128::try_from(precision.as_nanos()).unwrap_or(i128::MAX);
    let is_racy = |time: i128| shadow.taken_at.as_nanosecond().saturating_sub(time) < precision;
    if !is_racy(then.modified) && !is_racy(then.changed) {
        ShadowComparison::Unchanged
    } else if FILE_CHANGE_TIMES_MAY_MISS_WRITES {
        ShadowComparison::Unverified
    } else {
        ShadowComparison::Changed
    }
}

const SHADOW_PREFIX_BYTES: usize = 4096;

/// The session's clone locations for inspection and Undo.
#[derive(Clone, Copy)]
pub(super) struct ShadowFiles<'a> {
    pub(super) data: &'a CaptureRoot,
    pub(super) session: SessionId,
    pub(super) volumes: &'a [VolumeFolder],
}

/// The original handle, facts and session selection for a large saved file.
pub(super) struct SelectedClone<'a> {
    pub(super) file: File,
    facts: FileFacts,
    files: ShadowFiles<'a>,
    shadow: &'a Shadow,
}

impl SelectedClone<'_> {
    /// Reject truncation, growth or displacement before publication.
    pub(super) fn verify(&self) -> io::Result<()> {
        let current = self.files.open(self.shadow)?;
        if current.facts != self.facts || file_facts_of(&self.file)? != self.facts {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Bound reads to the selected size and fail on early EOF.
    pub(super) fn copy_to(&self, output: &mut dyn io::Write) -> io::Result<()> {
        if io::copy(&mut (&self.file).take(self.facts.size), output)? != self.facts.size {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

impl<'a> ShadowFiles<'a> {
    /// Open the shadow's own name through the selected folder on the owning disk.
    pub(super) fn open(&self, shadow: &'a Shadow) -> io::Result<SelectedClone<'a>> {
        let ShadowContent::Cloned {
            clone_path,
            volume_id,
        } = &shadow.content
        else {
            return Err(io::Error::other("The file could not be cloned"));
        };
        if shadow.session_id != self.session {
            return Err(ErrorKind::InvalidData.into());
        }
        let name = shadow.shadow_id.text();
        let name = Path::new(name.as_str());
        let local = |folder: PathBuf| -> io::Result<File> {
            let (file, _) = self
                .data
                .open_folder(&folder)?
                .open_isolated_file(&folder, name)?
                .ok_or(ErrorKind::NotFound)?;
            Ok(file)
        };
        let file = if let Some(volume) = volume_id {
            let path = Path::new(clone_path.as_str());
            if path.file_name() != Some(name.as_os_str()) {
                return Err(ErrorKind::InvalidData.into());
            }
            let parent = path.parent().ok_or(ErrorKind::InvalidData)?;
            let row = self
                .volumes
                .iter()
                .find(|row| &row.volume_id == volume && Path::new(row.folder.as_str()) == parent)
                .ok_or(ErrorKind::InvalidData)?;
            match open_registered_clone(self.session, row, name)? {
                Some(file) => file,
                None => local(restored_clone_folder(
                    self.data.path(),
                    &self.session,
                    volume,
                    row.folder_id,
                ))?,
            }
        } else {
            local(large_folder(&session_storage_folder(
                self.data.path(),
                &self.session,
            )))?
        };
        let facts = file_facts_of(&file)?;
        if facts.link_count != 1 || shadow.facts.is_none_or(|saved| saved.size != facts.size) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "The saved clone is damaged",
            ));
        }
        Ok(SelectedClone {
            file,
            facts,
            shadow,
            files: *self,
        })
    }
}

/// Looks for a proven change when metadata is inconclusive. Reads at most one prefix from each
/// file, charging both against `remaining_bytes`. A matching prefix only proves equality when
/// both files ended there. Read errors leave the comparison unverified.
pub(super) fn compare_shadow_prefix(
    shadow: &Shadow,
    files: &ShadowFiles<'_>,
    checkout: &Path,
    remaining_bytes: &mut usize,
) -> io::Result<ShadowComparison> {
    let (ShadowContent::Cloned { .. }, Some(facts)) = (&shadow.content, shadow.facts) else {
        return Ok(ShadowComparison::Unverified);
    };
    let bytes = SHADOW_PREFIX_BYTES.min(*remaining_bytes / 2);
    let bytes = bytes.min(usize::try_from(facts.size).unwrap_or(usize::MAX));
    if bytes == 0 {
        return Ok(ShadowComparison::Unverified);
    }
    *remaining_bytes -= bytes * 2;
    let path = Path::new(shadow.path.as_str());
    let Ok(relative) = path.strip_prefix(checkout) else {
        return Ok(ShadowComparison::Unverified);
    };
    let mut before = files.open(shadow)?;
    let RegularFileOpen::Opened(mut after) = open_regular_file(checkout, relative)? else {
        return Ok(ShadowComparison::Unverified);
    };
    if file_facts_of(&after)? != facts {
        return Ok(ShadowComparison::Unverified);
    }
    let mut previous = [0; SHADOW_PREFIX_BYTES];
    let mut current = [0; SHADOW_PREFIX_BYTES];
    before.file.read_exact(&mut previous[..bytes])?;
    after.read_exact(&mut current[..bytes])?;
    before.verify()?;
    if file_facts_of(&after)? != facts {
        return Ok(ShadowComparison::Unverified);
    }
    if previous[..bytes] != current[..bytes] {
        Ok(ShadowComparison::Changed)
    } else if u64::try_from(bytes).is_ok_and(|bytes| bytes == facts.size) {
        Ok(ShadowComparison::Unchanged)
    } else {
        Ok(ShadowComparison::Unverified)
    }
}

/// A placed shadow before its time precision is read.
#[derive(Debug)]
struct PlacedShadow {
    /// Its clone, or why none was kept.
    content: ShadowContent,
    /// The file's facts, `None` when their read failed.
    facts: Option<FileFacts>,
    /// The folder holding the clone, `None` when none was kept.
    clone_folder: Option<(PathBuf, HeldFolder)>,
}

// A shadow that kept no clone, for `reason`, with the facts read.
fn not_kept(reason: NotKeptReason, facts: Option<FileFacts>) -> PlacedShadow {
    PlacedShadow {
        content: ShadowContent::NotKept { reason },
        facts,
        clone_folder: None,
    }
}

// Clones `file` into `folder` under `shadow_id`'s name and answers the clone's path as its row
// records it; a path no row can hold fails before anything is written.
fn clone_into(
    file: &File,
    held: &HeldFolder,
    folder: &Path,
    shadow_id: ShadowId,
) -> Result<FilesystemPath, CloneOpenFileError> {
    let name = shadow_id.text();
    let destination = folder.join(name.as_str());
    let recorded = recorded_path(&destination).map_err(CloneOpenFileError::Failed)?;
    clone_open_file_in(file, held, folder, Path::new(name.as_str()))?;
    Ok(recorded)
}

/// `path` as a row records it, refused with `InvalidInput` when no row can hold it, a path that is
/// not UTF-8 or past the length bound among them.
pub(crate) fn recorded_path(path: &Path) -> io::Result<FilesystemPath> {
    let text = path
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "a recorded path is not UTF-8"))?;
    FilesystemPath::new(text.to_owned())
        .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))
}

// Logs why a step of a shadow's take failed, which the shadow records only as failed.
fn log_failure(relative: &Path, step: &'static str, error: &(dyn Error + 'static)) {
    tracing::warn!(
        path = %relative.display(),
        step,
        error,
        "a large file's shadow kept no clone: a step failed"
    );
}

#[cfg(test)]
mod tests;
