//! Snapshots run in the checkout's distribution. The owner folder is relative to the
//! daemon's private data mount. No Windows file API sees a Linux repository path.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};

use super::capture::{CheckoutCaptureInput, GitFloorReports};
use super::capture_folder::carry::CaptureCarry;
use super::capture_folder::{CaptureFolder, plain_capture_folder};
use super::capture_steps::joined;
use super::command_capture::CommandCaptureService;
use super::command_capture::evidence::FileEvidence;
use super::diagnostics::TurnSnapshotRetentionSkipReason;
use super::folder_work::OwnerFolderWork;
use super::refs::RunSnapshotPoint;
use super::repack::{
    CaptureFolderPass, CaptureFolderSweep, CapturePacking, CapturedCommit, PackingError,
    SweepPoints,
};
use super::retention::RunContextKey;
use super::service::TurnSnapshotCaptureInput;
use super::service::prune::{TurnSnapshotPruneFailure, TurnSnapshotPruneOutcome};
use super::service::recovery::TurnComparison;
use super::source::CheckoutSource;
use super::uncommitted_work::{RestoreTarget, TreeRunCaptures, put_back_uncommitted_work};
use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work, distribution_place, mounted, require_absolute};

static RECORDER: OnceLock<CommandCaptureService> = OnceLock::new();

/// The work done under a checkout reservation.
#[derive(Serialize, Deserialize)]
pub(crate) enum Capture {
    /// Capture when a session first sees this lineage.
    Start,
    /// Commit the files at the end of a turn.
    Write(RunSnapshotPoint),
    /// Capture and pack the current tree without making a ref.
    Tree(WorkflowRunId),
    /// Compare the files to a previous turn or the session start.
    Compare(RunSnapshotPoint, TurnComparison),
    /// Copy a prefix into a new, independently bound owner.
    Fork(Box<CheckoutCaptureInput>, super::service::fork::ForkBatch),
    /// Capture before or after one command.
    Command(Option<(GitObjectId, Box<FileEvidence>)>, Vec<PathBuf>),
}

/// The owner's relative storage path and the repository whose objects it borrows.
#[derive(Serialize, Deserialize)]
pub(crate) struct Location {
    owner: PathBuf,
    common: Option<PathBuf>,
    lineage: RepoMountId,
}

impl Location {
    /// A plain checkout uses its own capture folder as its common Git folder.
    pub(super) fn new(
        git: &GitRunner,
        owner: &Path,
        common: &Path,
        lineage: RepoMountId,
    ) -> io::Result<Self> {
        Ok(Self {
            owner: wsl::data_relative(git.spawner(), owner)?,
            common: (common != plain_capture_folder(owner, lineage)).then(|| common.into()),
            lineage,
        })
    }

    fn folders(self, data: &Path) -> io::Result<(PathBuf, PathBuf, RepoMountId)> {
        let owner = mounted(data, &self.owner)?;
        let common = self
            .common
            .unwrap_or_else(|| plain_capture_folder(&owner, self.lineage));
        require_absolute(&common)?;
        Ok((owner, common, self.lineage))
    }
}

/// Work sent to the private snapshot service.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Compare with a previously bound source on the checkout's disk.
    Verify,
    /// Recheck the registered endpoints for bytes already held by Review.
    CheckSelection,
    /// Admission evidence collected on the checkout's own filesystem.
    Identify {
        /// Working directory the run will use, possibly below the checkout root.
        execution: PathBuf,
        /// Root of the tree selected for capture.
        checkout: PathBuf,
        /// Shared Git directory, absent for a plain folder.
        common: Option<PathBuf>,
    },
    /// Move one owner's captures under the guest's packing locks.
    Relocate(PathBuf, Box<CaptureCarry>),
    /// Drop the removed owner's in-memory packing state.
    ForgetOwner(PathBuf),
    /// One capture of the supplied checkout.
    Capture(Box<CheckoutCaptureInput>, Capture),
    /// A pack runs after the caller has recorded the snapshot.
    Pack(Box<CapturedCommit>),
    /// An existing capture folder, if present.
    Open(Location),
    /// List, mark and delete an ended run's refs under one owner hold.
    Prune(Location),
    /// The work of one capture folder's maintenance pass.
    Sweep(Location),
    /// A rebuilt worktree's files excluded from the fresh checkout.
    Recover {
        /// Rebuilt checkout with its expected registration, branch and commit.
        target: Box<RestoreTarget>,
        /// Candidate snapshots grouped by their original owner and mount lineage.
        captures: Vec<TreeRunCaptures>,
    },
}

