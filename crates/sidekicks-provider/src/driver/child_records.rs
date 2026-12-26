//! The daemon's record of the provider processes it starts as its own children, which the next
//! start's sweep ends when a daemon dies without reaping them, and the start of a child recorded
//! in it: the intent made durable before the start with the nonce in the child's environment, the
//! child once it runs, and its end once its reap sees it. A lasting service, which outlives the
//! daemon by design, keeps its own record and never starts through it.

use std::error::Error;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use process_wrap::tokio::ChildWrapper;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_platforms::{
    ChildTree, SecretPipe, Spawner, end_processes, is_native_spawn_refusal,
    wrap_leading_child_command,
};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::account::read_folder::ReadFolderSelection;
use crate::driver::contract::account::WindowTurnReceipt;
use crate::driver::session_control::held_run_continue::ContinueDispatch;

pub mod nonce_search;

/// The environment variable that carries a recorded child's nonce, by which the sweep recognizes
/// the child and every process it started.
pub const SPAWN_NONCE_ENVIRONMENT_NAME: &str = "SIDEKICKS_SPAWN_NONCE";

/// The daemon's durable record of its own children. The daemon's start opens it, sweeping what a
/// former run left, before any driver is built, and hands it to every driver at build.
pub trait DaemonChildRecords: Send + Sync {
    /// Durably records that a child is about to start, and answers the nonce its environment
    /// carries under [`SPAWN_NONCE_ENVIRONMENT_NAME`]. Fails when the nonce cannot be drawn or the
    /// record written, and then the child must not start.
    fn prepare_spawn(&self) -> BoxFuture<'_, Result<String, Box<dyn Error + Send + Sync>>>;

    /// Records the started child `process_id` under `nonce`. Fails when it cannot be recorded, and
    /// the caller then ends the child, so no child runs unrecorded.
    fn complete_spawn<'call>(
        &'call self,
        nonce: &'call str,
        process_id: u32,
    ) -> BoxFuture<'call, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Forgets the child recorded under `nonce` once it has ended. A failed write is logged, and
    /// the next start's sweep finds the child gone.
    fn retire<'call>(&'call self, nonce: &'call str) -> BoxFuture<'call, ()>;
}

/// A child of the daemon started through [`spawn_recorded_child`]: the child, leading a process
/// group of its own, and its entry in the records, which its reap retires.
pub struct RecordedChild {
    /// The child.
    pub child: Box<dyn ChildWrapper>,
    /// Its entry in the daemon's child records.
    pub record: ChildRecord,
}

/// One child's entry in the daemon's child records.
pub struct ChildRecord {
    records: Arc<dyn DaemonChildRecords>,
    intent: Arc<ChildIntent>,
}

/// The durable intent being prepared on the spawner thread.
pub struct ChildIntent {
    nonce: String,
    dispatched: AtomicBool,
    temporary: OnceLock<ReadFolderSelection>,
    continuation: OnceLock<ContinueDispatch>,
    window: OnceLock<WindowTurnReceipt>,
}

impl ChildIntent {
    /// Require the account's consent immediately before spawning a paid command.
    /// Fails if another receipt is already bound to the child.
    pub fn carry_window(&self, receipt: WindowTurnReceipt) -> io::Result<()> {
        self.window
            .set(receipt)
            .map_err(|_| io::ErrorKind::AlreadyExists.into())
    }

    /// This child receives a held answer in its launch environment. A cancelled
    /// waiter cannot decide whether the native spawn actually ran.
    pub fn carry_continue(&self, dispatch: ContinueDispatch) -> io::Result<()> {
        self.continuation
            .set(dispatch)
            .map_err(|_| io::ErrorKind::AlreadyExists.into())
    }

