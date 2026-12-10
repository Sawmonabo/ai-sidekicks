//! A repository mount's health as every surface reads it, and the re-probe that tells each session
//! on a mount when that health changed.
//!
//! - A probe reads the root's reachability, then, when the root is reachable and the mount carries
//!   an identity anchor, asks git which repository's top level the root is. Only git's own answer
//!   that the root is no repository's top level reads `notARepository`; a git that could not
//!   answer is no verdict, which the re-probe logs, keeping the verdict each session last heard.
//! - Health is never stored. The re-probe keeps, in memory, the verdict each session on a mount
//!   last heard; a session it has not yet told holds what its log last said
//!   (`repoMount.health.changed`), `healthy` when the log says nothing, so a change while the
//!   daemon was down still reaches it. A send that fails leaves that session's verdict where it
//!   was, so the next pass sends it again.
//! - A verdict also says what holds a moved repository's captures while its carry cannot be made,
//!   so the hold and its end reach each session on the mount as a health change; a cause or folder
//!   an opener's ask finds changed is told at once with the health the last pass read (see
//!   `hold_change`).
//! - A mount a re-attach or a move made owes its first verdict, naming the mount it replaced, to
//!   each session on it until every one has it (see `first_verdict`).
//! - Mounts are probed as many at once as the machine has processors, one pass per mount at a
//!   time; every call that arrives during a mount's pass is served by the one pass after it.
//! - A probe's file reads are held to the bounded read's ceiling: a root that does not open in
//!   time, or whose resolve then gets no answer in time, reads `unreachable`.
//! - Each probe is bounded by the git runner's bound. A probe that runs out of time reads
//!   `unreachable` at the service's start, so a mount that hangs is never left on the assumed
//!   `healthy`, and leaves the verdict unchanged on a re-probe. A probe that ran out of time keeps
//!   running, and the mount's next pass waits on it rather than start another beside it.
//! - The stop ends every pass at once and nothing is sent after it.
//! - A project mount that reads `healthy` with no first commit recorded, attached before one was
//!   kept or while its repository had none, records it the first time its repository has one, so
//!   a later move can know the repository wherever its folder goes.
//! - The projects list reads each project's folder from the health a mount's last pass read, and
//!   is told when a pass finds the folder gone or back (see `project_folder`).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, Row, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::folders::RepoMountRootResolutionReason;
use sidekicks_contracts::repo::mount::{
    CapturesHeld, RepoMountHealth, RepoMountId, RepoMountState, WorkspaceState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::processor_bound::map_with_processor_bound;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{optional_text_column, place_column, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::{SessionEventEmitError, SessionEventLinkage};
use tokio::sync::broadcast;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use self::first_verdict::REPLACED_REPO_MOUNT_METADATA_PATH;
use self::verdict::{MountVerdict, read_logged_verdicts};
use crate::event_emitter::WorkspaceEventEmitter;
use crate::git::process::GIT_COMMAND_TIMEOUT;
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::projector::{
    FilesystemPathProbe, HealthProjectionError, RepoMountHealthRow, RepoMountIdentityObservation,
    compute_repo_mount_health,
};
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::RepoRootResolver;
use crate::row_guards::{
    CHECKOUT_ROOT_METADATA_PATH, COMMON_DIR_METADATA_PATH, ROOT_COMMIT_METADATA_PATH,
    probe_filesystem_path,
};
use crate::trust_envelope::{components_equal, is_contained_within};

pub(crate) mod current_verdict;
pub(crate) mod first_verdict;
mod hold_change;
mod project_folder;
mod verdict;

/// The statements the re-probe's reads keep prepared on each read connection.
pub const REPO_MOUNT_HEALTH_REPROBE_STATEMENT_CAPACITY: usize = 6;

// The folder changes kept for a slow projects list, past which it reads every project again.
const FOLDER_CHANGE_CAPACITY: usize = 64;

// What every attached-mount read selects, in the order `attached_mount_of` reads it.
static ATTACHED_MOUNT_COLUMNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, canonical_root, place, json_extract(metadata, '{COMMON_DIR_METADATA_PATH}'),
        json_extract(metadata, '{ROOT_COMMIT_METADATA_PATH}') IS NOT NULL,
        json_extract(metadata, '{REPLACED_REPO_MOUNT_METADATA_PATH}'), project_id
   FROM repo_mounts
  WHERE state = '{}'",
        <&'static str>::from(RepoMountState::Attached)
    )
});

