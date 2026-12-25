//! File-tool copies and checkpoint restores on the distribution's own checkout. Only the
//! Windows service takes database locks or records which checkpoint names the files.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{Spawner, real_path};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;

use super::after_images::{AfterImage, checked_images};
use super::command_windows::inspection::{Inspection, Report};
use super::command_windows::large::{ShadowUpdate, UpdatedShadows};
use super::copies::{CopyStore, FileCopyOutcome};
use super::restore_cuts::FilesPutBack;
use super::shadows::ShadowPlaces;
use super::store::files::FilePlan;
use super::store::shadows::{Shadow, VolumeFolder};
use super::sweep::orphans::{self, KeptNames, OrphanCandidate, SessionListing, SessionRemoval};
use super::volume_folders::{
    VolumeFolderRemoval, VolumeFolderState, read_volume_folder_state, remove_volume_folder,
};
use sidekicks_workspace::wsl::distribution_place;

/// Checkpoint operations on a private distribution stream.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct Request(Work);

impl Operation for Request {
    const SERVICE: &'static str = "checkpoints";
}

#[derive(Serialize, Deserialize)]
enum Work {
    Keep {
        session: SessionId,
        path: PathBuf,
        root: Option<PathBuf>,
    },
    Restore {
        checkout: PathBuf,
        destination: PathBuf,
        is_fork: bool,
    },
    Inspect,
    AfterImages,
    ReadVolume(VolumeFolder),
    ListClones(SessionId, KeptNames, SystemTime),
    RemoveClones(SessionId, KeptNames, Vec<OrphanCandidate>),
    RemoveVolume(VolumeFolder),
    Take(SessionId),
    Reclaim {
        session: SessionId,
        folders: Vec<VolumeFolder>,
        unused: Vec<Shadow>,
    },
}

impl CopyStore {
    /// Captures the parent and file at the same place. Hold the session's copies lock through
    /// recording the result. When provided, `root` confines the copy to the checkout.
    pub async fn keep_in_distribution(
        spawner: &Spawner,
        distribution: &WslPlace,
        session: SessionId,
        path: &Path,
        root: Option<&Path>,
    ) -> io::Result<(PathBuf, FileCopyOutcome)> {
        wsl::request(
            spawner,
            distribution,
            &Request(Work::Keep {
                session,
                path: path.into(),
                root: root.map(Path::to_path_buf),
            }),
        )
        .await
    }
}

/// Reads the volume in the session's own place. An explicit backup can start the distribution.
pub async fn read_volume_folder_in(
    spawner: &Spawner,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderState> {
    if let Some(distribution) = distribution_place(folder.place.as_ref()) {
        wsl::request(
            spawner,
            distribution,
            &Request(Work::ReadVolume(folder.clone())),
        )
        .await
    } else {
        let folder = folder.clone();
        tokio::task::spawn_blocking(move || read_volume_folder_state(&folder)).await?
    }
}

/// Removes only the recorded volume's own folder, using the original distribution for a purge.
pub async fn remove_volume_folder_in(
    spawner: &Spawner,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderRemoval> {
    if let Some(distribution) = distribution_place(folder.place.as_ref()) {
        wsl::request(
            spawner,
            distribution,
            &Request(Work::RemoveVolume(folder.clone())),
        )
        .await
    } else {
        let folder = folder.clone();
        tokio::task::spawn_blocking(move || remove_volume_folder(&folder)).await?
    }
}

/// A background sweep leaves the row owed until the distribution is available.
pub(super) async fn remove_owed(
    spawner: &Spawner,
    distribution: &WslPlace,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderRemoval> {
    Ok(wsl::request_if_running(
        spawner,
        distribution,
        &Request(Work::RemoveVolume(folder.clone())),
    )
    .await?
    .unwrap_or(VolumeFolderRemoval::VolumeAbsent))
}

/// Looks for unnamed volume clones only while the distribution is already running.
pub(super) async fn list_clones(
    spawner: &Spawner,
    distribution: &WslPlace,
    session: SessionId,
    names: KeptNames,
    now: SystemTime,
) -> io::Result<Option<SessionListing>> {
    wsl::request_if_running(
        spawner,
        distribution,
        &Request(Work::ListClones(session, names, now)),
    )
    .await
}

/// Uses the same live channel and the fresh set of names held by the copies lock.
pub(super) async fn remove_clones(
    spawner: &Spawner,
    distribution: &WslPlace,
    session: SessionId,
    names: KeptNames,
    candidates: Vec<OrphanCandidate>,
) -> io::Result<Option<SessionRemoval>> {
    wsl::request_if_running(
        spawner,
        distribution,
        &Request(Work::RemoveClones(session, names, candidates)),
    )
    .await
}

/// Keeps Linux file names intact through the comparison of trees, shadows and changed paths.
pub(super) async fn inspect(
    git: &GitRunner,
    place: &WslPlace,
    input: Inspection,
) -> io::Result<Report> {
    let mut stream = wsl::open(git.spawner(), place, &Request(Work::Inspect)).await?;
    stream.reply(&input).await?;
    stream.read_reply().await
}

/// Takes large-file evidence on the volume holding the checkout.
pub(super) async fn take(
    git: &GitRunner,
    place: &WslPlace,
    session: SessionId,
    folders: Vec<VolumeFolder>,
    update: ShadowUpdate,
) -> io::Result<UpdatedShadows> {
    let mut stream = wsl::open(git.spawner(), place, &Request(Work::Take(session))).await?;
    stream.reply(&(folders, update)).await?;
    stream.read_reply().await
}

/// Removes clones left unnamed by the committed delete without waking a sleeping distribution.
pub(super) async fn reclaim(
    git: &GitRunner,
    place: &WslPlace,
    session: SessionId,
    folders: Vec<VolumeFolder>,
    unused: Vec<Shadow>,
) -> io::Result<()> {
    wsl::request_if_running::<()>(
        git.spawner(),
        place,
        &Request(Work::Reclaim {
            session,
            folders,
            unused,
        }),
    )
    .await?
    .ok_or_else(|| {
        io::Error::other("The distribution stopped before its clones could be reclaimed.")
    })
}

/// Reads the same post-write evidence as a native checkout, without crossing path formats.
pub(super) async fn after_images(
    git: &GitRunner,
    place: &WslPlace,
    source: CheckoutSource,
    paths: Vec<FilesystemPath>,
) -> io::Result<HashMap<FilesystemPath, AfterImage>> {
    let mut stream = wsl::open(git.spawner(), place, &Request(Work::AfterImages)).await?;
    stream.reply(&(source, paths)).await?;
    stream.read_reply().await
}

/// Applies the same plan and file safeguards as a native restore, with both locks held by Windows.
pub(super) async fn restore(
    git: &GitRunner,
    place: &WslPlace,
    plan: &FilePlan,
    checkout: PathBuf,
    destination: PathBuf,
    is_fork: bool,
) -> io::Result<FilesPutBack> {
    let mut stream = wsl::open(
        git.spawner(),
        place,
        &Request(Work::Restore {
            checkout,
            destination,
            is_fork,
        }),
    )
    .await?;
    stream.reply(plan).await?;
    stream.read_reply().await
}

fn absolute(path: &Path) -> io::Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a checkpoint path must be absolute",
        ))
    }
}

