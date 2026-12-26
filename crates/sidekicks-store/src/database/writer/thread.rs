//! The database writer's thread: it opens the one read-write connection, then runs each request
//! the write queue sends, one at a time: a batch as one transaction, each write in it under a
//! savepoint of its own, so a refused or failed write rolls back alone while the batch commits
//! whole or not at all; or a WAL checkpoint; or the repack; or the online copy, serving the
//! requests that come while it lives. It counts batches and committed writes, so a copy
//! names exactly the writes it holds. It closes its connection and exits once the queue lets it
//! go.

use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, DropBehavior, ErrorCode, InterruptHandle, Transaction, TransactionBehavior,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::scheduler::budget::ProcessorMeter;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::database::checkpoint::{CheckpointMode, CheckpointResult};
use crate::database::connection::writer_open::OPTIMIZE_SQL;
use crate::database::statement::run_statement;
use crate::database::writer::backup::{CopyOrder, LOCK_BOUND, ThreadServing, copy_database};
use crate::database::writer::messages::{
    BatchAnswer, BatchFailure, CheckpointAnswer, CheckpointReport, CommitPosition, CommittedBatch,
    FailedBatch, MeteredWrite, RequestedCheckpointAnswer, ThreadExit, ThreadRequest,
    WriteJobFailure, WriteJobOutcome, WriteRead,
};
use crate::database::writer::repack::repack;
use crate::database::writer::{CommitRead, ThreadStop, is_interrupt, sqlite_error_code};
use crate::events::content::codec::BodyEncoder;
use crate::events::session::insert::insert_session_event;

/// Prepared statements the connection keeps, least recently used dropped first; bounded, since a
/// caller may build its SQL.
const PREPARED_STATEMENT_CAPACITY: usize = 256;

// One write's savepoint: opened, released once its work is done, or rolled back and released.
const OPEN_JOB_SAVEPOINT_SQL: &str = "SAVEPOINT write_job";
const RELEASE_JOB_SAVEPOINT_SQL: &str = "RELEASE write_job";
const UNDO_JOB_SAVEPOINT_SQL: &str = "ROLLBACK TO write_job; RELEASE write_job";

const BATCH_OPERATION: &str = "running a write batch";
const CHECKPOINT_OPERATION: &str = "running a WAL checkpoint";
const OPTIMIZE_OPERATION: &str = "running PRAGMA optimize";
const CLOSE_OPERATION: &str = "closing the writer's connection";

/// The writer's position and the reads run after each batch with committed writes.
pub(super) struct ThreadCommits {
    /// All writes committed by this thread so far.
    pub(super) position: CommitPosition,
    after_commits: Vec<CommitRead>,
}

// How one write of a batch ended, as the batch sees it.
enum JobEnd {
    /// The write committed into the batch's transaction, or rolled back alone.
    Settled(WriteJobOutcome),
    /// The writer is stopping: the batch rolls back whole.
    Stopped,
    /// SQLite ended the batch's transaction itself while the write ran.
    TransactionEnded(Option<WriteJobFailure>),
    /// The write's savepoint could not be ended while the transaction stayed open.
    SavepointNotEnded {
        failure: Option<WriteJobFailure>,
        savepoint_failure: rusqlite::Error,
    },
}

// Why a write's own work stopped short.
enum JobFault {
    Stopped,
    Unkept(UnkeptWrite),
}

// A write none of which is kept, and why.
enum UnkeptWrite {
    Refused {
        statement_index: usize,
        row_count: usize,
    },
    Failed(WriteJobFailure),
}

impl ThreadCommits {
    /// No batch counted yet, each of `after_commits` run in order after each one that commits a
    /// write.
    pub(super) fn new(after_commits: Vec<CommitRead>) -> Self {
        Self {
            position: CommitPosition::default(),
            after_commits,
        }
    }

    // Count successful writes only after the enclosing transaction commits. Run the reads
    // once per such batch, collecting each failed read's name and failure in order.
    fn count_commit(
        &mut self,
        connection: &Connection,
        outcomes: &[WriteJobOutcome],
    ) -> Vec<(&'static str, rusqlite::Error)> {
        let writes = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, WriteJobOutcome::Committed { .. }))
            .count();
        if writes == 0 {
            return Vec::new();
        }
        self.position.batches += 1;
        self.position.writes += u64::try_from(writes).expect("a batch fits the writer's queue");
        self.after_commits
            .iter_mut()
            .filter_map(|commit_read| {
                (commit_read.read)(connection)
                    .err()
                    .map(|failure| (commit_read.name, failure))
            })
            .collect()
    }
}