// Only the private disk operation crosses the stream. Keep the skip reason
// and the original cause even when Git fails inside the guest.
type PruneReply = Result<Vec<String>, (TurnSnapshotRetentionSkipReason, Option<String>)>;

/// The changing inputs to a sweep. Large ref tables travel in the stream body.
#[derive(Serialize, Deserialize)]
struct Pass {
    last: Option<CaptureFolderPass>,
    points: SweepPoints,
    read_at: SystemTime,
}

/// Runs an operation with one answer on a private stream.
pub(super) async fn request<T: DeserializeOwned>(
    git: &GitRunner,
    distribution: &WslPlace,
    task: Task,
) -> io::Result<T> {
    wsl::request(git.spawner(), distribution, &Request(Work::Snapshot(task))).await
}

/// Send the original facts in a typed frame, preserving wide file identifiers.
pub(super) async fn verify(
    git: &GitRunner,
    distribution: &WslPlace,
    source: &CheckoutSource,
    task: Task,
) -> io::Result<()> {
    let selection = matches!(task, Task::CheckSelection);
    let transfer = async {
        let mut stream = git
            .guest_stream(distribution, &Request(Work::Snapshot(task)))
            .await?;
        stream.reply(source).await?;
        stream.read_reply().await
    };
    if selection {
        tokio::time::timeout(wsl::CALL_DEADLINE, transfer).await?
    } else {
        transfer.await
    }
}

impl CommandCaptureService {
    /// Serializes with checkout setup on Windows, then with other captures on the distribution.
    pub(super) async fn request_capture<T: DeserializeOwned + Send + 'static>(
        &self,
        distribution: &WslPlace,
        input: &CheckoutCaptureInput,
        operation: Capture,
    ) -> io::Result<T> {
        self.packing.carries().wait(input.lineage_id).await?;
        let mut checkout = input.clone();
        checkout.owner_folder = wsl::data_relative(self.git.spawner(), &checkout.owner_folder)?;
        let place = Place::Wsl(distribution.clone());
        let key = folder_key(&self.git, Some(&place), &checkout.source.checkout_root).await?;
        let _hold = self.checkout_lock.acquire(key).await;
        let owner = checkout.owner_folder.clone();
        let task = Task::Capture(Box::new(checkout), operation);
        wsl::write_request(
            self.git.spawner(),
            distribution,
            &owner,
            &Request(Work::Snapshot(task)),
            None::<&()>,
            wsl::WritePolicy::AllowBoot,
        )
        .await
    }
}

