//! The turn-end capture: at each committed turn end of a run bound to a checkout, the checkout is
//! recorded as a turn snapshot in the session's capture folder, under the run's epoch and the run
//! position the turn's opening message took in it, both read from the log, so a capture after a
//! restart or a rollback lands where the log says the turn stands. A follower of every session's
//! events spawns each end's capture off the writer's pump. A turn end whose checkout did not read
//! or whose capture step failed is recorded with why, so an undo's dry run names it. A run with no
//! execution context, as a chat's own folder runs, captures and records nothing.
//!
//! Each run keeps a mark, the sequence in its session's log it is settled through: every turn end
//! of the run at or before it was captured, owed nothing or recorded for good. A turn end the
//! service did not settle, for any cause, stays past its run's mark, and the next start's pass,
//! which lists them once that start's recovery pass has marked each damaged session, records it as
//! stopped unless its ref is there. One whose capture the pass cannot check, its capture folder,
//! refs or checkout not reading for a cause that can pass, a damaged history among them, is
//! recorded unchecked and holds its run's mark below it, so each later start checks it again; a
//! run whose capture folder does not read holds back only its own turn ends. A pass whose read of
//! the turn ends fails fails the dry run's wait, and each hourly sweep reads them again until they
//! list; a pass the stop cuts fails the wait too. The marks are written at the pass's end, at each
//! hourly sweep and at the stop, and a run's entry goes once its mark is written with nothing of
//! it unsettled.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::{
    EpochPosition, TURN_END_EVENT_TYPES, TURN_STARTED_EVENT_TYPE,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::messages::WriteJob;
use sidekicks_store::database::writer::{DatabaseWriter, PendingWrite, WriteError};
use sidekicks_store::events::session::followers::{
    CommittedEvent, FollowerAttachment, SessionEventFollowers,
};
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::turn_snapshot::diagnostics::CaptureStep;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::{
    TurnSnapshotCaptureInput, TurnSnapshotCaptureOutcome, TurnSnapshotService, WrittenTurnSnapshot,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::checkpoints::schema::UncapturedTurnCause;
use crate::checkpoints::store::uncovered::insert_uncaptured_turn_statement;
use crate::run::checkout::{RunCheckout, read_run_checkout};
use crate::run::superseded::SupersededTurnsReadError;
use crate::transcript::turn_attribution::{RunTurnReads, TurnAttributionError};

mod last_run;
pub use self::last_run::LastRunReadError;
use self::last_run::log_marks_unwritten;

/// The statements a turn end's capture prepares on a pooled connection: the run's checkout and
/// place, the turn's start sequence, the rollbacks, starts and steers
/// behind its standing, and the turn ends past each run's mark.
pub const TURN_CAPTURE_STATEMENT_CAPACITY: usize = 5;

// The sequence of the run's start of the turn, spelled as the unique index on turn starts spells
// its predicate.
static SELECT_TURN_START_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence FROM session_events
  WHERE category = '{}'
    AND type = '{TURN_STARTED_EVENT_TYPE}'
    AND run_id = @run_id
    AND turn_number = @turn_number",
        EventCategory::RunLifecycle.as_str()
    )
});

