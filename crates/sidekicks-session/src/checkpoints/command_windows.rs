//! A session's command windows: the captures around each command an agent runs and the versions
//! they record. [`CommandWindows`] serves the provider's command capture: it opens a window before
//! the command is let go, taking the before-capture and bringing the session's large-file shadows
//! up to date, and at the command's end takes the after-capture and records each changed path's
//! content before the command under the session's newest checkpoint. A window it could not capture
//! closes uncovered, and one a stop left open closes uncovered at the next start.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Timestamp;
use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_provider::port::command_capture::{
    CommandCapture, CommandWindowEnd, CommandWindowId as PortWindowId, CommandWindowOpenError,
    CommandWindowRefusal, CommandWindowStart,
};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput;
use sidekicks_workspace::git::turn_snapshot::command_capture::evidence::FileEvidence;
use sidekicks_workspace::git::turn_snapshot::command_capture::{
    CommandCapture as CheckoutCapture, CommandCaptureService,
};
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::git::turn_snapshot::repack::{CapturePacking, CapturedCommit};
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::Notify;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::checkpoints::command_windows::large::{ShadowUpdate, UpdatedShadows};
use crate::checkpoints::command_windows::versions::checkout_path;
use crate::checkpoints::shadows::{ShadowPlaces, recorded_path};
use crate::checkpoints::store::shadows::{
    Shadow, VolumeFolder, current_shadows, insert_current_shadow_statement,
    insert_volume_folder_statement, link_window_shadow_statement, retire_window_shadows_statement,
    unlink_window_shadows_statement,
};
use crate::checkpoints::store::{
    CommandWindowClosing, CommandWindowId, CommandWindowOpening, close_command_window_statement,
    newest_checkpoint, open_command_window_statement, open_windows,
};
use crate::run::checkout::{RunCheckout, read_command_checkout, uses_checkout};

mod close;
mod comparison;
pub(super) mod inspection;
pub(super) mod large;
mod operations;
mod recovery;
pub mod versions;

#[cfg(test)]
pub(crate) mod test_fixture;

/// The statements the command windows prepare on a pooled connection: the run's checkout, the
/// session's working folder, its newest checkpoint, the session's
/// current shadows, a window's shadows, the session's unused shadows, its folders on other volumes,
/// the windows still open, a tool call's comparison, a helper's parent and the session's
/// permission level.
pub const COMMAND_WINDOWS_STATEMENT_CAPACITY: usize = 11;

/// What [`CommandWindows`] is built from.
pub struct CommandWindowsDeps {
    /// Posts operations observed in the main checkout to the session's conversation.
    pub appender: Arc<SessionEventAppender>,
    /// The short-lived paths a file trigger matches to the agent step that wrote them.
    pub file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites,
    /// The daemon's read pool, sized with [`COMMAND_WINDOWS_STATEMENT_CAPACITY`].
    pub pool: Arc<DatabaseReadPool>,
    /// The daemon's writer.
    pub writer: Arc<DatabaseWriter>,
    /// Takes a command's two captures.
    pub captures: Arc<CommandCaptureService>,
    /// Packs each capture's borrowed objects into its capture folder.
    pub packing: Arc<CapturePacking>,
    /// The daemon's data folder, which holds each session's storage folder.
    pub data_folder: PathBuf,
}