/// Runs the filesystem half of a checkpoint operation on the distribution's disk.
pub async fn serve(
    git: &GitRunner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request(work) = serde_json::from_value(arguments)?;
    let data = wsl::guest_folders(git.spawner())?.mounted_data.clone();
    match work {
        Work::Keep {
            session,
            path,
            root,
        } => {
            absolute(&path)?;
            let parent = resolve_real_location(
                path.parent()
                    .ok_or_else(|| io::Error::other("a copied file must have a parent"))?,
            )
            .await?;
            if root.as_ref().is_some_and(|root| !parent.starts_with(root)) {
                return Err(io::Error::other("A patch path leaves the checkout."));
            }
            let copied = tokio::task::spawn_blocking(move || {
                let copies = CopyStore::open(&session_storage_folder(&data, &session))?;
                copies.keep_file_copy(&path).map_err(io::Error::other)
            })
            .await??;
            stream.reply(&(parent, copied)).await
        }
        Work::Restore {
            checkout,
            destination,
            is_fork,
        } => {
            absolute(&checkout)?;
            absolute(&destination)?;
            let plan: FilePlan = stream.read_reply().await?;
            let restored = tokio::task::spawn_blocking(move || {
                let source = real_path(&checkout)?;
                let target = real_path(&destination)?;
                Ok::<_, io::Error>(plan.restore(&data, &source, &target, is_fork))
            })
            .await??;
            stream.reply(&restored).await
        }
        Work::ListClones(session, names, now) => {
            let listing = tokio::task::spawn_blocking(move || {
                let mut listing = SessionListing::default();
                orphans::list_volumes(session, &names, now, &mut listing);
                listing
            })
            .await?;
            stream.reply(&listing).await
        }
        Work::RemoveClones(session, names, candidates) => {
            let removal = tokio::task::spawn_blocking(move || {
                orphans::remove_clones(session, &names, candidates)
            })
            .await??;
            stream.reply(&removal).await
        }
        Work::ReadVolume(folder) => {
            let state =
                tokio::task::spawn_blocking(move || read_volume_folder_state(&folder)).await??;
            stream.reply(&state).await
        }
        Work::RemoveVolume(folder) => {
            let removal =
                tokio::task::spawn_blocking(move || remove_volume_folder(&folder)).await??;
            stream.reply(&removal).await
        }
        Work::AfterImages => {
            let (source, paths) = stream.read_reply().await?;
            let images = checked_images(git, source, paths).await?;
            stream.reply(&images).await
        }
        Work::Inspect => {
            let input: Inspection = stream.read_reply().await?;
            let source = input.source.clone();
            let report = source
                .read_checked(git, async {
                    tokio::task::spawn_blocking(move || input.read()).await?
                })
                .await?;
            stream.reply(&report).await
        }
        Work::Take(session) => {
            let (folders, update): (Vec<VolumeFolder>, ShadowUpdate) = stream.read_reply().await?;
            let source = update.source.clone();
            let rows = source
                .read_checked(git, async {
                    tokio::task::spawn_blocking(move || {
                        let folder = session_storage_folder(&data, &session);
                        let mut places = ShadowPlaces::open(&folder, session, folders)?;
                        Ok::<_, io::Error>(update.take(&mut places))
                    })
                    .await?
                })
                .await?;
            stream.reply(&rows).await
        }
        Work::Reclaim {
            session,
            folders,
            unused,
        } => {
            tokio::task::spawn_blocking(move || {
                let places =
                    ShadowPlaces::open(&session_storage_folder(&data, &session), session, folders)?;
                super::command_windows::large::reclaim(&places, &unused);
                Ok::<_, io::Error>(())
            })
            .await??;
            stream.reply(&()).await
        }
    }
}