    /// The nonce the child inherits.
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// Keep a private native read folder until this record retires. Refuse a late
    /// launch, another selection, or a folder managed by a different owner.
    pub fn hold_read_folder(&self, folder: ReadFolderSelection) -> io::Result<()> {
        folder.hold_for_child()?;
        if let Err(extra) = self.temporary.set(folder) {
            extra.release_child();
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(())
    }
}

// The caller can disappear even after the worker has returned a recorded child.
struct Handoff(Option<RecordedChild>);

/// A failed launch that could not confirm the child tree's end. Clones retry the
/// same original tree and record. A lost worker cannot provide a receipt.
#[derive(Clone, thiserror::Error)]
#[error("the daemon could not confirm that its started child stopped")]
pub struct UnconfirmedChild {
    #[source]
    cause: Arc<io::Error>,
    pending: Option<Arc<Mutex<Option<ReapingChild>>>>,
}

struct ReapingChild {
    tree: Option<ChildTree>,
    retirement: BoxFuture<'static, ()>,
}

/// A secret a child is handed on a pipe it inherits, which no variable and no argument carries.
pub struct ChildSecret {
    /// The system's pipe the secret is handed on.
    pub pipe: SecretPipe,
    /// The variable naming the pipe's descriptor in the child's environment.
    pub variable: &'static str,
    /// The secret.
    pub secret: SecretString,
}

/// Child records that record nothing, for the tests whose drivers start no child a sweep follows.
#[cfg(any(test, feature = "test-support"))]
pub struct UnrecordedChildren;

/// Starts `command` on `spawner`'s thread as a child of the daemon leading a process group of its
/// own, so the sweep's kill and its end of survivors reach what the child started, while the
/// daemon's own stop reaches the child alone, with `secret` handed on its pipe where given;
/// recorded in `records` across the start. When supplied, `verify` runs after the durable intent
/// and the spawner queue wait. The final `prepare` sees the nonce and may reject
/// the launch before spawn. Fails with the record's error, the pipe's, the spawn's
/// or the spawner's. An unconfirmed post-spawn failure carries [`UnconfirmedChild`].
pub async fn spawn_recorded_child(
    spawner: &Spawner,
    records: &Arc<dyn DaemonChildRecords>,
    command: Command,
    secret: Option<ChildSecret>,
    verify: Option<BoxFuture<'static, io::Result<()>>>,
    prepare: impl FnOnce(&mut Command, &ChildIntent) -> io::Result<()> + Send + 'static,
) -> io::Result<RecordedChild> {
    // The intent write, queued dispatch and recording have one owner even if
    // the waiter leaves. Only the waiter can claim the completed handoff.
    let cancel = CancellationToken::new();
    let _withdraw = cancel.clone().drop_guard();
    let owner = tokio::spawn(record_child(
        spawner.clone(),
        Arc::clone(records),
        command,
        secret,
        verify,
        prepare,
        cancel,
    ));
    let handoff = owner
        .await
        .map_err(|error| UnconfirmedChild::failure(io::Error::other(error), None))??;
    Ok(handoff.claim())
}

async fn record_child(
    spawner: Spawner,
    records: Arc<dyn DaemonChildRecords>,
    mut command: Command,
    secret: Option<ChildSecret>,
    verify: Option<BoxFuture<'static, io::Result<()>>>,
    prepare: impl FnOnce(&mut Command, &ChildIntent) -> io::Result<()> + Send + 'static,
    cancel: CancellationToken,
) -> io::Result<Handoff> {
    let nonce = records.prepare_spawn().await.map_err(io::Error::other)?;
    let intent = Arc::new(ChildIntent {
        nonce,
        dispatched: AtomicBool::new(false),
        temporary: OnceLock::new(),
        continuation: OnceLock::new(),
        window: OnceLock::new(),
    });
    let record = ChildRecord {
        records,
        intent: Arc::clone(&intent),
    };
    let verify = verify.map(|verify| {
        let waiter = cancel.clone();
        Box::pin(async move {
            waiter
                .run_until_cancelled(verify)
                .await
                .ok_or(io::ErrorKind::Interrupted)?
        }) as BoxFuture<'static, io::Result<()>>
    });
    // Set last, so no variable the command already carries replaces it.
    command.env(SPAWN_NONCE_ENVIRONMENT_NAME, intent.nonce());
    let daemon_pid = std::process::id();
    // A wrapper can fail after the child starts, losing the only handle.
    let spawned = spawner
        .run_checked(verify, move || {
            // A pending job can outlive the requesting future. Run its gate
            // after the queue wait, on the thread that starts the process.
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            prepare(&mut command, &intent)?;
            let spawn = |command| {
                wrap_leading_child_command(command, daemon_pid).spawn_with(|native| {
                    if cancel.is_cancelled() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    // Pipe setup can fail after the OS created a child. A private
                    // folder needs positive refusal evidence before it can be released.
                    if let Some(window) = intent.window.get() {
                        window.begin_turn()?;
                    }
                    intent.dispatched.store(true, Ordering::Release);
                    let continuation = intent.continuation.get();
                    if let Some(dispatch) = continuation {
                        dispatch.queued();
                    }
                    native.spawn().inspect_err(|error| {
                        if (intent.temporary.get().is_none() && continuation.is_none())
                            || is_native_spawn_refusal(error)
                        {
                            intent.dispatched.store(false, Ordering::Release);
                            if let Some(dispatch) = continuation {
                                dispatch.refused();
                            }
                        }
                    })
                })
            };
            match secret {
                // The one place the secret is read out, on the thread that starts its child.
                Some(secret) => secret.pipe.spawn_with_secret(
                    command,
                    secret.variable,
                    secret.secret.expose_secret().as_bytes(),
                    spawn,
                ),
                None => spawn(command),
            }
        })
        .await
        .and_then(|spawned| spawned);
    let mut handoff = match spawned {
        Ok(child) => Handoff(Some(RecordedChild { child, record })),
        Err(error) if record.intent.dispatched.load(Ordering::Acquire) => {
            return Err(UnconfirmedChild::failure(error, None));
        }
        Err(error) => {
            record.retire().await;
            return Err(error);
        }
    };
    let RecordedChild { child, record } = handoff.0.as_mut().expect("the child is unclaimed");
    let recorded = match child.id() {
        Some(process_id) => record
            .records
            .complete_spawn(record.intent.nonce(), process_id)
            .await
            .map_err(io::Error::other),
        None => Err(io::Error::other("the child started with no process id")),
    };
    match recorded {
        Ok(()) => Ok(handoff),
        Err(error) => {
            let mut reaping = ReapingChild::new(handoff.claim());
            if let Err(end) = reaping.reap().await {
                report_unreaped(&end);
                return Err(UnconfirmedChild::failure(error, Some(reaping)));
            }
            Err(error)
        }
    }
}

impl ChildRecord {
    /// Whether the child and its descendants share a private read folder that
    /// must stay in place until the whole tree has ended.
    pub fn holds_read_folder(&self) -> bool {
        self.intent.temporary.get().is_some()
    }