/// Why the windows a stop left open could not be settled.
#[derive(Debug, thiserror::Error)]
pub enum CommandWindowSettleError {
    /// The read pool did not run the read.
    #[error("the read pool did not run the open windows' read")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused the read, or a stored column does not read as its type.
    #[error("the open command windows could not be read")]
    Read(#[from] rusqlite::Error),
    /// An earlier close failed to persist even the uncovered result.
    #[error("a stopped command's capture could not be closed")]
    Unsettled,
    /// The write that closes them was not kept.
    #[error("the open command windows could not be closed")]
    Write(#[from] WriteError),
}

/// The captures around every command an agent runs, from its build until [`CommandWindows::stop`].
pub struct CommandWindows {
    recorder: Arc<WindowRecorder>,
}

/// What every window's work shares.
struct WindowRecorder {
    operations: operations::OperationNotices,
    file_writes: sidekicks_workflow::engine::files::WorkflowFileWrites,
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    captures: Arc<CommandCaptureService>,
    packing: Arc<CapturePacking>,
    data_folder: PathBuf,
    /// Held per session from a read of its current shadows through the write that changes them,
    /// and around the reclaim of its unused ones.
    shadow_lock: KeyedLock<SessionId>,
    /// Each session's shadow places, opened at its first use and kept for the daemon run; touched
    /// only under the session's shadow lock.
    shadow_places: Mutex<HashMap<SessionId, Arc<Mutex<ShadowPlaces>>>>,
    /// Reserved before the opening write and released after the closing write.
    /// A command has a window here only between these two transitions.
    open_windows: Mutex<HashMap<CommandWindowId, Option<OpenWindow>>>,
    /// Wakes an undo waiting for the capture of a stopped command.
    closed: Notify,
    /// The sessions whose last capture could not even record its command uncovered.
    failed_sessions: Mutex<HashSet<SessionId>>,
    /// Every call's work under way, so the stop waits for each.
    tasks: TaskTracker,
    /// Ends every call's work where it stands, once a stop's wait is dropped before it ended.
    cut: CancellationToken,
}

// Keep waiters informed even when the worker stops in the middle of a transition.
struct WindowTransition<'a> {
    recorder: &'a WindowRecorder,
    window_id: CommandWindowId,
}

impl Drop for WindowTransition<'_> {
    fn drop(&mut self) {
        let mut windows = lock(&self.recorder.open_windows);
        if windows.get(&self.window_id).is_some_and(Option::is_none) {
            windows.remove(&self.window_id);
            drop(windows);
            self.recorder.closed.notify_waiters();
        }
    }
}

/// One open window, as its close reads it.
struct OpenWindow {
    observed: Option<operations::ObservedCheckout>,
    writes: sidekicks_workflow::engine::files::CommandWrites,
    session_id: SessionId,
    checkpoint_id: SnapshotId,
    checkout: RunCheckout,
    /// `None` when the before-capture failed.
    before: Option<BeforeCapture>,
    /// The listed large or unread paths whose shadow's take found no file.
    absent_before: Vec<PathBuf>,
    /// Whether the command began covered, once told.
    began: Option<bool>,
}

/// What a close needs of a before-capture.
struct BeforeCapture {
    tree: GitObjectId,
    evidence: FileEvidence,
    comparison: Option<Sha256Hex>,
    shadows: Vec<PathBuf>,
    objects: CapturedCommit,
    has_unverified_paths: bool,
}

/// Where a window's command runs, or why no window opens.
enum WindowPlace {
    Found {
        main_checkout: Option<operations::CheckoutPaths>,
        run_id: RunId,
        checkpoint_id: SnapshotId,
        checkout: Box<RunCheckout>,
        can_compare: bool,
    },
    Refused(CommandWindowRefusal),
}