/// The thread's body: runs `open`, answers `opened` with the connection's interrupt handle or the
/// open's failure, serves `requests` until the queue drops its sender, waiting on `runtime` only
/// while a copy's step meets a lock and counting `commits`, then closes the connection and answers
/// `exit` as its last act. A failed open ends the thread at once, `exit` unanswered.
pub(super) fn run<OpenError>(
    open: impl FnOnce() -> Result<Connection, OpenError>,
    opened: oneshot::Sender<Result<InterruptHandle, OpenError>>,
    requests: mpsc::Receiver<ThreadRequest>,
    stop: &ThreadStop,
    exit: oneshot::Sender<ThreadExit>,
    runtime: &Handle,
    mut commits: ThreadCommits,
) {
    let connection = match open() {
        Ok(connection) => connection,
        Err(open_failure) => {
            if opened.send(Err(open_failure)).is_err() {
                tracing::debug!("the writer's opener stopped waiting before the open failed");
            }
            return;
        }
    };
    connection.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CAPACITY);
    // An opener that stopped waiting dropped the request channel with it, so nothing is served and
    // the connection closes at once.
    if opened.send(Ok(connection.get_interrupt_handle())).is_ok() {
        serve(
            &connection,
            &mut BodyEncoder::new(),
            requests,
            stop,
            runtime,
            &mut commits,
        );
    }
    let closed = close(connection, stop.skips_checkpoint());
    if stop.is_cut_at_bound() && !stop.is_ended() {
        tracing::warn!(
            is_checkpoint_skipped = true,
            stop = "drain_bound",
            "the database writer closed without its checkpoint: the stop's bound interrupted a \
             write, and the next open replays the log"
        );
    }
    if exit.send(closed).is_err() {
        tracing::debug!("the database writer's queue stopped waiting before its thread exited");
    }
}

// Runs each request as it comes, until the queue drops its sender or stops waiting for answers.
fn serve(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    mut requests: mpsc::Receiver<ThreadRequest>,
    stop: &ThreadStop,
    runtime: &Handle,
    commits: &mut ThreadCommits,
) {
    while let Some(request) = requests.blocking_recv() {
        let is_served = serve_request(
            connection,
            encoder,
            request,
            &mut requests,
            stop,
            runtime,
            commits,
        );
        if !is_served {
            // The queue is gone, so no request follows.
            break;
        }
    }
}

/// Closes the connection. When `skips_checkpoint`, the close first turns off the checkpoint SQLite
/// makes on the last close, whatever else still holds the file open: an ended writer keeps the
/// files as they were found, and a stop cut at its bound leaves the log for the next open to
/// replay.
fn close(connection: Connection, skips_checkpoint: bool) -> ThreadExit {
    let switch_failure = if skips_checkpoint {
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .err()
    } else {
        None
    };
    // A refused close hands the connection back, and its drop repeats the same refused close:
    // SQLite refuses only while statements or backups stay open, which a retry would still meet.
    let close_failure = connection
        .close()
        .err()
        .map(|(_connection, failure)| failure);
    match (switch_failure, close_failure) {
        (None, None) => Ok(()),
        (Some(switch_failure), close_failure) => Err(CleanupFailures::new(
            switch_failure,
            close_failure.into_iter().collect(),
            CLOSE_OPERATION,
        )),
        (None, Some(close_failure)) => Err(CleanupFailures::new(
            close_failure,
            Vec::new(),
            CLOSE_OPERATION,
        )),
    }
}

/// Runs one request and answers it; false once the queue is gone, so no request follows. A copy
/// serves the requests that come while it lives, each through here. A maintenance request's
/// statements are measured on its asking run's meter; a batch's and a copy's answers carry the
/// position of `commits` at completion.
pub(super) fn serve_request(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    request: ThreadRequest,
    requests: &mut mpsc::Receiver<ThreadRequest>,
    stop: &ThreadStop,
    runtime: &Handle,
    commits: &mut ThreadCommits,
) -> bool {
    match request {
        ThreadRequest::Batch { jobs, reply } => reply
            .send(run_batch(connection, encoder, jobs, stop, commits))
            .is_ok(),
        ThreadRequest::Checkpoint { mode, meter, reply } => {
            let checkpointed = ProcessorMeter::measure_on(meter.as_ref(), || {
                requested_checkpoint(connection, mode)
            });
            reply.send(checkpointed).is_ok()
        }
        ThreadRequest::Optimize { meter, reply } => {
            let optimized = ProcessorMeter::measure_on(meter.as_ref(), || {
                connection.execute_batch(OPTIMIZE_SQL)
            });
            reply
                .send(optimized.map_err(|failure| {
                    CleanupFailures::new(failure, Vec::new(), OPTIMIZE_OPERATION)
                }))
                .is_ok()
        }
        ThreadRequest::Repack {
            cancel,
            meter,
            reply,
        } => {
            let repacked =
                ProcessorMeter::measure_on(meter.as_ref(), || repack(connection, &cancel));
            reply.send(repacked).is_ok()
        }
        ThreadRequest::Backup {
            destination,
            cancel,
            meter,
            reply,
        } => {
            let order = CopyOrder {
                destination: &destination,
                cancel: &cancel,
                lock_bound: LOCK_BOUND,
                meter: meter.as_ref(),
            };
            let mut serving = ThreadServing {
                connection,
                encoder,
                requests,
                stop,
                runtime,
                commits,
            };
            let (answer, is_queue_gone) = copy_database(&order, &mut serving);
            drop(destination);
            reply.send(answer).is_ok() && !is_queue_gone
        }
    }
}