/// Why a turn end's checkout could not be read; that end is not captured.
#[derive(Debug, thiserror::Error)]
enum TurnCheckoutReadError {
    /// The read pool did not run the read.
    #[error("the read pool did not run the turn end's read")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused a read, or a stored column does not read as its type.
    #[error("the run's checkout or its turn's start could not be read")]
    Read(#[from] rusqlite::Error),
    /// Where the run stood once the turn started could not be read from its log.
    #[error(transparent)]
    Standing(#[from] TurnAttributionError),
    /// The log holds no start of the ended turn.
    #[error("the log holds no start of the ended turn")]
    TurnStartAbsent,
    /// The session's history is damaged at or before the turn's start, so where the turn stood
    /// reads short of it.
    #[error("the session's history is damaged at or before the turn's start")]
    HistoryDamaged,
}

/// Proof that the start's pass over the turn ends the last run left has ended, each recorded,
/// which only [`TurnCapture::wait_for_last_run`] hands out.
#[derive(Clone, Copy, Debug)]
pub struct LastRunSettled {
    _waited: (),
}

/// Why the start's pass did not settle the turn ends the last run left, so a dry run would leave
/// unnamed the turn ends it records.
#[derive(Clone, Debug, thiserror::Error)]
pub enum LastRunUnreadError {
    /// The pass's read of them failed; the hourly sweep reads them again until they list.
    #[error("the turn ends the last run left could not be read, so the dry run cannot name them")]
    Read(#[source] Arc<LastRunReadError>),
    /// The captures stopped before the pass ended; the next start's pass settles them.
    #[error(
        "the captures stopped before the turn ends the last run left were settled, so the dry run \
         cannot name them"
    )]
    Stopped,
}

// Where the start's pass over the turn ends the last run left stands.
enum LastRunPass {
    /// Waiting for the start's recovery pass, or reading or settling them.
    Running,
    /// Ended.
    Settled,
    /// Did not settle them, its read having failed or the captures having stopped first.
    Unread(LastRunUnreadError),
}

#[cfg(test)]
impl LastRunSettled {
    /// The proof for a fixture that starts no capture, so no pass is owed.
    pub(crate) fn without_capture() -> Self {
        Self { _waited: () }
    }
}

// A committed turn end the capture records the checkout at, with its place in its session's log.
#[derive(Clone, Copy, Debug)]
struct TurnEnding {
    session_id: SessionId,
    sequence: u64,
    run_id: RunId,
    turn_number: SafeInt<1>,
    ended_at: Timestamp,
}

// What a turn end's capture reads: where the run works, the place git runs for, and the epoch and
// run position the ended turn started at.
struct TurnCheckout {
    checkout: RunCheckout,
    turn: EpochPosition,
}

// A fork only waits on a live attempt for its own turn. Replayed
// entries and ends heard after shutdown have no task to wait on.
struct PendingCapture {
    turn_number: SafeInt<1>,
    finished: CancellationToken,
}

// Where one run's turn ends stand in this service's run: those taken and not yet settled, the
// latest settled, the mark last written, and whether a stored turn end of it did not read, which
// holds its mark where it stands.
#[derive(Default)]
struct RunTurnEnds {
    unsettled: BTreeMap<u64, Option<PendingCapture>>,
    latest_settled: Option<u64>,
    written_mark: Option<u64>,
    has_unreadable_end: bool,
}

// Every run's turn ends, under one lock, with whether the captures have stopped, whether the
// start's pass has listed the turn ends the last run left, before which no mark is written, and,
// until the pass lists them, the first turn end the follow heard in each session.
#[derive(Default)]
struct TurnEnds {
    is_stopped: bool,
    is_last_run_listed: bool,
    first_heard: Option<HashMap<SessionId, u64>>,
    runs: HashMap<RunId, RunTurnEnds>,
}

/// Records the checkout at each committed turn end of a run bound to one, each such turn end it
/// could not capture, and each the last run left unsettled, from [`TurnCapture::start`] until
/// [`TurnCapturing::finish`].
pub struct TurnCapture {
    pool: Arc<DatabaseReadPool>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    snapshots: Arc<TurnSnapshotService>,
    writer: Arc<DatabaseWriter>,
    data_folder: PathBuf,
    /// Every capture under way, its pack and record included, and the start's pass.
    captures: TaskTracker,
    /// Cuts every task `captures` tracks.
    cut: CancellationToken,
    /// Cuts the start's pass alone, a child of `cut`.
    last_run_cut: CancellationToken,
    turn_ends: Mutex<TurnEnds>,
    /// Where the start's pass stands.
    last_run_pass: watch::Sender<LastRunPass>,
}

/// The follow of every session's committed turn ends and the captures they started, from
/// [`TurnCapture::start`] until it is dropped, which detaches it.
pub struct TurnCapturing {
    /// Hears every committed turn end; dropping it detaches.
    _attachment: FollowerAttachment,
    capture: Arc<TurnCapture>,
}

impl TurnCapturing {
    /// Stops capturing and settles once every capture under way has ended, none cut short, since a
    /// capture cut mid-way leaves its scratch index behind. The start's pass, which only reads and
    /// records, is cut, since its flush may wait on a file check the stop ends; what it left is
    /// read again at the next start. A turn end heard from here on is left past its run's mark.
    pub async fn stop_capturing(&self) {
        self.capture.stop_taking();
        self.capture.last_run_cut.cancel();
        self.capture.captures.close();
        self.capture.captures.wait().await;
    }