    /// Ends jobs that left the launcher's process tree. Wait for this before retiring a
    /// protected terminal so a failed sweep still leaves its record for recovery.
    pub(crate) async fn end_detached_jobs(&self) -> io::Result<()> {
        // Check once more after the kills for a child forked during the first pass.
        for _ in 0..2 {
            let ids = nonce_search::carriers(self.intent.nonce.clone()).await?;
            if ids.is_empty() {
                return Ok(());
            }
            let nonce = self.intent.nonce.clone();
            end_processes(ids, move |id| nonce_search::pin_carrier(id, &nonce)).await?;
        }
        if nonce_search::is_carried(self.intent.nonce.clone()).await? {
            return Err(io::Error::other(
                "a protected terminal left a running process",
            ));
        }
        Ok(())
    }

    /// Forgets the child, once its reap saw it end.
    pub async fn retire(self) {
        if let Some(folder) = self.intent.temporary.get() {
            folder.release_child();
        }
        self.records.retire(self.intent.nonce()).await;
    }
}

impl ReapingChild {
    fn new(child: RecordedChild) -> Self {
        Self {
            tree: Some(ChildTree::from_process(child.child)),
            retirement: Box::pin(child.record.retire()),
        }
    }

    // A stop deadline can cut either wait. Resume retirement without signaling
    // again once the original process group has been reaped.
    async fn reap(&mut self) -> io::Result<()> {
        if let Some(tree) = &mut self.tree {
            tree.end_tree().await?;
            self.tree = None;
        }
        self.retirement.as_mut().await;
        Ok(())
    }
}

impl Handoff {
    fn claim(mut self) -> RecordedChild {
        self.0.take().expect("the child is claimed once")
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        let Some(child) = self.0.take() else {
            return;
        };
        let mut reaping = ReapingChild::new(child);
        // Outside the runtime the tree's drop still kills and the sweep keeps the intent.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn(async move {
                if let Err(error) = reaping.reap().await {
                    report_unreaped(&error);
                }
            }));
        }
    }
}

impl UnconfirmedChild {
    fn failure(cause: io::Error, pending: Option<ReapingChild>) -> io::Error {
        io::Error::new(
            cause.kind(),
            Self {
                cause: Arc::new(cause),
                pending: pending.map(|child| Arc::new(Mutex::new(Some(child)))),
            },
        )
    }

    /// Recover the original receipt from a failed [`spawn_recorded_child`] call.
    pub fn from_error(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref::<Self>().cloned()
    }

    /// End the original tree and retire its intent. Fail if the worker was lost
    /// or the tree still cannot be reaped, retaining the same receipt for retry.
    pub async fn retry(&self) -> io::Result<()> {
        let Some(pending) = &self.pending else {
            return Err(io::Error::other(Arc::clone(&self.cause)));
        };
        let mut held = pending.lock().await;
        if let Some(child) = held.as_mut() {
            child.reap().await?;
            *held = None;
        }
        Ok(())
    }
}

impl fmt::Debug for UnconfirmedChild {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UnconfirmedChild")
            .field("cause", &self.cause)
            .finish_non_exhaustive()
    }
}

fn report_unreaped(error: &io::Error) {
    tracing::warn!(
        error = error as &(dyn Error + 'static),
        "a child could not be reaped, keeping its intent for the next sweep"
    );
}

#[cfg(any(test, feature = "test-support"))]
impl DaemonChildRecords for UnrecordedChildren {
    fn prepare_spawn(&self) -> BoxFuture<'_, Result<String, Box<dyn Error + Send + Sync>>> {
        Box::pin(async { Ok("unrecorded".to_owned()) })
    }

    fn complete_spawn<'call>(
        &'call self,
        _nonce: &'call str,
        _process_id: u32,
    ) -> BoxFuture<'call, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async { Ok(()) })
    }

    fn retire<'call>(&'call self, _nonce: &'call str) -> BoxFuture<'call, ()> {
        Box::pin(async {})
    }
}