impl CapturePacking {
    /// Forgets a retired owner's capture state under the caller's purge hold. A session can
    /// have used more than one live distribution. A disconnected guest loses its own state.
    /// Report a missed cache eviction without masking the result of removal.
    pub async fn forget_owner(&self, owner: &Path) {
        self.forget_local_owner(owner);
        let spawner = self.spawner();
        let guests = wsl::running_distributions(spawner).borrow().clone();
        if guests.is_empty() {
            return;
        }
        let relative = match wsl::data_relative(spawner, owner) {
            Ok(relative) => relative,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the removed capture owner could not be located on the guest"
                );
                return;
            }
        };
        let request = Request(Work::Snapshot(Task::ForgetOwner(relative)));
        let replies = futures::future::join_all(
            guests
                .iter()
                .map(|guest| wsl::request_if_running::<()>(spawner, guest, &request)),
        )
        .await;
        for reply in replies {
            if let Err(error) = reply {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the guest did not confirm forgetting a removed capture owner"
                );
            }
        }
    }

    /// Locates the capture folder on the same disk and with the same naming rules as its writer.
    pub(super) async fn existing(
        &self,
        place: Option<&Place>,
        owner: &Path,
        common: &Path,
        lineage: RepoMountId,
    ) -> io::Result<Option<CaptureFolder>> {
        if let Some(distribution) = distribution_place(place) {
            let open = async |common: &Path| {
                request(
                    self.git(),
                    distribution,
                    Task::Open(Location::new(self.git(), owner, common, lineage)?),
                )
                .await
            };
            let common = self.carries().settled(lineage, owner, common).await?;
            let folder: Option<CaptureFolder> = open(&common).await?;
            if folder.is_none() {
                let moved = self.carries().settled(lineage, owner, &common).await?;
                if moved != common {
                    return open(&moved).await;
                }
            }
            return Ok(folder);
        }
        CaptureFolder::open_existing(self, owner, common, lineage).await
    }

    /// Preserve the owner's write receipt through the guest's complete ref
    /// transaction, including a caller timeout or disconnected reply.
    pub(super) async fn prune_in(
        &self,
        distribution: &WslPlace,
        owner: StoredTree,
        common: &Path,
        lineage: RepoMountId,
        run: RunContextKey,
    ) -> io::Result<TurnSnapshotPruneOutcome> {
        let common = self
            .carries()
            .settled(lineage, owner.path(), common)
            .await?;
        let location = Location::new(self.git(), owner.path(), &common, lineage)?;
        let relative = location.owner.clone();
        let work = self.folder_work().clone();
        let reply: PruneReply = wsl::write_with_checks(
            self.spawner(),
            distribution,
            &relative,
            &Request(Work::Snapshot(Task::Prune(location))),
            (&run, None),
            wsl::WritePolicy::AllowBoot,
            move |()| confirm_owner(work.clone(), owner.clone()),
        )
        .await?;
        Ok(match reply {
            Ok(deleted_refs) => TurnSnapshotPruneOutcome::Pruned { deleted_refs },
            Err((reason, cause)) => TurnSnapshotPruneOutcome::Skipped {
                reason,
                cause: cause.map(TurnSnapshotPruneFailure::Guest),
            },
        })
    }

    /// Packs this owner's captures and recorded points on their repository's disk. A missing
    /// capture folder or repository is left alone. An idle pass can reuse the prior count when
    /// refs, recorded points and object folders are unchanged. Each pass clears old temporary
    /// files, and a pending retry or reclaim always prevents a skip. Reclaim keeps the owner's
    /// refs, recorded points and indexes. Any failure discards the pass for the next sweep.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one fact of the pass the caller holds"
    )]
    pub async fn sweep_capture_folder(
        &self,
        place: Option<&Place>,
        owner: &StoredTree,
        common_folder: &Path,
        lineage_id: RepoMountId,
        last_pass: Option<&CaptureFolderPass>,
        recorded: SweepPoints,
        read_at: SystemTime,
    ) -> Result<CaptureFolderSweep, PackingError> {
        if !owner.is_present() {
            return Ok(CaptureFolderSweep::Absent);
        }
        let Some(distribution) = distribution_place(place) else {
            return self
                .sweep_here(
                    place,
                    owner,
                    common_folder,
                    lineage_id,
                    last_pass,
                    recorded,
                    read_at,
                    None,
                )
                .await;
        };
        let settled = self
            .carries()
            .settled(lineage_id, owner.path(), common_folder)
            .await
            .map_err(PackingError::Folder)?;
        let location = Location::new(self.git(), owner.path(), &settled, lineage_id)
            .map_err(PackingError::Folder)?;
        let pass = Pass {
            last: last_pass.filter(|_| settled == common_folder).cloned(),
            points: recorded,
            read_at,
        };
        let relative = location.owner.clone();
        let work = self.folder_work().clone();
        let owner = owner.clone();
        wsl::write_with_checks(
            self.spawner(),
            distribution,
            &relative,
            &Request(Work::Snapshot(Task::Sweep(location))),
            (&pass, None),
            wsl::WritePolicy::RunningOnly,
            move |()| confirm_owner(work.clone(), owner.clone()),
        )
        .await
        .map_err(PackingError::Folder)
    }
}