    /// Cuts every capture, pack, record and the start's pass still running, and every fold and
    /// workflow pack the captures' packing runs off a caller's path, so no git writes into an
    /// owner's folder once this ends, and stops capturing where
    /// [`TurnCapturing::stop_capturing`] has not; the cut is made before the first await.
    pub fn cut(&self) {
        let capture = &self.capture;
        capture.stop_taking();
        capture.cut.cancel();
        capture.captures.close();
        capture.snapshots.packing().folder_work().cut();
    }

    /// Waits with no bound for every copy holding git's index lock in a person's repository to end,
    /// for a stop whose bound [`TurnCapturing::finish`] spent; called once the captures are cut.
    pub async fn wait_for_index_locks(&self) {
        self.capture
            .snapshots
            .packing()
            .folder_work()
            .wait_for_index_lock_spans()
            .await;
    }

    /// Cuts as [`TurnCapturing::cut`] does and waits for every task it cut to end. Then queues
    /// the write of each run's mark, a turn end left unsettled staying past its run's mark, and
    /// waits out the file work the packing records, every capture's, pack's, fold's, sweep's,
    /// edit copy's and command window's, so nothing writes into an owner's folder once this
    /// answers. Answers the queued marks' write, which the caller settles once the database
    /// file has closed.
    pub async fn finish(&self) -> QueuedMarksWrite {
        self.cut();
        self.capture.captures.wait().await;
        // Queued, not waited for here: a write held for the file's check would spend the stop's
        // bound, and the file's close commits it or fails it.
        let marks = QueuedMarksWrite(
            self.capture
                .enqueue_marks()
                .map(|(_marks, pending)| pending),
        );
        self.capture.snapshots.packing().end_folder_work().await;
        marks
    }
}

/// The write of each run's mark a stop queued, which the database file's close commits or fails.
#[must_use = "a dropped write still lands, but its failure goes unlogged"]
pub struct QueuedMarksWrite(Option<PendingWrite>);

impl QueuedMarksWrite {
    /// Waits for the write's answer, which comes by the database file's close at the latest, and
    /// logs a write not kept.
    pub async fn settle(self) {
        if let Some(pending) = self.0
            && let Err(error) = pending.await
        {
            log_marks_unwritten(&error);
        }
    }
}

impl TurnCapture {
    /// Reads saved turn trees during recovery, through the same service that wrote them.
    pub(crate) fn snapshots(&self) -> &Arc<TurnSnapshotService> {
        &self.snapshots
    }

    /// The capture reading runs and their logs through `pool`, no log read passing where
    /// `read_damaged_from_sequence` stops a damaged session, capturing through `snapshots` into
    /// each session's storage folder under `data_folder`, and recording each turn end it could not
    /// capture and each run's mark through `writer`.
    pub fn new(
        pool: Arc<DatabaseReadPool>,
        read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
        snapshots: Arc<TurnSnapshotService>,
        writer: Arc<DatabaseWriter>,
        data_folder: PathBuf,
    ) -> Self {
        let cut = CancellationToken::new();
        Self {
            pool,
            read_damaged_from_sequence,
            snapshots,
            writer,
            data_folder,
            captures: TaskTracker::new(),
            last_run_cut: cut.child_token(),
            cut,
            turn_ends: Mutex::new(TurnEnds {
                first_heard: Some(HashMap::new()),
                ..TurnEnds::default()
            }),
            last_run_pass: watch::Sender::new(LastRunPass::Running),
        }
    }