/// Why a step of a window failed.
#[derive(Debug, thiserror::Error)]
enum WindowFailure {
    #[error("the read pool did not run a command window's read")]
    Pool(#[from] DatabaseReadError),
    #[error("a command window's read failed")]
    Read(#[from] rusqlite::Error),
    #[error("the session's working folder could not be read")]
    WorkingFolder(#[from] WorkingFolderReadError),
    #[error("a command window's write was not kept")]
    Write(#[from] WriteError),
    #[error("a command window's path could not be recorded")]
    Path(#[source] io::Error),
    #[error("the session's shadow folder could not be made")]
    ShadowPlaces(#[source] io::Error),
    #[error("a blocking step of a command window did not finish")]
    Blocking(#[from] JoinError),
    #[error("the daemon is stopping, so no window opens")]
    Stopping,
    #[error("the session could not accept a capture")]
    Admission(#[source] io::Error),
}

impl CommandWindows {
    /// The windows over `deps`, with no window open and no session failed.
    pub fn new(deps: CommandWindowsDeps) -> Self {
        let CommandWindowsDeps {
            appender,
            file_writes,
            pool,
            writer,
            captures,
            packing,
            data_folder,
        } = deps;
        Self {
            recorder: Arc::new(WindowRecorder {
                operations: operations::OperationNotices::new(appender),
                file_writes,
                pool,
                writer,
                captures,
                packing,
                data_folder,
                shadow_lock: KeyedLock::new(),
                shadow_places: Mutex::new(HashMap::new()),
                open_windows: Mutex::new(HashMap::new()),
                closed: Notify::new(),
                failed_sessions: Mutex::new(HashSet::new()),
                tasks: TaskTracker::new(),
                cut: CancellationToken::new(),
            }),
        }
    }

    /// Waits for the after-captures the undo stopped, including a close already writing its rows.
    pub(super) async fn wait_for_closes(
        &self,
        point: &super::store::Checkpoint,
    ) -> Result<(), CommandWindowSettleError> {
        let mut unowned = None;
        loop {
            let closed = self.recorder.closed.notified();
            let point = point.clone();
            let pending = self
                .recorder
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, CommandWindowSettleError>(super::store::files::first_open_window(
                        reader, &point,
                    )?)
                })
                .await?;
            let Some(id) = pending else {
                return Ok(());
            };
            if self.owns_window(&id) {
                unowned = None;
                tokio::select! {
                    () = closed => {}
                    () = self.recorder.cut.cancelled() => {
                        return Err(CommandWindowSettleError::Unsettled);
                    }
                }
            } else if unowned == Some(id) {
                return Err(CommandWindowSettleError::Unsettled);
            } else {
                // A committed close may have released its reservation between
                // the database read and this check. Confirm on a fresh read.
                unowned = Some(id);
            }
        }
    }

    /// Whether this daemon still owns the opening, command or closing write.
    pub(super) fn owns_window(&self, id: &CommandWindowId) -> bool {
        lock(&self.recorder.open_windows).contains_key(id)
    }

    /// Whether `session_id`'s last capture failed so badly that its command could not even be
    /// recorded uncovered, which the undo's preview and its uncovered list name a failed capture;
    /// cleared by its next capture that succeeds.
    pub fn has_failed_capture(&self, session_id: SessionId) -> bool {
        lock(&self.recorder.failed_sessions).contains(&session_id)
    }

    /// Closes every window a stop left open as uncovered, its captures gone with the process that
    /// held them, and unlinks its shadows, in one write; answers how many it closed. Run at the
    /// start before any window can open. Fails when the read or the write fails, closing none.
    pub async fn settle_open_windows(&self) -> Result<usize, CommandWindowSettleError> {
        let open = self
            .recorder
            .pool
            .read(ReadLength::Short, |reader| {
                Ok::<_, CommandWindowSettleError>(open_windows(reader)?)
            })
            .await?;
        if open.is_empty() {
            return Ok(0);
        }
        let statements = open
            .iter()
            .flat_map(|&(window_id, session)| uncovered_close_statements(window_id, session, false))
            .collect();
        self.recorder.writer.write(statements).await?;
        Ok(open.len())
    }

    /// Opens no window from now on and settles once every call's work under way has ended. A stop
    /// dropped before then, as the daemon's stop drops it at its bound, ends every call's work
    /// where it stands: a close cut short leaves its window's row open, which the next start
    /// settles uncovered, and a blocking file call it began runs to its end as the packing's
    /// folder work, which the data folder's close waits out.
    pub async fn stop(&self) {
        let cut_on_drop = self.recorder.cut.clone().drop_guard();
        self.recorder.tasks.close();
        self.recorder.tasks.wait().await;
        lock(&self.recorder.open_windows).clear();
        self.recorder.closed.notify_waiters();
        drop(cut_on_drop.disarm());
    }
}

impl CommandCapture for CommandWindows {
    /// Made by each leg before it lets its command go: opens the window on a task the stop waits
    /// for, and answers once its before-capture and rows are written, or it failed.
    fn open_window(
        &self,
        start: CommandWindowStart,
    ) -> BoxFuture<'_, Result<PortWindowId, CommandWindowOpenError>> {
        let recorder = Arc::clone(&self.recorder);
        async move {
            let session_id = start.session_id;
            let hold = recorder
                .begin_command(session_id)
                .await
                .map_err(capture_failed)?;
            let opening = {
                // Holds the stop's wait until the open is spawned or, the tracker closed, refused.
                let _spawning = recorder.tasks.token();
                (!recorder.tasks.is_closed()).then(|| {
                    recorder.spawn_until_cut(Arc::clone(&recorder).open(start, Arc::clone(&hold)))
                })
            };
            let Some(opening) = opening else {
                recorder.mark_failed(session_id);
                return Err(capture_failed(WindowFailure::Stopping));
            };
            match opening.await {
                Ok(Some(opened)) => {
                    opened.map(|window_id| PortWindowId::new(window_id.text().as_str().to_owned()))
                }
                Ok(None) => {
                    recorder.mark_failed(session_id);
                    Err(capture_failed(WindowFailure::Stopping))
                }
                Err(ended) => {
                    recorder.mark_failed(session_id);
                    Err(capture_failed(WindowFailure::Blocking(ended)))
                }
            }
        }
        .boxed()
    }

    /// Made by each leg once it let the command go after the open: keeps whether it began covered.
    fn command_began(&self, window: &PortWindowId, is_covered: bool) -> BoxFuture<'_, ()> {
        if let Some(window_id) = store_window_id(window)
            && let Some(Some(open)) = lock(&self.recorder.open_windows).get_mut(&window_id)
        {
            open.began = Some(is_covered);
        }
        async {}.boxed()
    }

    /// Made by each leg at the command's end: starts the close on a task the stop waits for and
    /// answers at once. A close the stop already passed leaves the window's row open, which the
    /// next start settles uncovered.
    fn close_window(&self, window: PortWindowId, end: CommandWindowEnd) -> BoxFuture<'_, ()> {
        let recorder = &self.recorder;
        if let Some(window_id) = store_window_id(&window) {
            let _spawning = recorder.tasks.token();
            if recorder.tasks.is_closed() {
                tracing::warn!(
                    window_id = window_id.text().as_str(),
                    "a command window closed past the stop; the next start settles it uncovered"
                );
            } else {
                recorder.spawn_until_cut(Arc::clone(recorder).close(window_id, end));
            }
        }
        async {}.boxed()
    }

    /// Made by a leg whose command ran with no window: starts the record on a task the stop waits
    /// for and answers at once. A record the stop already passed is not written.
    fn record_uncovered_command(&self, start: CommandWindowStart) -> BoxFuture<'_, ()> {
        let recorder = &self.recorder;
        let _spawning = recorder.tasks.token();
        if recorder.tasks.is_closed() {
            tracing::warn!(
                session_id = %start.session_id,
                "a command that ran with no window was named past the stop, so it is not recorded"
            );
        } else {
            recorder.spawn_until_cut(Arc::clone(recorder).record_uncovered_command(start));
        }
        async {}.boxed()
    }
}

impl WindowRecorder {
    async fn admit(&self, session_id: SessionId) -> Result<Arc<CaptureHold>, WindowFailure> {
        CaptureHold::session(&self.pool, &self.data_folder, session_id)
            .await
            .map_err(WindowFailure::Admission)
    }

    // Both the open and the fallback for a command run without a window
    // must report failed coverage while purge is still excluded.
    async fn begin_command(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<CaptureHold>, WindowFailure> {
        let hold = CaptureHold::session_owner(&self.data_folder, session_id)
            .map_err(WindowFailure::Admission)?;
        match hold.session_present(&self.pool, session_id).await {
            Ok(true) => Ok(hold),
            Ok(false) => Err(WindowFailure::Admission(io::Error::other(
                "the session cannot accept captures",
            ))),
            Err(error) => {
                self.mark_failed(session_id);
                tracing::warn!(%session_id, error = &error as &(dyn std::error::Error + 'static),
                    "the session could not be checked for a command capture");
                Err(WindowFailure::Admission(error))
            }
        }
    }

    fn capture_input(&self, session_id: SessionId, checkout: &RunCheckout) -> CheckoutCaptureInput {
        checkout.capture(
            session_storage_folder(&self.data_folder, &session_id),
            Timestamp::now(),
        )
    }

    // Opens a window for `start`: refused with no row where the session has no checkpoint or the
    // run no checkout; otherwise written covered or with a failed before-capture, or, where that
    // write fails, opened and closed uncovered before it fails.
    async fn open(
        self: Arc<Self>,
        start: CommandWindowStart,
        hold: Arc<CaptureHold>,
    ) -> Result<CommandWindowId, CommandWindowOpenError> {
        let session_id = start.session_id;
        let apart_run = start.apart_run;
        let caller = start.tool_call_id.as_ref().and(start.executing_run_id);
        let found = self
            .pool
            .read(ReadLength::Short, move |reader| {
                read_window_place(reader, session_id, apart_run, caller)
            })
            .await;
        let (checkpoint_id, mut checkout, run_id, main_checkout, can_compare) = match found {
            Ok(WindowPlace::Found {
                main_checkout,
                checkpoint_id,
                checkout,
                run_id,
                can_compare,
            }) => (checkpoint_id, *checkout, run_id, main_checkout, can_compare),
            Ok(WindowPlace::Refused(refusal)) => {
                return Err(CommandWindowOpenError::Refused(refusal));
            }
            // With no checkpoint read, no row can name the command.
            Err(failure) => {
                self.mark_failed(session_id);
                return Err(capture_failed(failure));
            }
        };
        let window_id = CommandWindowId::mint();
        let opening = bare_opening(window_id, checkpoint_id.clone(), start);
        let input = self.capture_input(session_id, &checkout);
        // The service logs a failed capture with its step.
        let captured = self
            .captures
            .capture_before(checkout.place.as_ref(), &input)
            .await
            .ok();
        lock(&self.open_windows).insert(window_id, None);
        let _opening = WindowTransition {
            recorder: &self,
            window_id,
        };
        let written = match &captured {
            Some(capture) => {
                checkout.source = capture.source.clone();
                self.write_covered_open(session_id, &opening, &checkout, capture, input.captured_at)
                    .await
            }
            None => self
                .writer
                .write(vec![open_command_window_statement(&opening)])
                .await
                .map(|_| (Vec::new(), true))
                .map_err(WindowFailure::from),
        };
        let (absent_before, has_unverified_paths) = match written {
            Ok(evidence) => evidence,
            Err(failure) => {
                self.write_run_uncovered(session_id, &opening).await;
                return Err(capture_failed(failure));
            }
        };
        let before = captured.map(|capture| {
            lock(&self.failed_sessions).remove(&session_id);
            let place = checkout.place.clone();
            let packing = Arc::clone(&self.packing);
            let objects = capture.objects.clone();
            let hold = Arc::clone(&hold);
            // Off the path: the wrapper is let go once this answers.
            self.spawn_until_cut(async move {
                let _hold = hold;
                let location = place
                    .as_ref()
                    .map(|place| (place, input.owner_folder.as_path()));
                packing.pack(location, &objects).await;
            });
            BeforeCapture {
                shadows: capture.shadow_paths(),
                comparison: can_compare.then(|| capture.comparison_digest()).flatten(),
                tree: capture.tree,
                evidence: capture.evidence,
                objects: capture.objects,
                has_unverified_paths,
            }
        });
        let observed = self
            .operations
            .open(session_id, run_id, main_checkout)
            .await;
        lock(&self.open_windows).insert(
            window_id,
            Some(OpenWindow {
                observed,
                writes: self.file_writes.agent_command(
                    run_id,
                    checkout.place.clone(),
                    checkout.source.checkout_root.clone(),
                ),
                session_id,
                checkpoint_id,
                checkout,
                before,
                absent_before,
                began: None,
            }),
        );
        Ok(window_id)
    }

    // Records `start`'s command, which ran with no window, as a window opened and closed
    // uncovered under the session's newest checkpoint: nothing where an open would be refused, and
    // the session marked failed where no row can name the command.
    async fn record_uncovered_command(self: Arc<Self>, start: CommandWindowStart) {
        let session_id = start.session_id;
        let Ok(_hold) = self.begin_command(session_id).await else {
            return;
        };
        let apart_run = start.apart_run;
        let found = self
            .pool
            .read(ReadLength::Short, move |reader| {
                read_window_place(reader, session_id, apart_run, None)
            })
            .await;
        let checkpoint_id = match found {
            Ok(WindowPlace::Found { checkpoint_id, .. }) => checkpoint_id,
            Ok(WindowPlace::Refused(refusal)) => {
                tracing::debug!(
                    %session_id,
                    %refusal,
                    "a command that ran with no window has nothing to be recorded against"
                );
                return;
            }
            Err(failure) => {
                tracing::warn!(
                    %session_id,
                    error = &failure as &(dyn std::error::Error + 'static),
                    "a command that ran with no window could not be recorded as run uncovered"
                );
                self.mark_failed(session_id);
                return;
            }
        };
        let opening = bare_opening(CommandWindowId::mint(), checkpoint_id, start);
        self.write_run_uncovered(session_id, &opening).await;
    }

    // Writes `opening`'s window opened and closed uncovered in one write, marking `session_id`'s
    // capture failed where the write fails.
    async fn write_run_uncovered(&self, session_id: SessionId, opening: &CommandWindowOpening) {
        let uncovered = vec![
            open_command_window_statement(opening),
            close_command_window_statement(&uncovered_closing(opening.window_id, false)),
        ];
        if let Err(unwritten) = self.writer.write(uncovered).await {
            tracing::warn!(
                %session_id,
                error = &unwritten as &(dyn std::error::Error + 'static),
                "a command could not be recorded as run uncovered"
            );
            self.mark_failed(session_id);
        }
    }

    // Writes the open of `session_id`'s window whose before-capture `capture` was taken at
    // `captured_at` in `checkout`, with the session's large-file shadows brought up
    // to date and linked under its shadow lock. Keep any gap through the close.
    async fn write_covered_open(
        &self,
        session_id: SessionId,
        opening: &CommandWindowOpening,
        checkout: &RunCheckout,
        capture: &CheckoutCapture,
        captured_at: Timestamp,
    ) -> Result<(Vec<PathBuf>, bool), WindowFailure> {
        let checkout_real_path = &capture.source.checkout_root;
        let mut unnamable = 0;
        let ignored_folders = capture
            .ignored_folders
            .iter()
            .filter_map(|folder| {
                let named = checkout_path(checkout.place.as_ref(), checkout_real_path, folder);
                unnamable += usize::from(named.is_none());
                named
            })
            .collect();
        let opening = CommandWindowOpening {
            tree_before: Some(capture.tree.clone()),
            head_before: capture.head.clone(),
            commit_before: Some(capture.objects.commit().clone()),
            git_common_dir: Some(
                recorded_path(&capture.common_folder).map_err(WindowFailure::Path)?,
            ),
            ignored_folders,
            repo_mount_id: Some(checkout.repo_mount_id),
            ..opening.clone()
        };
        let listed = capture.shadow_paths();
        let hold = self.shadow_lock.acquire(session_id).await;
        let shadows = if listed.is_empty() {
            UpdatedShadows::default()
        } else {
            self.update_shadows(
                &hold,
                checkout.place.as_ref(),
                ShadowUpdate {
                    source: checkout.source.clone(),
                    listed,
                    current: self.current_shadows(session_id).await?,
                    taken_at: captured_at,
                    take: large::Take::Open,
                },
            )
            .await?
        };
        let mut statements = vec![open_command_window_statement(&opening)];
        statements.extend(shadows.statements(session_id));
        statements.extend(
            shadows
                .links
                .into_iter()
                .map(|shadow_id| link_window_shadow_statement(opening.window_id, shadow_id)),
        );
        self.writer.write(statements).await?;
        drop(hold);
        unnamable += shadows.unnamable;
        if unnamable > 0 {
            tracing::warn!(
                window_id = opening.window_id.text().as_str(),
                count = unnamable,
                "a command window's listed paths no row can name were left out of it"
            );
        }
        let incomplete = unnamable != 0
            || !capture.unread_paths.is_empty()
            || !capture.skipped_embedded_repositories.is_empty();
        Ok((shadows.absent_before, incomplete))
    }

    // `session_id`'s current shadows by path, read under its shadow lock.
    async fn current_shadows(
        &self,
        session_id: SessionId,
    ) -> Result<HashMap<FilesystemPath, Shadow>, WindowFailure> {
        let shadows = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, WindowFailure>(current_shadows(reader, session_id)?)
            })
            .await?;
        Ok(shadows
            .into_iter()
            .map(|shadow| (shadow.path.clone(), shadow))
            .collect())
    }

    // The shadow places of the session `hold` holds, opened with its folders on other volumes at
    // its first use.
    async fn shadow_places(
        &self,
        hold: &KeyHold<'_, SessionId>,
    ) -> Result<Arc<Mutex<ShadowPlaces>>, WindowFailure> {
        let session_id = *hold.key();
        if let Some(places) = lock(&self.shadow_places).get(&session_id) {
            return Ok(Arc::clone(places));
        }
        let folders = self.shadow_folders(hold).await?;
        let owner_folder = session_storage_folder(&self.data_folder, &session_id);
        let places = self
            .packing
            .folder_work()
            .run_blocking(move || ShadowPlaces::open(&owner_folder, session_id, folders))
            .await?
            .map_err(WindowFailure::ShadowPlaces)?;
        let places = Arc::new(Mutex::new(places));
        lock(&self.shadow_places).insert(session_id, Arc::clone(&places));
        Ok(places)
    }

    // Spawns `work` as a call's work the stop waits for, ended where it stands by `cut` and never
    // polled once it fired, so no blocking file call begins past the cut.
    fn spawn_until_cut<Answer: Send + 'static>(
        &self,
        work: impl Future<Output = Answer> + Send + 'static,
    ) -> JoinHandle<Option<Answer>> {
        let cut = self.cut.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                () = cut.cancelled() => None,
                answer = work => Some(answer),
            }
        })
    }
}