// Recheck the selection made before settling a carry and contacting the guest.
async fn confirm_owner(work: OwnerFolderWork, owner: StoredTree) -> bool {
    match joined(work.run_blocking(move || owner.verify()).await) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "could not verify the original snapshot owner for guest maintenance"
            );
            false
        }
    }
}

async fn guest_root(git: &GitRunner) -> io::Result<(RemovalRoot, wsl::GuestFolders)> {
    let folders = wsl::guest_folders(git.spawner())?.clone();
    tokio::task::spawn_blocking(move || {
        folders.verify()?;
        let root = RemovalRoot::open(&folders.mounted_data)?;
        folders.verify()?;
        Ok((root, folders))
    })
    .await?
}

// Both peers hold their selections when the host verifies the original owner.
// A refusal ends the receipt before any guest mutation can begin.
async fn host_confirmed(stream: &mut WslStream) -> io::Result<bool> {
    let allowed = tokio::time::timeout(wsl::CALL_DEADLINE, async {
        stream.reply(&wsl::WriteStep::<(), ()>::Check(())).await?;
        stream.read_reply::<bool>().await
    })
    .await??;
    if !allowed {
        stream
            .finish_write::<(), ()>(Err(io::Error::other(
                "the host did not confirm the original snapshot owner",
            )))
            .await?;
    }
    Ok(allowed)
}