impl UnkeptWrite {
    fn into_outcome(self) -> WriteJobOutcome {
        match self {
            Self::Refused {
                statement_index,
                row_count,
            } => WriteJobOutcome::Refused {
                statement_index,
                row_count,
            },
            Self::Failed(failure) => WriteJobOutcome::Failed(failure),
        }
    }

    fn into_failure(self) -> Option<WriteJobFailure> {
        match self {
            Self::Refused { .. } => None,
            Self::Failed(failure) => Some(failure),
        }
    }
}

// Runs a requested checkpoint right after a `NOOP` one, whose count of frames already moved
// leaves the frames this one moved, and reads the store's page size.
fn requested_checkpoint(
    connection: &Connection,
    mode: CheckpointMode,
) -> RequestedCheckpointAnswer {
    let before = checkpoint(connection, CheckpointMode::Noop)?;
    let result = checkpoint(connection, mode)?;
    let page_size = connection
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|failure| CleanupFailures::new(failure, Vec::new(), CHECKPOINT_OPERATION))?;
    Ok(CheckpointReport {
        result,
        moved_frames: result
            .checkpointed_frames
            .saturating_sub(before.checkpointed_frames),
        page_size,
    })
}

/// Runs `jobs` as one immediate transaction and answers every write's outcome once it committed,
/// with `commits` counted and read after when one of them committed, or the batch's failure beside
/// the failures of the writes that failed alone before it.
fn run_batch(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    jobs: Vec<MeteredWrite>,
    stop: &ThreadStop,
    commits: &mut ThreadCommits,
) -> BatchAnswer {
    let mut outcomes = Vec::with_capacity(jobs.len());
    match run_transaction(connection, encoder, jobs, stop, &mut outcomes) {
        Ok(()) => {
            let after_commit_failures = commits.count_commit(connection, &outcomes);
            Ok(CommittedBatch {
                outcomes,
                position: commits.position,
                after_commit_failures,
            })
        }
        Err(failure) => Err(Box::new(FailedBatch {
            failure: *failure,
            earlier_write_failures: outcomes
                .into_iter()
                .filter_map(|outcome| match outcome {
                    WriteJobOutcome::Failed(failure) => Some(failure),
                    WriteJobOutcome::Committed { .. } | WriteJobOutcome::Refused { .. } => None,
                })
                .collect(),
        })),
    }
}