    /// Follows every committed turn end of `followers` at once, spawning each end's capture, then
    /// spawns the pass that settles each turn end the last run left past its run's mark, which
    /// lists them only once `recovered` answers, the start's recovery pass having marked each
    /// damaged session, all on the runtime this is called inside, the daemon's. The pass waits
    /// for no write the start owes.
    pub fn start(
        self: &Arc<Self>,
        followers: &Arc<SessionEventFollowers>,
        recovered: impl Future<Output = ()> + Send + 'static,
    ) -> TurnCapturing {
        let runtime = Handle::current();
        let capture = Arc::clone(self);
        let spawn_runtime = runtime.clone();
        // Runs on the writer's pump, so it only spawns.
        let attachment = followers.follow_all(move |event| {
            if let Some(ending) = turn_ending_of(event) {
                capture.take_end(ending, &spawn_runtime);
            }
            Ok(())
        });
        // After the follow attaches, so each turn end is the follow's or the pass's.
        // Keep the large pass off the stack as the recovery gate and task tracker take it.
        let settling = Box::pin(Arc::clone(self).settle_last_run());
        let settling = async move {
            recovered.await;
            settling.await;
        };
        self.spawn_until_cut(&self.last_run_cut, settling, &runtime);
        TurnCapturing {
            _attachment: attachment,
            capture: Arc::clone(self),
        }
    }

    /// Waits until the start's pass has recorded every turn end the last run left, so a dry run
    /// read after it names each, and answers the proof the dry run's read takes. Fails with
    /// [`LastRunUnreadError::Read`] while the pass's read of those turn ends has failed, until a
    /// sweep's read of them lists them, a reader waiting while that read runs waiting for its
    /// end, and with [`LastRunUnreadError::Stopped`] once the captures stopped before the pass
    /// ended.
    pub async fn wait_for_last_run(&self) -> Result<LastRunSettled, LastRunUnreadError> {
        let mut pass = self.last_run_pass.subscribe();
        let ended = pass
            .wait_for(|pass| !matches!(pass, LastRunPass::Running))
            .await
            .expect("the capture holds the sender, so it outlives the wait");
        match &*ended {
            LastRunPass::Unread(error) => Err(error.clone()),
            // The wait answers only once the pass is no longer running.
            LastRunPass::Running | LastRunPass::Settled => Ok(LastRunSettled { _waited: () }),
        }
    }

    /// Reads the turn ends the last run left again where the start's read of them failed, and
    /// settles them as the start's pass does, answering once that pass has ended; does nothing
    /// once they were listed or the captures have stopped.
    pub(crate) async fn settle_last_run_again(self: &Arc<Self>) {
        {
            let turn_ends = lock(&self.turn_ends);
            let is_unread = !turn_ends.is_stopped
                && self.last_run_pass.send_if_modified(|pass| {
                    let is_unread = matches!(pass, LastRunPass::Unread(_));
                    if is_unread {
                        *pass = LastRunPass::Running;
                    }
                    is_unread
                });
            if !is_unread {
                return;
            }
        }
        let settling = Box::pin(Arc::clone(self).settle_last_run());
        self.spawn_until_cut(&self.last_run_cut, settling, &Handle::current());
        let mut pass = self.last_run_pass.subscribe();
        drop(
            pass.wait_for(|pass| !matches!(pass, LastRunPass::Running))
                .await
                .expect("the capture holds the sender, so it outlives the wait"),
        );
    }

    // Takes no capture from here on and fails a reader still waiting on the start's pass, which
    // the stop cuts, under the lock a sweep's read of the last run's turn ends begins under, so
    // none begins past it.
    fn stop_taking(&self) {
        let mut turn_ends = lock(&self.turn_ends);
        turn_ends.is_stopped = true;
        self.last_run_pass.send_if_modified(|pass| {
            let is_running = matches!(pass, LastRunPass::Running);
            if is_running {
                *pass = LastRunPass::Unread(LastRunUnreadError::Stopped);
            }
            is_running
        });
    }

    /// Wait for a committed turn's in-flight attempt, without waiting for
    /// its pack. Only the bound snapshot itself can prove success.
    pub(crate) async fn wait_for_capture(&self, run_id: RunId, turn_number: SafeInt<1>) {
        // The caller can see a committed end before the writer has
        // delivered it to the follower that registers the capture.
        self.writer.flush().await;
        let finished = lock(&self.turn_ends).runs.get(&run_id).and_then(|run| {
            run.unsettled
                .values()
                .flatten()
                .find(|pending| pending.turn_number == turn_number)
                .map(|pending| pending.finished.clone())
        });
        if let Some(finished) = finished {
            finished.cancelled().await;
        }
    }