// Where `session_id`'s window runs: its newest checkpoint, and the checkout of `apart_run`, else
// of that checkpoint's run, else, for a chat, its managed workspace.
fn read_window_place(
    reader: &Connection,
    session_id: SessionId,
    apart_run: Option<RunId>,
    caller: Option<RunId>,
) -> Result<WindowPlace, WindowFailure> {
    let snapshot = reader.unchecked_transaction()?;
    // Before the first checkpoint there is no coverage to lose.
    let Some(newest) = newest_checkpoint(reader, session_id)? else {
        return Ok(WindowPlace::Refused(CommandWindowRefusal::NoCheckpoint));
    };
    let checkpoint = newest.checkpoint;
    let run_id = apart_run.unwrap_or(checkpoint.run_id);
    let Some(checkout) = read_command_checkout(reader, session_id, RunContextKey::from(run_id))?
    else {
        return Ok(WindowPlace::Refused(CommandWindowRefusal::NoCheckout));
    };
    // The checkpoint still owns the undo images. Missing evidence about a separate
    // caller's checkout disables automatic recovery without losing those images.
    let can_compare = caller.is_some_and(|caller| {
        uses_checkout(reader, caller, run_id, &checkout)
            .inspect_err(|error| {
                tracing::warn!(
                    %session_id,
                    error = error as &(dyn std::error::Error + 'static),
                    "could not verify the caller's checkout"
                )
            })
            .unwrap_or(false)
    });
    let main_checkout = operations::main_checkout(reader, session_id, &checkout);
    snapshot.commit()?;
    Ok(WindowPlace::Found {
        main_checkout,
        run_id,
        checkpoint_id: checkpoint.checkpoint_id,
        checkout: Box::new(checkout),
        can_compare,
    })
}

// The opening of `window_id` under `checkpoint_id` for `start`'s command, with no before-capture.
fn bare_opening(
    window_id: CommandWindowId,
    checkpoint_id: SnapshotId,
    start: CommandWindowStart,
) -> CommandWindowOpening {
    CommandWindowOpening {
        window_id,
        checkpoint_id,
        apart_run: start.apart_run,
        executing_run_id: start.executing_run_id,
        tree_before: None,
        head_before: None,
        commit_before: None,
        git_common_dir: None,
        ignored_folders: Vec::new(),
        repo_mount_id: None,
        command: start.command,
        tool_call_id: start.tool_call_id,
    }
}

// The store's id of the port's `window`, `None`, logged, for one no open of this service named.
fn store_window_id(window: &PortWindowId) -> Option<CommandWindowId> {
    match CommandWindowId::parse(window.as_str()) {
        Ok(window_id) => Some(window_id),
        Err(error) => {
            tracing::warn!(
                window = window.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "a command window's call named a window no open named"
            );
            None
        }
    }
}

// The close of `window_id` with no after-capture, covered as `is_covered` says.
fn uncovered_closing(window_id: CommandWindowId, is_covered: bool) -> CommandWindowClosing {
    CommandWindowClosing {
        window_id,
        comparison: None,
        tree_after: None,
        head_after: None,
        commit_after: None,
        is_covered,
    }
}

// A failed close discards provisional results in the same transaction as the links.
// An unrun command has only its opening shadows and can leave them current.
fn uncovered_close_statements(
    window_id: CommandWindowId,
    session: SessionId,
    is_covered: bool,
) -> Vec<WriteStatement> {
    let mut statements = vec![close_command_window_statement(&uncovered_closing(
        window_id, is_covered,
    ))];
    if !is_covered {
        statements.push(retire_window_shadows_statement(session, window_id));
    }
    statements.push(unlink_window_shadows_statement(window_id));
    statements
}

// The rows of a shadow just taken: its session's folder on another volume where the take named
// one, and the shadow as its path's current one.
fn push_taken_shadow(
    statements: &mut Vec<WriteStatement>,
    shadow: &Shadow,
    volume_folder: Option<&VolumeFolder>,
) {
    if let Some(folder) = volume_folder {
        statements.push(insert_volume_folder_statement(shadow.session_id, folder));
    }
    statements.push(insert_current_shadow_statement(shadow));
}

fn capture_failed(failure: WindowFailure) -> CommandWindowOpenError {
    CommandWindowOpenError::CaptureFailed(Box::new(failure))
}
#[cfg(test)]
mod tests;
