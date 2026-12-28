//! File-tool copies and checkpoint restores on the distribution's own checkout. Only the
//! Windows service takes database locks or records which checkpoint names the files.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, Operation, WriteStep, WslStream};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::fork::ForkRestore;
use sidekicks_workspace::wsl::distribution_place;

use super::after_images::{AfterImage, checked_images};
use super::command_windows::inspection::{Inspection, Report};
use super::command_windows::large::{ShadowUpdate, UpdatedShadows, register_volume};
use super::copies::{CopyStore, FileCopyOutcome};
use super::fork::originals::{CloneOriginal, Reservations};
use super::put_back::PutBackError;
use super::put_back::continuity::LinkCheck;
use super::put_back::progress::{Batch, Change, Reporter};
use super::restore_cuts::FilesPutBack;
use super::shadows::{CaptureRoot, ShadowPlaces};
use super::store::files::FilePlan;
use super::store::shadows::{Shadow, VolumeFolder};
use super::sweep::orphans::{self, KeptNames, OrphanCandidate, SessionListing, SessionRemoval};
use super::volume_folders::{VolumeFolderRemoval, remove_volume_folder};

/// Checkpoint operations on a private distribution stream.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct Request(Work);

impl Operation for Request {
    const SERVICE: &'static str = "checkpoints";
}

#[derive(Serialize, Deserialize)]
enum Work {
    Keep(SessionId),
    CompareLinks,
    Prepare,
    Apply,
    RestoreFork,
    Inspect,
    AfterImages,
    ListClones(SessionId, KeptNames, SystemTime),
    RemoveClones(SessionId, KeptNames, Vec<OrphanCandidate>),
    RemoveVolume(VolumeFolder),
    Take(SessionId),
    CloneOriginal(SessionId),
    Reclaim {
        session: SessionId,
        folders: Vec<VolumeFolder>,
        unused: Vec<Shadow>,
    },
}

impl CopyStore {
    /// Captures the parent and file at the same place. Hold the session's copies lock through
    /// recording the result. The guest checks the full path beneath the admitted root.
    pub async fn keep_in_distribution(
        spawner: &Spawner,
        distribution: &WslPlace,
        session: SessionId,
        path: &Path,
        source: &CheckoutSource,
    ) -> io::Result<(PathBuf, FileCopyOutcome)> {
        wsl::write_request(
            spawner,
            distribution,
            &session_storage_folder(Path::new(""), &session),
            &Request(Work::Keep(session)),
            Some(&(source, path)),
            wsl::WritePolicy::AllowBoot,
        )
        .await
    }
}