// The first commit of an attached mount that recorded none, written only while it has none.
static RECORD_ROOT_COMMIT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_set(metadata, '{ROOT_COMMIT_METADATA_PATH}', @root_commit)
  WHERE id = @repo_mount_id AND state = '{}'
    AND json_extract(metadata, '{ROOT_COMMIT_METADATA_PATH}') IS NULL",
        <&'static str>::from(RepoMountState::Attached)
    )
});

static SELECT_ATTACHED_MOUNTS_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{} ORDER BY id", *ATTACHED_MOUNT_COLUMNS_SQL));

// Read at the pass, so a mount detached while its pass waited is skipped.
static SELECT_ATTACHED_MOUNT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{} AND id = @repo_mount_id", *ATTACHED_MOUNT_COLUMNS_SQL));

// The checkouts the live workspaces on attached mounts work in.
static SELECT_MOUNT_CHECKOUTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT workspace.repo_mount_id,
        json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}')
   FROM workspaces AS workspace
   JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
  WHERE mount.state = '{}' AND workspace.state <> '{}'
    AND json_extract(workspace.metadata, '{CHECKOUT_ROOT_METADATA_PATH}') IS NOT NULL",
        <&'static str>::from(RepoMountState::Attached),
        <&'static str>::from(WorkspaceState::Archived)
    )
});

static SELECT_SESSIONS_ON_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT session_id
   FROM workspaces
  WHERE repo_mount_id = @repo_mount_id AND state <> '{}' AND workflow_run_id IS NULL
  ORDER BY session_id",
        <&'static str>::from(WorkspaceState::Archived)
    )
});