/// Runs the distribution's capture, read or maintenance request using one set of folder locks.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    if matches!(task, Task::ForgetOwner(_)) && RECORDER.get().is_none() {
        return stream.reply(&()).await;
    }
    let recorder = RECORDER.get_or_init(|| {
        let floor = Arc::new(GitFloorReports::default());
        let packing = Arc::new(CapturePacking::new(git.clone(), Arc::clone(&floor)));
        CommandCaptureService::new(git.clone(), Arc::new(KeyedLock::new()), packing, floor)
    });
    let data = &wsl::guest_folders(git.spawner())?.mounted_data;
    match task {
        Task::Verify | Task::CheckSelection => {
            let source: CheckoutSource = stream.read_reply().await?;
            if matches!(task, Task::CheckSelection) {
                source.require_selection_here().await?;
            } else {
                source.verify_bound(git, None).await?;
            }
            stream.reply(&()).await
        }
        Task::Identify {
            execution,
            checkout,
            common,
        } => {
            require_absolute(&execution)?;
            require_absolute(&checkout)?;
            if let Some(common) = &common {
                require_absolute(common)?;
            }
            let identity = super::source::CheckoutIdentity::sample_here(
                git,
                &execution,
                &checkout,
                common.as_deref(),
            )
            .await?;
            stream.reply(&identity).await
        }
        Task::Relocate(relative, carry) => {
            let owner = mounted(data, &relative)?;
            require_absolute(carry.moved_to())?;
            carry.relocate_here(&recorder.packing, &owner).await?;
            stream.reply(&()).await
        }
        Task::ForgetOwner(relative) => {
            recorder
                .packing
                .forget_local_owner(&mounted(data, &relative)?);
            stream.reply(&()).await
        }
        Task::Capture(input, operation) => {
            let mut checkout = *input;
            checkout.owner_folder = mounted(data, &checkout.owner_folder)?;
            require_absolute(&checkout.source.execution_root)?;
            require_absolute(&checkout.source.checkout_root)?;
            if let Some(common) = checkout.source.common() {
                require_absolute(common)?;
            }
            match operation {
                Capture::Start => {
                    let (bound, pack) = recorder.capture_session_start(None, &checkout).await?;
                    stream
                        .reply(&(bound.map_err(|error| error.to_string()), pack))
                        .await
                }
                Capture::Write(point) => {
                    let written = recorder
                        .write_turn_snapshot(None, &TurnSnapshotCaptureInput { checkout, point })
                        .await;
                    stream
                        .reply(&(written.outcome, written.pack.map(|pack| pack.captured)))
                        .await
                }
                Capture::Tree(id) => {
                    stream
                        .reply(&recorder.capture_checkout_tree(None, id, &checkout).await)
                        .await
                }
                Capture::Fork(mut source, batch) => {
                    require_absolute(&source.source.execution_root)?;
                    require_absolute(&source.source.checkout_root)?;
                    source.owner_folder = mounted(data, &source.owner_folder)?;
                    let turns = recorder
                        .copy_captures(None, &source, &checkout, &batch)
                        .await?;
                    stream.reply(&turns).await
                }
                Capture::Command(before, shadows) => {
                    let before = before.as_ref().map(|(tree, files)| (tree, files.as_ref()));
                    stream
                        .reply(&recorder.capture(None, &checkout, before, shadows).await)
                        .await
                }
                Capture::Compare(point, comparison) => {
                    let changes = recorder
                        .read_turn_changes(
                            None,
                            &TurnSnapshotCaptureInput { checkout, point },
                            comparison,
                        )
                        .await
                        .map_err(io::Error::other)?;
                    stream.reply(&changes).await
                }
            }
        }
        Task::Pack(commit) => {
            stream
                .reply(&recorder.packing.pack_here(None, &commit).await)
                .await
        }
        Task::Open(location) => {
            let (owner, common, lineage) = location.folders(data)?;
            stream
                .reply(
                    &CaptureFolder::open_existing(&recorder.packing, &owner, &common, lineage)
                        .await?,
                )
                .await
        }
        Task::Prune(location) => {
            let run: RunContextKey = stream.read_reply().await?;
            let (owner, common, lineage) = location.folders(data)?;
            let (root, guest) = guest_root(git).await?;
            let held = recorder.packing.hold_owner_folders(&root, &owner).await?;
            if !host_confirmed(&mut stream).await? {
                return Ok(());
            }
            let result = recorder
                .packing
                .prune_here(&held, &common, lineage, run, Some(guest))
                .await;
            let reply: PruneReply = match result {
                TurnSnapshotPruneOutcome::Pruned { deleted_refs } => Ok(deleted_refs),
                TurnSnapshotPruneOutcome::Skipped { reason, cause } => {
                    Err((reason, cause.map(|failure| describe_error(&failure))))
                }
            };
            stream.finish_write::<(), _>(Ok(reply)).await
        }
        Task::Sweep(location) => {
            let (owner, common, lineage) = location.folders(data)?;
            let pass: Pass = stream.read_reply().await?;
            let (root, guest) = guest_root(git).await?;
            let owner = joined(
                recorder
                    .packing
                    .folder_work()
                    .run_blocking(move || root.select(&owner))
                    .await,
            )?;
            if !host_confirmed(&mut stream).await? {
                return Ok(());
            }
            let result = recorder
                .packing
                .sweep_here(
                    None,
                    &owner,
                    &common,
                    lineage,
                    pass.last.as_ref(),
                    pass.points,
                    pass.read_at,
                    Some(guest),
                )
                .await
                .map_err(io::Error::other);
            stream.finish_write::<(), _>(result).await
        }
        Task::Recover {
            target,
            mut captures,
        } => {
            require_absolute(&target.tree)?;
            for capture in &mut captures {
                capture.owner_folder = mounted(data, &capture.owner_folder)?;
            }
            let recovered =
                put_back_uncommitted_work(git, None, &recorder.packing, &target, &captures)
                    .await
                    .map_err(io::Error::other)?;
            stream.reply(&recovered).await
        }
    }
}

/// An unread listing entry keeps its cause as text across the service boundary.
pub(super) mod read_failure {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::io;

    pub(in crate::git::turn_snapshot) fn serialize<S: Serializer>(
        error: &io::Error,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_str(error)
    }

    pub(in crate::git::turn_snapshot) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<io::Error, D::Error> {
        String::deserialize(deserializer).map(io::Error::other)
    }
}