/// Removes only the recorded volume's own folder, using the original distribution for a purge.
pub async fn remove_volume_folder_in(
    spawner: &Spawner,
    folder: &VolumeFolder,
) -> io::Result<VolumeFolderRemoval> {
    if let Some(distribution) = distribution_place(folder.place.as_ref()) {
        // An unavailable distribution can turn this row into a deferred delete.
        // Bind it to its recorded owner before that becomes possible.
        check_guest_path(folder, folder.session_id)?;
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
    writer: Arc<DatabaseWriter>,
    folders: Vec<VolumeFolder>,
    update: ShadowUpdate,
) -> io::Result<UpdatedShadows> {
    wsl::write_with_checks(
        git.spawner(),
        place,
        &session_storage_folder(Path::new(""), &session),
        &Request(Work::Take(session)),
        (&(folders, update), None),
        wsl::WritePolicy::AllowBoot,
        move |folder: VolumeFolder| {
            let writer = Arc::clone(&writer);
            async move {
                // Ownership, volume and placement are checked on the guest. Bind
                // the proposal to this stream's session without parsing it as a host path.
                if folder.place.is_some() || check_guest_path(&folder, session).is_err() {
                    return false;
                }
                register_volume(&writer, session, &folder).await
            }
        },
    )
    .await
}

/// Clone from the parent's saved version in the same distribution. Registration
/// belongs to the unpublished fork until its birth transaction takes ownership.
pub(super) async fn clone_original(
    git: &GitRunner,
    place: &WslPlace,
    session: SessionId,
    folders: Vec<VolumeFolder>,
    original: CloneOriginal,
    pending: Reservations,
) -> io::Result<Shadow> {
    wsl::write_with_checks(
        git.spawner(),
        place,
        &session_storage_folder(Path::new(""), &session),
        &Request(Work::CloneOriginal(session)),
        (&(folders, original), None),
        wsl::WritePolicy::AllowBoot,
        move |folder: VolumeFolder| {
            let pending = pending.clone();
            async move {
                check_guest_path(&folder, session).is_ok() && pending.register(folder).await
            }
        },
    )
    .await
}

/// Removes clones left unnamed by the committed delete without waking a sleeping distribution.
pub(super) async fn reclaim(
    git: &GitRunner,
    place: &WslPlace,
    session: SessionId,
    folders: Vec<VolumeFolder>,
    unused: Vec<Shadow>,
) -> io::Result<()> {
    wsl::write_request(
        git.spawner(),
        place,
        &session_storage_folder(Path::new(""), &session),
        &Request(Work::Reclaim {
            session,
            folders,
            unused,
        }),
        None::<&()>,
        wsl::WritePolicy::RunningOnly,
    )
    .await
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

/// Check intermediate clones for an explicit restore preview or fork request.
pub(super) async fn compare_links(
    git: &GitRunner,
    place: &WslPlace,
    check: &LinkCheck,
) -> io::Result<Vec<bool>> {
    let mut stream = wsl::open(git.spawner(), place, &Request(Work::CompareLinks)).await?;
    tokio::time::timeout(wsl::CALL_DEADLINE, async {
        stream.reply(check).await?;
        stream.read_reply().await
    })
    .await?
}

/// Read the entire proposal on the recorded disk before admitting a cut.
pub(super) async fn prepare(
    git: &GitRunner,
    place: &WslPlace,
    plan: &FilePlan,
) -> io::Result<Batch> {
    let owner = session_storage_folder(Path::new(""), &plan.session_id);
    wsl::confirm_writes(git.spawner(), Some(&owner)).await?;
    wsl::write_request(
        git.spawner(),
        place,
        &owner,
        &Request(Work::Prepare),
        Some(plan),
        wsl::WritePolicy::Prepare,
    )
    .await
}

/// A timed-out guest may still be writing. Settle it before examining any receipt.
pub(super) async fn apply(
    git: &GitRunner,
    place: &WslPlace,
    plan: &FilePlan,
    batch: &Batch,
    reporter: Reporter,
) -> Result<Vec<String>, PutBackError> {
    let owner = session_storage_folder(Path::new(""), &plan.session_id);
    wsl::confirm_writes(git.spawner(), Some(&owner))
        .await
        .map_err(PutBackError::Unconfirmed)?;
    let reply: io::Result<Result<Vec<String>, String>> = wsl::write_with_checks(
        git.spawner(),
        place,
        &owner,
        &Request(Work::Apply),
        (&(plan, batch), None),
        wsl::WritePolicy::Publish,
        move |change: Change| reporter.clone().confirm(change),
    )
    .await;
    match reply {
        Ok(Ok(failures)) => Ok(failures),
        Ok(Err(error)) => Err(io::Error::other(error).into()),
        Err(error) => {
            wsl::confirm_writes(git.spawner(), Some(&owner))
                .await
                .map_err(PutBackError::Unconfirmed)?;
            Err(PutBackError::InterruptedReply(error))
        }
    }
}

/// A fork targets a new worktree and has no session restore receipt.
pub(super) async fn restore_fork(
    git: &GitRunner,
    place: &WslPlace,
    plan: &FilePlan,
    fork: ForkRestore,
) -> io::Result<FilesPutBack> {
    wsl::write_request(
        git.spawner(),
        place,
        &session_storage_folder(Path::new(""), &plan.session_id),
        &Request(Work::RestoreFork),
        Some(&(plan, fork)),
        wsl::WritePolicy::Publish,
    )
    .await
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

fn check_guest_path(folder: &VolumeFolder, session: SessionId) -> io::Result<()> {
    let path = folder.folder.as_str();
    if folder.session_id != session
        || !PathRules::Posix.is_absolute(path)
        || path.rsplit('/').next() != Some(session.text().as_str())
        || path.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

// The blocking worker keeps both the open file and the stream across registration.
// A missing acknowledgement makes the stream unusable. Never apply a late answer
// to a different folder, or let a partial frame precede a completion reply.
async fn take_on_volume<T: Serialize + Send + Sync + 'static>(
    git: &GitRunner,
    mut stream: WslStream,
    data: CaptureRoot,
    source: CheckoutSource,
    take: impl FnOnce(CaptureRoot, &mut dyn FnMut(&VolumeFolder) -> io::Result<bool>) -> io::Result<T>
    + Send
    + 'static,
) -> io::Result<()> {
    let mut reply = None;
    let selected = data.clone();
    let rows = source
        .read_checked(git, async {
            let (stream, rows) = tokio::task::spawn_blocking(move || {
                let result = take(selected, &mut |folder| {
                    tokio::runtime::Handle::current().block_on(async {
                        tokio::time::timeout(wsl::CALL_DEADLINE, async {
                            stream.reply(&WriteStep::<_, T>::Check(folder)).await?;
                            stream.read_reply::<bool>().await
                        })
                        .await?
                    })
                })?;
                Ok::<_, io::Error>((stream, result))
            })
            .await??;
            reply = Some(stream);
            Ok(rows)
        })
        .await;
    let Some(mut stream) = reply else {
        return rows.map(drop);
    };
    // A registration check may already have sent a frame. On a lost
    // mount still send a complete failure, so the host can settle the write.
    let rows = match rows {
        Ok(rows) => tokio::task::spawn_blocking(move || data.verify().map(|()| rows))
            .await
            .map_err(io::Error::other)
            .flatten(),
        Err(error) => Err(error),
    };
    stream.finish_write::<VolumeFolder, _>(rows).await
}

/// Runs the filesystem half of a checkpoint operation on the distribution's disk.
pub async fn serve(
    git: &GitRunner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request(work) = serde_json::from_value(arguments)?;
    let data = CaptureRoot::Mounted(wsl::guest_folders(git.spawner())?.clone());
    match work {
        Work::Keep(session) => {
            let (source, path): (CheckoutSource, PathBuf) = stream.read_reply().await?;
            absolute(&path)?;
            let copied = tokio::task::spawn_blocking(move || {
                let copies = CopyStore::open_at(data, session)?;
                copies
                    .keep_file_copy(&source, &path)
                    .map_err(io::Error::other)
            })
            .await??;
            stream.reply(&copied).await
        }
        Work::CompareLinks => {
            let check: LinkCheck = stream.read_reply().await?;
            let checked = tokio::task::spawn_blocking(move || check.read(&data)).await??;
            stream.reply(&checked).await
        }
        Work::Prepare => {
            let plan: FilePlan = stream.read_reply().await?;
            let batch = plan
                .preflight(git, data, &OwnerFolderWork::default())
                .await
                .map_err(io::Error::other)?;
            stream.reply(&batch).await
        }
        Work::Apply => {
            let (mut plan, mut batch): (FilePlan, Batch) = stream.read_publication().await?;
            let work = OwnerFolderWork::default();
            if let Err(error) = plan.verify_pending(git, &batch, &work).await {
                return stream
                    .finish_write::<Change, Result<Vec<String>, String>>(Ok(Err(error.to_string())))
                    .await;
            }
            let git = git.clone();
            let (mut stream, result) = work
                .run_blocking(move || {
                    let mut lost = false;
                    let mut unanswered = false;
                    let result = plan.publish(
                        &git,
                        &data,
                        None,
                        &mut batch,
                        Some(&mut |change| {
                            lost = true;
                            unanswered = true;
                            let allowed = tokio::runtime::Handle::current().block_on(async {
                                tokio::time::timeout(
                                    wsl::CALL_DEADLINE,
                                    stream.reply(
                                        &WriteStep::<_, Result<Vec<String>, String>>::Check(change),
                                    ),
                                )
                                .await??;
                                // A complete outbound check can still be followed
                                // by a terminal failure even if its answer is lost.
                                lost = false;
                                tokio::time::timeout(
                                    wsl::CALL_DEADLINE,
                                    stream.read_reply::<bool>(),
                                )
                                .await?
                            })?;
                            if !allowed {
                                return Err(io::ErrorKind::Interrupted.into());
                            }
                            unanswered = false;
                            Ok(())
                        }),
                    );
                    // A lost check may have written only part of a frame.
                    if lost {
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                    // The host may have persisted this step even when a late
                    // answer was negative. Report an interrupted exchange so
                    // the holder reconciles the durable path before release.
                    let reply = if unanswered {
                        result.map(Ok)
                    } else {
                        Ok(result.map_err(|error| error.to_string()))
                    };
                    Ok::<_, io::Error>((stream, reply))
                })
                .await??;
            stream.finish_write::<Change, _>(result).await
        }
        Work::RestoreFork => {
            let (plan, fork): (FilePlan, ForkRestore) = stream.read_publication().await?;
            let restored = plan
                .restore_fork(git, data, fork, &OwnerFolderWork::default())
                .await
                .map_err(io::Error::other)?;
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
                    tokio::task::spawn_blocking(move || input.read(&data)).await?
                })
                .await?;
            stream.reply(&report).await
        }
        Work::Take(session) => {
            let (folders, update): (Vec<VolumeFolder>, ShadowUpdate) = stream.read_reply().await?;
            take_on_volume(
                git,
                stream,
                data,
                update.source.clone(),
                move |data, register| {
                    let mut places = ShadowPlaces::open_at(data, session, folders)?;
                    update.take(&mut places, register)
                },
            )
            .await
        }
        Work::CloneOriginal(session) => {
            let (folders, original): (Vec<VolumeFolder>, CloneOriginal) =
                stream.read_reply().await?;
            take_on_volume(
                git,
                stream,
                data,
                original.checkout.clone(),
                move |data, register| original.take(&data, session, folders, register),
            )
            .await
        }
        Work::Reclaim {
            session,
            folders,
            unused,
        } => {
            tokio::task::spawn_blocking(move || {
                let places = ShadowPlaces::open_at(data.clone(), session, folders)?;
                super::command_windows::large::reclaim(&places, &unused)?;
                data.verify()
            })
            .await??;
            stream.reply(&()).await
        }
    }
}