/// Why a mount's health could not be read now.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MountHealthProbeError {
    /// git could not answer which repository the root holds, which is no verdict; the refusal
    /// keeps why.
    #[error("git could not answer for the repo mount's root")]
    GitUnanswered(#[source] RepoRefusal),
    /// The probe and the row did not belong together.
    #[error(transparent)]
    Projection(#[from] HealthProjectionError),
}

/// Probes the mount `mount_row` describes now, asking `resolver` for the root's repository when
/// the root is reachable and the mount carries an anchor; containment and equality are the trust
/// envelope's component comparisons. Fails with [`MountHealthProbeError::GitUnanswered`] when git
/// cannot answer, and with [`MountHealthProbeError::Projection`] when the probe and the row do not
/// belong together.
pub(crate) async fn probe_repo_mount_health(
    resolver: &RepoRootResolver,
    mount_row: &RepoMountHealthRow<'_>,
) -> Result<RepoMountHealth, MountHealthProbeError> {
    let probe = probe_filesystem_path(mount_row.canonical_root, mount_row.place).await;
    let Some(anchor) = mount_row.common_dir_anchor.filter(|_| probe.is_reachable) else {
        return Ok(compute_repo_mount_health(mount_row, &probe, None)?);
    };
    let identity = match resolver
        .read_repository_identity(mount_row.canonical_root)
        .await
    {
        // The root opened, then its resolve or a git call got no answer in time, or the resolve was
        // refused: out of reach.
        Err(RepoRefusal::RootResolutionFailed {
            reason: RepoMountRootResolutionReason::NotReadable,
            ..
        }) => {
            let unreachable = FilesystemPathProbe {
                is_reachable: false,
                ..probe
            };
            return Ok(compute_repo_mount_health(mount_row, &unreachable, None)?);
        }
        Err(refusal) => return Err(MountHealthProbeError::GitUnanswered(refusal)),
        Ok(None) => RepoMountIdentityObservation::NotARepository,
        Ok(Some(common_folder)) if components_equal(&common_folder, anchor) => {
            RepoMountIdentityObservation::Anchored
        }
        Ok(Some(_)) => RepoMountIdentityObservation::Other,
    };
    Ok(compute_repo_mount_health(
        mount_row,
        &probe,
        Some(identity),
    )?)
}

/// Why the re-probe could not read the rows it works from.
#[derive(Debug, thiserror::Error)]
pub enum MountHealthReadError {
    /// SQLite refused the read, or a stored row does not read.
    #[error("the attached repo mounts, their sessions or a session's log could not be read")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// Why one mount's pass did not tell every session on it what it found.
#[derive(Debug, thiserror::Error)]
pub enum MountPassFailure {
    /// The mount's rows could not be read.
    #[error("repo mount {repo_mount_id}: its rows could not be read")]
    Read {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: MountHealthReadError,
    },
    /// The probe and the mount's row did not belong together.
    #[error("repo mount {repo_mount_id}: its health could not be projected")]
    Projection {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: HealthProjectionError,
    },
    /// The probe's task did not finish.
    #[error("repo mount {repo_mount_id}: its health probe did not finish")]
    ProbeTask {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: JoinError,
    },
    /// A healthy mount's first commit could not be read; the next pass that finds it healthy
    /// reads it again.
    #[error("repo mount {repo_mount_id}: its first commit could not be read")]
    RootCommitRead {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: RepoRefusal,
    },
    /// A healthy mount's first commit was read and not recorded; the next pass that finds it
    /// healthy records it.
    #[error("repo mount {repo_mount_id}: its first commit could not be recorded")]
    RootCommitWrite {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: WriteError,
    },
    /// A changed verdict could not be sent to one or more sessions on the mount; each is sent
    /// again on the mount's next pass.
    #[error("repo mount {repo_mount_id}: a health change did not reach every session on it")]
    Send {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Each failed send.
        #[source]
        source: SettleFailures<SessionEventEmitError>,
    },
    /// A re-attached or moved mount's first verdict is owed and the probe gave none; the next
    /// pass that reaches a verdict sends it.
    #[error("repo mount {repo_mount_id}: its first health was not read, so no session was told")]
    FirstVerdictUnsent {
        /// The mount.
        repo_mount_id: RepoMountId,
    },
    /// Every session had a re-attached or moved mount's first verdict and its record was not
    /// cleared; the next pass, which sends nothing more, clears it.
    #[error("repo mount {repo_mount_id}: the record of its owed first health was not cleared")]
    FirstVerdictUncleared {
        /// The mount.
        repo_mount_id: RepoMountId,
        /// Why.
        #[source]
        source: WriteError,
    },
}

/// Why a re-probe did not finish telling every session what changed.
#[derive(Debug, thiserror::Error)]
pub enum ReprobeError {
    /// The attached mounts could not be read, so none was probed.
    #[error("the attached repo mounts could not be read")]
    Read(#[from] MountHealthReadError),
    /// One or more mounts' passes failed; every other mount's pass finished.
    #[error(transparent)]
    Passes(#[from] SettleFailures<Arc<MountPassFailure>>),
}

// What a probe that runs out of time reads as.
#[derive(Clone, Copy, Debug)]
enum ProbeTimeoutReading {
    // At the service's start, before any verdict was sent.
    Unreachable,
    // After it.
    NoVerdict,
}

// An attached mount's row, owned so a probe's task can carry it.
#[derive(Clone, Debug)]
struct AttachedMount {
    id: RepoMountId,
    canonical_root: PathBuf,
    place: Option<Place>,
    common_dir_anchor: Option<PathBuf>,
    has_root_commit: bool,
    // The mount a re-attach or a move replaced with this one, while its first verdict is owed.
    replaced_repo_mount_id: Option<RepoMountId>,
    // The project the mount serves; `None` for a chat's managed mount.
    project_id: Option<ProjectId>,
}

impl AttachedMount {
    fn health_row(&self) -> RepoMountHealthRow<'_> {
        RepoMountHealthRow {
            canonical_root: &self.canonical_root,
            place: self.place.as_ref(),
            common_dir_anchor: self.common_dir_anchor.as_deref(),
        }
    }
}

type ProbeTask = JoinHandle<Result<RepoMountHealth, MountHealthProbeError>>;

// What the re-probe remembers of one mount.
#[derive(Default)]
struct MountMemory {
    // The verdict each session on the mount last heard, from a send or from its log.
    heard: HashMap<SessionId, MountVerdict>,
    // The health the mount's last pass read, which a hold changed between passes is told with.
    health: Option<RepoMountHealth>,
    // Every pass request numbered below this was served by a pass that started after it.
    served_below: u64,
    // The failure of the mount's last pass, which the requests it served answer with.
    last_failure: Option<Arc<MountPassFailure>>,
    // A probe a pass stopped waiting for, still running.
    probe_in_flight: Option<ProbeTask>,
}

/// Recomputes the health of attached mounts and sends `repoMount.health.changed` to every session
/// on a mount whose verdict changed: every mount at the service's start
/// ([`start_probe`](Self::start_probe)) and on wake ([`reprobe`](Self::reprobe)), and only the
/// mounts holding a folder that changed
/// ([`reprobe_mounts_containing`](Self::reprobe_mounts_containing)), and the one mount a re-attach
/// or a move just made (`reprobe_mount`). See the module doc.
pub struct RepoMountHealthReprobe {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    events: Arc<WorkspaceEventEmitter>,
    resolver: RepoRootResolver,
    packing: Arc<CapturePacking>,
    stop: CancellationToken,
    passes: KeyedLock<RepoMountId>,
    pass_requests: AtomicU64,
    mounts: Mutex<HashMap<RepoMountId, MountMemory>>,
    // Each project whose folder a pass found gone, or back.
    folder_changes: broadcast::Sender<ProjectId>,
}

impl RepoMountHealthReprobe {
    /// The re-probe reading rows through `reads` and recording a healthy mount's first commit
    /// through `writer`, asking `resolver` for each root's repository and `packing` whether a
    /// moved repository's captures are held, and sending each change through `events`; canceling
    /// `stop` ends every pass and every send.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        events: Arc<WorkspaceEventEmitter>,
        resolver: RepoRootResolver,
        packing: Arc<CapturePacking>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            reads,
            writer,
            events,
            resolver,
            packing,
            stop,
            passes: KeyedLock::new(),
            pass_requests: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
            folder_changes: broadcast::channel(FOLDER_CHANGE_CAPACITY).0,
        }
    }

    /// Probes every attached mount at the service's start; a mount whose probe runs out of time
    /// reads `unreachable`. Fails as [`reprobe`](Self::reprobe) does.
    pub async fn start_probe(&self) -> Result<(), ReprobeError> {
        let mounts = self.read_attached_mounts().await?;
        self.probe_each(
            mounts.into_iter().map(|mount| mount.id).collect(),
            ProbeTimeoutReading::Unreachable,
        )
        .await
    }

    /// Re-probes every attached mount, forgetting what it kept of mounts no longer attached.
    /// Fails with [`ReprobeError::Read`] when the attached mounts cannot be read, and with
    /// [`ReprobeError::Passes`] once every pass has ended when any mount's pass failed, a send
    /// that did not reach a session among them.
    pub async fn reprobe(&self) -> Result<(), ReprobeError> {
        let mounts = self.read_attached_mounts().await?;
        let attached: HashSet<RepoMountId> = mounts.iter().map(|mount| mount.id).collect();
        self.lock_mounts()
            .retain(|repo_mount_id, _| attached.contains(repo_mount_id));
        self.probe_each(
            attached.into_iter().collect(),
            ProbeTimeoutReading::NoVerdict,
        )
        .await
    }

    /// Re-probes only the attached mounts whose root, or a checkout a live workspace on it works
    /// in, holds `folder`, an absolute path with each link resolved, as the stored roots are.
    /// Fails as [`reprobe`](Self::reprobe) does.
    pub async fn reprobe_mounts_containing(&self, folder: &Path) -> Result<(), ReprobeError> {
        let (mounts, checkouts) = self
            .reads
            .read(ReadLength::Short, |connection| {
                Ok::<_, MountHealthReadError>((
                    read_attached_mounts(connection)?,
                    read_mount_checkouts(connection)?,
                ))
            })
            .await?;
        let mut repo_mount_ids: Vec<RepoMountId> = mounts
            .into_iter()
            .filter(|mount| is_contained_within(folder, &mount.canonical_root))
            .map(|mount| mount.id)
            .chain(
                checkouts
                    .into_iter()
                    .filter(|(_, checkout_root)| is_contained_within(folder, checkout_root))
                    .map(|(repo_mount_id, _)| repo_mount_id),
            )
            .collect();
        repo_mount_ids.sort_unstable();
        repo_mount_ids.dedup();
        self.probe_each(repo_mount_ids, ProbeTimeoutReading::NoVerdict)
            .await
    }

    async fn probe_each(
        &self,
        repo_mount_ids: Vec<RepoMountId>,
        on_timeout: ProbeTimeoutReading,
    ) -> Result<(), ReprobeError> {
        map_with_processor_bound(
            repo_mount_ids,
            "re-probing the health of repo mounts",
            |repo_mount_id| self.request_pass(repo_mount_id, on_timeout),
        )
        .await?;
        Ok(())
    }

    // Runs one pass of the mount once the passes before it end, or answers with the pass that
    // started after this request while it waited.
    async fn request_pass(
        &self,
        repo_mount_id: RepoMountId,
        on_timeout: ProbeTimeoutReading,
    ) -> Result<(), Arc<MountPassFailure>> {
        let request = self.pass_requests.fetch_add(1, Ordering::SeqCst);
        let hold = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(()),
            hold = self.passes.acquire(repo_mount_id) => hold,
        };
        {
            let mut mounts = self.lock_mounts();
            let memory = mounts.entry(repo_mount_id).or_default();
            if memory.served_below > request {
                return memory.last_failure.clone().map_or(Ok(()), Err);
            }
            // Every request numbered so far is served by this pass, which starts after each.
            memory.served_below = self.pass_requests.load(Ordering::SeqCst);
        }
        let outcome = self.run_pass(&hold, on_timeout).await.map_err(Arc::new);
        if let Some(memory) = self.lock_mounts().get_mut(&repo_mount_id) {
            memory.last_failure = outcome.as_ref().err().cloned();
        }
        outcome
    }

    // One pass of the held mount: probe, then tell each session on it whose verdict differs.
    async fn run_pass(
        &self,
        hold: &KeyHold<'_, RepoMountId>,
        on_timeout: ProbeTimeoutReading,
    ) -> Result<(), MountPassFailure> {
        let repo_mount_id = *hold.key();
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let read_failure = |source: MountHealthReadError| MountPassFailure::Read {
            repo_mount_id,
            source,
        };
        let Some(mount) = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_attached_mount(connection, repo_mount_id)
            })
            .await
            .map_err(read_failure)?
        else {
            self.lock_mounts().remove(&repo_mount_id);
            return Ok(());
        };
        let Some(health) = self.probe_within_bound(&mount, on_timeout).await? else {
            return self.answer_no_verdict(&mount);
        };
        let captures_held = self.packing.carries().captures_held(repo_mount_id);
        let verdict = MountVerdict::of(&health, captures_held.clone());
        // Kept before the sessions are read, so the projects list hears of a gone folder even when
        // a session read below fails.
        let earlier = self
            .lock_mounts()
            .get_mut(&repo_mount_id)
            .map(|memory| memory.health.replace(health.clone()));
        if let Some(earlier) = earlier {
            self.tell_folder_change(&mount, earlier.as_ref(), &health);
        }

        let sessions = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_sessions_on_mount(connection, repo_mount_id)
            })
            .await
            .map_err(read_failure)?;
        let unheard: Vec<SessionId> = {
            let mut mounts = self.lock_mounts();
            let memory = mounts.entry(repo_mount_id).or_default();
            memory
                .heard
                .retain(|session_id, _| sessions.contains(session_id));
            sessions
                .iter()
                .filter(|session_id| !memory.heard.contains_key(*session_id))
                .copied()
                .collect()
        };
        if !unheard.is_empty() {
            let logged = self
                .reads
                .read(ReadLength::Short, move |connection| {
                    read_logged_verdicts(connection, repo_mount_id, &unheard)
                })
                .await
                .map_err(read_failure)?;
            if let Some(memory) = self.lock_mounts().get_mut(&repo_mount_id) {
                memory.heard.extend(logged);
            }
        }
        let owed = self
            .read_owed_sessions(&mount)
            .await
            .map_err(read_failure)?;

        let told = Told {
            repo_mount_id,
            health: &health,
            captures_held: captures_held.as_ref(),
            verdict: &verdict,
        };
        let mut sends = Vec::new();
        let mut is_cut_short = false;
        for session_id in sessions {
            // Cut short by the stop, the sessions not yet told keep the verdict they heard.
            if self.stop.is_cancelled() {
                is_cut_short = true;
                break;
            }
            let heard = self
                .lock_mounts()
                .get(&repo_mount_id)
                .and_then(|memory| memory.heard.get(&session_id).cloned())
                .unwrap_or(MountVerdict::ASSUMED);
            // A session owed the first verdict is sent it whatever it holds, naming the replaced
            // mount it heard of when it was on that mount's chain.
            let owed_verdict = owed.get(&session_id).copied();
            if heard == verdict && owed_verdict.is_none() {
                continue;
            }
            sends.push(self.tell(session_id, &told, owed_verdict.flatten()).await);
        }
        let sent = settle_sends(repo_mount_id, sends);
        // Cleared only once every session the pass owed was told, each append already kept.
        let cleared = if sent.is_ok() && !is_cut_short {
            self.clear_first_verdict(&mount).await
        } else {
            Ok(())
        };
        let recorded = if verdict.is_root_healthy() {
            self.record_root_commit(&mount).await
        } else {
            Ok(())
        };
        sent.and(cleared).and(recorded)
    }

    // Sends `told`'s verdict to `session_id`, naming the mount `replaced` it heard of where it is
    // owed its first verdict, and keeps it as what the session heard once the append is kept; a
    // send that fails is logged and answered, and the next pass sends it again.
    async fn tell(
        &self,
        session_id: SessionId,
        told: &Told<'_>,
        replaced: Option<RepoMountId>,
    ) -> Result<(), SessionEventEmitError> {
        let repo_mount_id = told.repo_mount_id;
        let sent = self
            .events
            .emit_mount_health_changed(
                session_id,
                repo_mount_id,
                told.health.clone(),
                told.captures_held.cloned(),
                replaced,
                SessionEventLinkage::default(),
            )
            .await;
        match sent {
            Ok(_receipt) => {
                if let Some(memory) = self.lock_mounts().get_mut(&repo_mount_id) {
                    memory.heard.insert(session_id, told.verdict.clone());
                }
                Ok(())
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    %repo_mount_id,
                    %session_id,
                    "a repo mount's health change did not reach a session; the next pass sends it \
                     again"
                );
                Err(error)
            }
        }
    }

    // Records the first commit of a healthy project mount that recorded none, once its repository
    // has one; a managed mount has no repository identity to keep.
    async fn record_root_commit(&self, mount: &AttachedMount) -> Result<(), MountPassFailure> {
        if mount.has_root_commit || mount.common_dir_anchor.is_none() || self.stop.is_cancelled() {
            return Ok(());
        }
        let repo_mount_id = mount.id;
        let Some(root_commit) = self
            .resolver
            .read_root_commit(mount.place.as_ref(), &mount.canonical_root)
            .await
            .map_err(|source| MountPassFailure::RootCommitRead {
                repo_mount_id,
                source,
            })?
        else {
            return Ok(());
        };
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(RECORD_ROOT_COMMIT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
                    text_binding("@root_commit", &root_commit),
                ]),
                expected_row_count: None,
            }])
            .await
            .map(drop)
            .map_err(|source| MountPassFailure::RootCommitWrite {
                repo_mount_id,
                source,
            })
    }

    // The mount's health, waiting on its probe for the git runner's bound; `None` when there is no
    // verdict: git could not answer, the stop came, or a re-probe's probe ran out of time.
    async fn probe_within_bound(
        &self,
        mount: &AttachedMount,
        on_timeout: ProbeTimeoutReading,
    ) -> Result<Option<RepoMountHealth>, MountPassFailure> {
        let repo_mount_id = mount.id;
        let mut probe = self.take_or_start_probe(mount);
        let probed = wait_within(Pin::new(&mut probe), GIT_COMMAND_TIMEOUT, Some(&self.stop)).await;
        let Some(probed) = probed else {
            // Still running; the next pass waits on it instead of starting another.
            if let Some(memory) = self.lock_mounts().get_mut(&repo_mount_id) {
                memory.probe_in_flight = Some(probe);
            }
            return self.read_timed_out_probe(mount, on_timeout);
        };
        match probed {
            Ok(Ok(health)) => Ok(Some(health)),
            Ok(Err(MountHealthProbeError::GitUnanswered(refusal))) => {
                tracing::warn!(
                    error = &refusal as &(dyn Error + 'static),
                    %repo_mount_id,
                    "a repo mount's health probe got no answer from git; its verdict is unchanged"
                );
                Ok(None)
            }
            Ok(Err(MountHealthProbeError::Projection(source))) => {
                Err(MountPassFailure::Projection {
                    repo_mount_id,
                    source,
                })
            }
            Err(source) => Err(MountPassFailure::ProbeTask {
                repo_mount_id,
                source,
            }),
        }
    }

    // What a probe that did not answer within the bound reads as, `None` once the stop came.
    fn read_timed_out_probe(
        &self,
        mount: &AttachedMount,
        on_timeout: ProbeTimeoutReading,
    ) -> Result<Option<RepoMountHealth>, MountPassFailure> {
        let repo_mount_id = mount.id;
        if self.stop.is_cancelled() {
            return Ok(None);
        }
        match on_timeout {
            ProbeTimeoutReading::NoVerdict => {
                tracing::warn!(
                    %repo_mount_id,
                    bound = ?GIT_COMMAND_TIMEOUT,
                    "a repo mount's health probe got no answer within its bound; its verdict is \
                     unchanged"
                );
                Ok(None)
            }
            ProbeTimeoutReading::Unreachable => {
                tracing::warn!(
                    %repo_mount_id,
                    bound = ?GIT_COMMAND_TIMEOUT,
                    "a repo mount's health probe at start got no answer within its bound; it reads \
                     unreachable"
                );
                let unanswered = FilesystemPathProbe {
                    probed_path: mount.canonical_root.clone(),
                    probed_place: mount.place.clone(),
                    is_reachable: false,
                    checked_at: WireInstant::now(),
                };
                compute_repo_mount_health(&mount.health_row(), &unanswered, None)
                    .map(Some)
                    .map_err(|source| MountPassFailure::Projection {
                        repo_mount_id,
                        source,
                    })
            }
        }
    }

    // The mount's probe still running from an earlier pass, or a new one; a probe that finished
    // unwatched is no answer for this pass.
    fn take_or_start_probe(&self, mount: &AttachedMount) -> ProbeTask {
        let in_flight = self
            .lock_mounts()
            .get_mut(&mount.id)
            .and_then(|memory| memory.probe_in_flight.take())
            .filter(|probe| !probe.is_finished());
        in_flight.unwrap_or_else(|| {
            let resolver = self.resolver.clone();
            let mount = mount.clone();
            tokio::spawn(
                async move { probe_repo_mount_health(&resolver, &mount.health_row()).await },
            )
        })
    }

    async fn read_attached_mounts(&self) -> Result<Vec<AttachedMount>, MountHealthReadError> {
        self.reads
            .read(ReadLength::Short, read_attached_mounts)
            .await
    }

    fn lock_mounts(&self) -> MutexGuard<'_, HashMap<RepoMountId, MountMemory>> {
        // Each critical section leaves the map whole, so a panicking holder breaks nothing.
        lock(&self.mounts)
    }
}