/// Runs `jobs` in one transaction, pushing each write's outcome onto `outcomes`, and commits. The
/// stop is read before each write, each statement and the commit, so a stop that lands between
/// statements, where SQLite's interrupt does not reach, still keeps the batch from committing. It
/// opens through the shared connection, which a copy borrows while it lives.
fn run_transaction(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    jobs: Vec<MeteredWrite>,
    stop: &ThreadStop,
    outcomes: &mut Vec<WriteJobOutcome>,
) -> Result<(), Box<CleanupFailures<BatchFailure, rusqlite::Error>>> {
    if stop.is_stopped() {
        return Err(Box::new(batch_failure(
            BatchFailure::Stopped,
            Vec::new(),
            stop,
        )));
    }
    let mut transaction = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
        .map_err(|failure| {
            Box::new(batch_failure(
                BatchFailure::Begin(failure),
                Vec::new(),
                stop,
            ))
        })?;
    // Every end below is explicit, so no drop runs SQL whose failure no one sees.
    transaction.set_drop_behavior(DropBehavior::Ignore);
    for (job_index, mut write) in jobs.into_iter().enumerate() {
        if stop.is_stopped() {
            return Err(Box::new(roll_back(
                transaction,
                BatchFailure::Stopped,
                Vec::new(),
                stop,
            )));
        }
        let ended = ProcessorMeter::measure_on(write.meter.take().as_ref(), || {
            run_job(&transaction, encoder, write, stop)
        });
        match ended {
            JobEnd::Settled(outcome) => outcomes.push(outcome),
            JobEnd::Stopped => {
                return Err(Box::new(roll_back(
                    transaction,
                    BatchFailure::Stopped,
                    Vec::new(),
                    stop,
                )));
            }
            JobEnd::TransactionEnded(source) => {
                let failure = BatchFailure::TransactionEnded { job_index, source };
                return Err(Box::new(roll_back(transaction, failure, Vec::new(), stop)));
            }
            JobEnd::SavepointNotEnded {
                failure,
                savepoint_failure,
            } => {
                let failure = BatchFailure::SavepointNotEnded {
                    job_index,
                    source: failure,
                };
                return Err(Box::new(roll_back(
                    transaction,
                    failure,
                    vec![savepoint_failure],
                    stop,
                )));
            }
        }
    }
    if stop.is_stopped() {
        return Err(Box::new(roll_back(
            transaction,
            BatchFailure::Stopped,
            Vec::new(),
            stop,
        )));
    }
    // COMMIT runs through the transaction rather than `commit`, which consumes it, so a failed
    // commit that left the transaction open is still rolled back below.
    match transaction.execute_batch("COMMIT") {
        Ok(()) => Ok(()),
        Err(commit_failure) => Err(Box::new(roll_back(
            transaction,
            BatchFailure::Commit(commit_failure),
            Vec::new(),
            stop,
        ))),
    }
}

/// Rolls the batch back unless SQLite has already ended its transaction, and returns `failure`
/// beside `cleanup_failures` and the rollback's own failure.
fn roll_back(
    transaction: Transaction<'_>,
    failure: BatchFailure,
    mut cleanup_failures: Vec<rusqlite::Error>,
    stop: &ThreadStop,
) -> CleanupFailures<BatchFailure, rusqlite::Error> {
    if !transaction.is_autocommit()
        && let Err(rollback_failure) = transaction.rollback()
    {
        cleanup_failures.push(rollback_failure);
    }
    batch_failure(failure, cleanup_failures, stop)
}

/// `failure` beside `cleanup_failures`, read as [`BatchFailure::Stopped`] when the stop's own
/// interrupt caused it: once stopped, SQLite interrupted the batch's work, or, where that work
/// failed with no SQLite error of its own, a cleanup. Any other SQLite error is kept, so a damaged
/// file met past the drain bound is still reported.
fn batch_failure(
    failure: BatchFailure,
    cleanup_failures: Vec<rusqlite::Error>,
    stop: &ThreadStop,
) -> CleanupFailures<BatchFailure, rusqlite::Error> {
    let is_stops_own = stop.is_stopped()
        && match sqlite_error_code(&failure) {
            Some(code) => code == ErrorCode::OperationInterrupted,
            None => cleanup_failures
                .iter()
                .any(|cleanup_failure| is_interrupt(cleanup_failure)),
        };
    let failure = if is_stops_own {
        BatchFailure::Stopped
    } else {
        failure
    };
    CleanupFailures::new(failure, cleanup_failures, BATCH_OPERATION)
}

/// Runs one write under a savepoint of its own: released once its work is done, rolled back when
/// a statement refuses or fails it. The savepoint's statements run on the connection itself, so
/// each end is explicit and its failure seen.
fn run_job(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    write: MeteredWrite,
    stop: &ThreadStop,
) -> JobEnd {
    if let Err(failure) = connection.execute_batch(OPEN_JOB_SAVEPOINT_SQL) {
        return settle_unkept(
            connection,
            false,
            UnkeptWrite::Failed(WriteJobFailure::Savepoint(failure)),
        );
    }
    match run_job_work(connection, encoder, write, stop) {
        Ok(outcome) => match connection.execute_batch(RELEASE_JOB_SAVEPOINT_SQL) {
            Ok(()) => JobEnd::Settled(outcome),
            Err(release_failure) if connection.is_autocommit() => {
                JobEnd::TransactionEnded(Some(WriteJobFailure::Savepoint(release_failure)))
            }
            Err(release_failure) => JobEnd::SavepointNotEnded {
                failure: None,
                savepoint_failure: release_failure,
            },
        },
        // The batch rolls back whole, taking the savepoint with it.
        Err(JobFault::Stopped) => JobEnd::Stopped,
        Err(JobFault::Unkept(unkept)) => settle_unkept(connection, true, unkept),
    }
}