    // Lists `ending` as taken and spawns its capture, unless the captures have stopped, which
    // leaves it past its run's mark.
    fn take_end(self: &Arc<Self>, ending: TurnEnding, runtime: &Handle) {
        let mut turn_ends = lock(&self.turn_ends);
        if let Some(first_heard) = &mut turn_ends.first_heard {
            first_heard
                .entry(ending.session_id)
                .or_insert(ending.sequence);
        }
        let pending = (!turn_ends.is_stopped).then(|| PendingCapture {
            turn_number: ending.turn_number,
            finished: CancellationToken::new(),
        });
        let signal = pending
            .as_ref()
            .map(|capture| capture.finished.clone().drop_guard());
        let run = turn_ends.runs.entry(ending.run_id).or_default();
        run.unsettled.insert(ending.sequence, pending);
        if let Some(signal) = signal {
            self.spawn_until_cut(
                &self.cut,
                Arc::clone(self).capture_end(ending, signal),
                runtime,
            );
        }
    }

    // Spawns `work` on `runtime` as a task `captures` tracks, which `cut` ends where it stands and
    // never polls once it fired, so no capture begins its file work past the cut.
    fn spawn_until_cut(
        &self,
        cut: &CancellationToken,
        work: impl Future<Output = ()> + Send + 'static,
        runtime: &Handle,
    ) {
        let cut = cut.clone();
        let task = async move {
            tokio::select! {
                biased;
                () = cut.cancelled() => {}
                () = work => {}
            }
        };
        self.captures.spawn_on(task, runtime);
    }

    // Captures the checkout at `ending`, where its run has one, settling it once its ref is
    // written and before the pack, and records the end when it was not captured: a failed read is
    // logged once with its cause, and the snapshot service logs a failed capture.
    async fn capture_end(self: Arc<Self>, ending: TurnEnding, signal: DropGuard) {
        let _hold =
            match CaptureHold::session_if_present(&self.pool, &self.data_folder, ending.session_id)
                .await
            {
                Ok(Some(hold)) => hold,
                Ok(None) => {
                    self.forget(ending);
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        session_id = %ending.session_id,
                        error = &error as &(dyn Error + 'static),
                        "a turn could not start its capture"
                    );
                    self.record(ending, UncapturedTurnCause::CheckoutUnread, None)
                        .await;
                    return;
                }
            };
        let checkout = match self.read_checkout(ending).await {
            Ok(Some(checkout)) => checkout,
            Ok(None) => {
                self.forget(ending);
                return;
            }
            Err(error) => {
                log_checkout_unread(ending, &error);
                self.record(ending, UncapturedTurnCause::CheckoutUnread, None)
                    .await;
                return;
            }
        };
        // A turn end is too late to attribute a file's current state to an
        // individual tool. The file may have been saved independently since.
        let input = TurnSnapshotCaptureInput {
            checkout: checkout.checkout.capture(
                session_storage_folder(&self.data_folder, &ending.session_id),
                ending.ended_at,
            ),
            point: turn_point(ending, checkout.turn),
        };
        let WrittenTurnSnapshot { outcome, pack } = self
            .snapshots
            .write_turn_snapshot(checkout.checkout.place.as_ref(), &input)
            .await;
        match outcome {
            TurnSnapshotCaptureOutcome::Failed { failed_step, .. } => {
                let cause = UncapturedTurnCause::StepFailed;
                self.record(ending, cause, Some(failed_step)).await;
            }
            TurnSnapshotCaptureOutcome::Captured { .. }
            | TurnSnapshotCaptureOutcome::AlreadyCaptured { .. } => self.settle(ending),
        }
        drop(signal);
        if let Some(pack) = pack {
            pack.run().await;
        }
    }