// One verdict of a mount as a send tells it.
struct Told<'a> {
    repo_mount_id: RepoMountId,
    health: &'a RepoMountHealth,
    captures_held: Option<&'a CapturesHeld>,
    verdict: &'a MountVerdict,
}

// The mount's sends settled together, every one that failed answered.
fn settle_sends(
    repo_mount_id: RepoMountId,
    sends: Vec<Result<(), SessionEventEmitError>>,
) -> Result<(), MountPassFailure> {
    settle_all(sends, "sending a repo mount's health change")
        .map(|_sent| ())
        .map_err(|source| MountPassFailure::Send {
            repo_mount_id,
            source,
        })
}

fn attached_mount_of(row: &Row<'_>) -> rusqlite::Result<AttachedMount> {
    Ok(AttachedMount {
        id: text_column(row, 0, |text| RepoMountId::new(&text))?,
        canonical_root: PathBuf::from(row.get::<_, String>(1)?),
        place: place_column(row, 2)?,
        common_dir_anchor: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
        has_root_commit: row.get(4)?,
        replaced_repo_mount_id: optional_text_column(row, 5, |text| RepoMountId::new(&text))?,
        project_id: optional_text_column(row, 6, |text| ProjectId::new(&text))?,
    })
}

fn read_attached_mounts(
    connection: &Connection,
) -> Result<Vec<AttachedMount>, MountHealthReadError> {
    Ok(connection
        .prepare_cached(&SELECT_ATTACHED_MOUNTS_SQL)?
        .query_map([], attached_mount_of)?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_attached_mount(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Option<AttachedMount>, MountHealthReadError> {
    Ok(connection
        .prepare_cached(&SELECT_ATTACHED_MOUNT_SQL)?
        .query_row(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            attached_mount_of,
        )
        .optional()?)
}

fn read_mount_checkouts(
    connection: &Connection,
) -> Result<Vec<(RepoMountId, PathBuf)>, MountHealthReadError> {
    Ok(connection
        .prepare_cached(&SELECT_MOUNT_CHECKOUTS_SQL)?
        .query_map([], |row| {
            Ok((
                text_column(row, 0, |text| RepoMountId::new(&text))?,
                PathBuf::from(row.get::<_, String>(1)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

// The sessions with a live workspace on the mount, each once, in id order.
fn read_sessions_on_mount(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Vec<SessionId>, MountHealthReadError> {
    Ok(connection
        .prepare_cached(&SELECT_SESSIONS_ON_MOUNT_SQL)?
        .query_map(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| text_column(row, 0, |text| SessionId::new(&text)),
        )?
        .collect::<rusqlite::Result<_>>()?)
}