/// Ends a write none of which is kept: its savepoint, when it opened one, rolls back and is
/// released. When SQLite has ended the whole transaction itself (a full disk, an I/O error, a
/// statement that ended it), the writes after this one would commit one by one, so the batch
/// fails instead.
fn settle_unkept(connection: &Connection, has_savepoint: bool, unkept: UnkeptWrite) -> JobEnd {
    if connection.is_autocommit() {
        return JobEnd::TransactionEnded(unkept.into_failure());
    }
    if !has_savepoint {
        return JobEnd::Settled(unkept.into_outcome());
    }
    match connection.execute_batch(UNDO_JOB_SAVEPOINT_SQL) {
        Ok(()) => JobEnd::Settled(unkept.into_outcome()),
        Err(savepoint_failure) => JobEnd::SavepointNotEnded {
            failure: unkept.into_failure(),
            savepoint_failure,
        },
    }
}

/// Runs a write's statements in order, then reads their result or inserts event rows in order,
/// each at its session's next sequence with its body encoded by `encoder`.
fn run_job_work(
    connection: &Connection,
    encoder: &mut BodyEncoder,
    write: MeteredWrite,
    stop: &ThreadStop,
) -> Result<WriteJobOutcome, JobFault> {
    let job = write.job;
    let mut statement_results = Vec::with_capacity(job.statements.len());
    for (statement_index, statement) in job.statements.iter().enumerate() {
        if stop.is_stopped() {
            return Err(JobFault::Stopped);
        }
        let result = run_statement(connection, statement).map_err(|source| {
            JobFault::Unkept(UnkeptWrite::Failed(WriteJobFailure::Statement {
                statement_index,
                source,
            }))
        })?;
        if statement
            .expected_row_count
            .is_some_and(|expected| expected != result.row_count)
        {
            return Err(JobFault::Unkept(UnkeptWrite::Refused {
                statement_index,
                row_count: result.row_count,
            }));
        }
        statement_results.push(result);
    }
    if let Some(read) = write.read {
        if stop.is_stopped() {
            return Err(JobFault::Stopped);
        }
        read(WriteRead(connection), &statement_results).map_err(|failure| {
            JobFault::Unkept(UnkeptWrite::Failed(WriteJobFailure::Read(failure)))
        })?;
    }
    let mut sequences = Vec::with_capacity(job.events.len());
    for event in &job.events {
        if stop.is_stopped() {
            return Err(JobFault::Stopped);
        }
        let sequence = insert_session_event(connection, encoder, event).map_err(|failure| {
            JobFault::Unkept(UnkeptWrite::Failed(WriteJobFailure::EventRow(failure)))
        })?;
        sequences.push(sequence);
    }
    Ok(WriteJobOutcome::Committed {
        statement_results,
        sequences,
    })
}

/// Runs a WAL checkpoint in `mode`. A checkpoint calls the busy handler while a reader holds an
/// older snapshot, which would hold the connection, and every write behind it, for the whole busy
/// timeout; with none it answers busy at once. The timeout is put back whatever the checkpoint
/// does.
pub(super) fn checkpoint(connection: &Connection, mode: CheckpointMode) -> CheckpointAnswer {
    let alone = |failure: rusqlite::Error| -> CleanupFailures<rusqlite::Error> {
        CleanupFailures::new(failure, Vec::new(), CHECKPOINT_OPERATION)
    };
    let busy_timeout: i64 = connection
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .map_err(alone)?;
    connection
        .pragma_update(None, "busy_timeout", 0)
        .map_err(alone)?;
    let checkpointed = connection
        .prepare_cached(&format!("PRAGMA wal_checkpoint({})", mode.as_sql()))
        .and_then(|mut statement| {
            statement.query_row([], |row| {
                Ok(CheckpointResult {
                    is_busy: row.get::<_, i64>(0)? != 0,
                    log_frames: row.get(1)?,
                    checkpointed_frames: row.get(2)?,
                })
            })
        });
    let restored = connection.pragma_update(None, "busy_timeout", busy_timeout);
    match (checkpointed, restored) {
        (Ok(result), Ok(())) => Ok(result),
        (Ok(_result), Err(restore_failure)) => Err(alone(restore_failure)),
        (Err(failure), Ok(())) => Err(alone(failure)),
        (Err(failure), Err(restore_failure)) => Err(CleanupFailures::new(
            failure,
            vec![restore_failure],
            CHECKPOINT_OPERATION,
        )),
    }
}