    // The checkout `ending`'s run works in and where its turn started, `None` for a run with no
    // execution context, which owes no capture.
    async fn read_checkout(
        &self,
        ending: TurnEnding,
    ) -> Result<Option<TurnCheckout>, TurnCheckoutReadError> {
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        self.pool
            .read(ReadLength::Short, move |reader| {
                read_turn_checkout(reader, &*read_damaged_from_sequence, ending)
            })
            .await
    }

    // Writes `ending`'s row as not captured for `cause`, a cause recorded for good, and settles it
    // once the row is kept; a row the writer did not keep leaves it past its run's mark.
    async fn record(
        &self,
        ending: TurnEnding,
        cause: UncapturedTurnCause,
        failed_step: Option<CaptureStep>,
    ) {
        let statement = uncaptured_turn_statement(ending, cause, failed_step);
        if self.write_turn_row(ending, cause, statement).await {
            self.settle(ending);
        }
    }

    // Writes `statement`, which records `ending` as not captured for `cause` or settles its row,
    // answering whether the writer kept it; one not kept is logged.
    async fn write_turn_row(
        &self,
        ending: TurnEnding,
        cause: UncapturedTurnCause,
        statement: WriteStatement,
    ) -> bool {
        let job = WriteJob {
            statements: vec![statement],
            events: Vec::new(),
        };
        let written = match self.writer.enqueue(job, None) {
            Ok(pending) => pending.await.map(|_committed| ()),
            Err(error) => Err(error),
        };
        written
            .inspect_err(|error| log_unrecorded(ending, cause, error))
            .is_ok()
    }

    // Takes `ending` off its run's unsettled turn ends.
    fn settle(&self, ending: TurnEnding) {
        lock(&self.turn_ends)
            .runs
            .entry(ending.run_id)
            .or_default()
            .settle(ending.sequence);
    }

    // Takes `ending` off its run's turn ends with nothing settled, since its run has no execution
    // context and owes no capture, and drops the run's entry once nothing of it is left.
    fn forget(&self, ending: TurnEnding) {
        let mut turn_ends = lock(&self.turn_ends);
        if let Entry::Occupied(mut run) = turn_ends.runs.entry(ending.run_id) {
            run.get_mut().unsettled.remove(&ending.sequence);
            if run.get().is_spent() {
                run.remove();
            }
        }
    }
}

impl TurnCheckoutReadError {
    // Whether a later read may answer. The pool, a damaged history and every SQLite failure but a
    // stored value's conversion, a corrupt file included, may pass, so the turn end is checked
    // again; a turn start the log lacks or a stored value that does not read lasts.
    fn can_pass(&self) -> bool {
        match self {
            Self::Pool(_) | Self::HistoryDamaged => true,
            Self::Read(error)
            | Self::Standing(
                TurnAttributionError::Database(error)
                | TurnAttributionError::SupersededTurns(SupersededTurnsReadError::Database(error)),
            ) => !matches!(
                error,
                rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::IntegralValueOutOfRange(..)
                    | rusqlite::Error::InvalidColumnType(..)
            ),
            Self::Standing(
                TurnAttributionError::Rollback(_)
                | TurnAttributionError::SupersededTurns(SupersededTurnsReadError::Rollback(_))
                | TurnAttributionError::PayloadRunId { .. },
            )
            | Self::TurnStartAbsent => false,
        }
    }
}

impl RunTurnEnds {
    // Takes the turn end at `sequence` off the unsettled ones.
    fn settle(&mut self, sequence: u64) {
        self.unsettled.remove(&sequence);
        self.latest_settled = self.latest_settled.max(Some(sequence));
    }

    // The sequence the run is settled through: just before its first unsettled turn end, or its
    // latest settled one; `None` when neither says more than its stored mark, or a turn end of it
    // did not read.
    fn settled_through(&self) -> Option<u64> {
        if self.has_unreadable_end {
            return None;
        }
        match self.unsettled.first_key_value() {
            Some((first, _)) => first.checked_sub(1),
            None => self.latest_settled,
        }
    }

    // Whether nothing of the run is left to settle or to write: no turn end unsettled or unread,
    // and its latest settled one, where it has one, at or below its written mark.
    fn is_spent(&self) -> bool {
        self.unsettled.is_empty()
            && !self.has_unreadable_end
            && self.latest_settled <= self.written_mark
    }
}

// The insert of `ending`'s row as not captured for `cause`, with `failed_step` on a failed step.
fn uncaptured_turn_statement(
    ending: TurnEnding,
    cause: UncapturedTurnCause,
    failed_step: Option<CaptureStep>,
) -> WriteStatement {
    let ended_at = WireInstant::from_timestamp(ending.ended_at)
        .expect("the append path and the start's read take only an instant with a stored form");
    insert_uncaptured_turn_statement(
        ending.run_id,
        ending.turn_number,
        cause,
        failed_step,
        &ended_at,
        ending.sequence,
    )
}

// Logs that `ending`'s checkout could not be read with `error`, so it was not captured.
fn log_checkout_unread(ending: TurnEnding, error: &TurnCheckoutReadError) {
    tracing::warn!(
        session_id = %ending.session_id,
        run_id = %ending.run_id,
        turn_number = ending.turn_number.get(),
        error = error as &(dyn Error + 'static),
        "a turn end's checkout could not be read, so it was not captured"
    );
}

// Logs that `ending`'s row for `cause` was not written. Only a damaged file, which the recovery
// status reports, or a writer the stop has closed fails it; the turn end stays past its run's
// mark, so the next start reads it again.
fn log_unrecorded(ending: TurnEnding, cause: UncapturedTurnCause, error: &WriteError) {
    tracing::warn!(
        session_id = %ending.session_id,
        run_id = %ending.run_id,
        turn_number = ending.turn_number.get(),
        cause = <&'static str>::from(cause),
        error = error as &(dyn Error + 'static),
        "a turn end that was not captured could not be recorded"
    );
}

// The snapshot point of `ending`'s turn, which started at `turn`.
fn turn_point(ending: TurnEnding, turn: EpochPosition) -> RunSnapshotPoint {
    RunSnapshotPoint::Turn {
        run_id: ending.run_id,
        epoch: turn.epoch.0.get(),
        ordinal: turn.position.0.get(),
    }
}

// The turn end `event` is, where it is one of a run's turn ends.
fn turn_ending_of(event: &CommittedEvent) -> Option<TurnEnding> {
    let envelope = &event.envelope;
    if !TURN_END_EVENT_TYPES.contains(&envelope.event_type().as_str()) {
        return None;
    }
    let run = envelope.run()?;
    Some(TurnEnding {
        session_id: envelope.session_id(),
        sequence: event.sequence.get(),
        run_id: run.run_id,
        turn_number: run.turn_number?,
        ended_at: envelope
            .occurred_at
            .timestamp()
            .expect("the append path stores occurredAt in its normalized form, which parses"),
    })
}

// The checkout `ending`'s run works in and the turn its ended turn started at, on one connection;
// `None` for a run with no execution context. The turn is where the run stood just past the
// turn's own start, so a late end, or a turn re-executed after a cut, takes its own place.
fn read_turn_checkout(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    ending: TurnEnding,
) -> Result<Option<TurnCheckout>, TurnCheckoutReadError> {
    let Some(checkout) = read_run_checkout(reader, RunContextKey::from(ending.run_id))? else {
        return Ok(None);
    };
    let run_id = ending.run_id.text();
    let turn_start: i64 = reader
        .prepare_cached(&SELECT_TURN_START_SQL)?
        .query_row(
            named_params! {
                "@run_id": run_id.as_str(),
                "@turn_number": i64::from(ending.turn_number),
            },
            |row| row.get(0),
        )
        .optional()?
        .ok_or(TurnCheckoutReadError::TurnStartAbsent)?;
    if read_damaged_from_sequence(&ending.session_id)
        .is_some_and(|damaged_from| damaged_from <= turn_start)
    {
        return Err(TurnCheckoutReadError::HistoryDamaged);
    }
    let turn = RunTurnReads::new(reader, read_damaged_from_sequence).read_standing_before(
        &ending.session_id,
        &ending.run_id,
        turn_start + 1,
    )?;
    Ok(Some(TurnCheckout { checkout, turn }))
}

#[cfg(test)]
mod tests;
