//! The messages between the database writer's pump and its thread: one write and how it ended,
//! what the pump asks of the thread, and the thread's answers. Each request carries its own reply,
//! answered once; the thread's exit is answered last.

use std::fmt;

use rusqlite::{Connection, Params, Row};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::scheduler::budget::ProcessorMeter;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    CommitHook, DatabaseWriter, PendingWrite, QueueMessage, WRITE_QUEUE_CAPACITY, WriteError,
    WriteRequest,
};
use crate::database::checkpoint::{CheckpointMode, CheckpointResult};
use crate::database::statement::{StatementResult, WriteStatement};
use crate::database::writer::backup::{BackupAnswer, BackupDestination};
use crate::database::writer::repack::RepackAnswer;
use crate::events::session::insert::{SessionEventInsertError, SessionEventRow};

/// One write: its statements, then its event rows in order, run as one unit under a savepoint of
/// its own.
#[derive(Debug)]
pub struct WriteJob {
    /// The statements, run in order before the rows.
    pub statements: Vec<WriteStatement>,
    /// The event rows, each inserted at its session's next sequence.
    pub events: Vec<SessionEventRow>,
}

/// One write as the thread runs it, with the meter of the metered run that queued it, if any,
/// which measures the write's own statements; the batch's commit is the writer's own work.
pub(crate) struct MeteredWrite {
    /// The write.
    pub(crate) job: WriteJob,
    /// The queuing run's meter.
    pub(crate) meter: Option<ProcessorMeter>,
    /// A bounded read before the write's savepoint is released.
    pub(super) read: Option<ReadResult>,
}

type ReadResult = Box<dyn FnOnce(WriteRead<'_>, &[StatementResult]) -> rusqlite::Result<()> + Send>;

/// Read access to the rows as one write left them, before the next write in the batch.
pub struct WriteRead<'connection>(pub(super) &'connection Connection);

/// How one write of a committed batch ended. A refused or failed write rolled back alone; the
/// batch's other writes are kept.
#[derive(Debug)]
pub(crate) enum WriteJobOutcome {
    /// The write is stored.
    Committed {
        /// What each statement did, in the write's order.
        statement_results: Vec<StatementResult>,
        /// Each event row's sequence, in the order the rows were given.
        sequences: Vec<SafeInt<0>>,
    },
    /// A statement's row count was not the one it expected, so none of the write was kept.
    Refused {
        /// The refused statement's position among the write's statements.
        statement_index: usize,
        /// The rows it changed, or returned when it reads.
        row_count: usize,
    },
    /// SQLite failed the write, so none of it was kept.
    Failed(WriteJobFailure),
}

/// Why one write failed alone, its savepoint rolled back.
#[derive(Debug, thiserror::Error)]
pub enum WriteJobFailure {
    /// The write's savepoint could not be opened, released or rolled back.
    #[error("the write's savepoint failed")]
    Savepoint(#[source] rusqlite::Error),
    /// The write's result could not be read, so the write rolled back.
    #[error("reading the write's result failed")]
    Read(#[source] rusqlite::Error),
    /// SQLite refused one of the write's statements.
    #[error("statement {statement_index} of the write failed")]
    Statement {
        /// The statement's position among the write's statements.
        statement_index: usize,
        /// SQLite's error.
        #[source]
        source: rusqlite::Error,
    },
    /// One of the write's event rows was not stored.
    #[error("an event row of the write was not stored")]
    EventRow(#[source] SessionEventInsertError),
}

/// Why a batch did not commit; none of its writes was kept.
#[derive(Debug, thiserror::Error)]
pub enum BatchFailure {
    /// The batch's transaction could not begin.
    #[error("the batch's transaction could not begin")]
    Begin(#[source] rusqlite::Error),
    /// SQLite ended the transaction itself (a full disk, an I/O error, a statement that ended it)
    /// while a write ran, so the writes after it would have committed one by one.
    #[error("SQLite ended the batch's transaction while write {job_index} ran")]
    TransactionEnded {
        /// The position of the write that met it in the batch.
        job_index: usize,
        /// That write's failure; absent when the write was refused.
        #[source]
        source: Option<WriteJobFailure>,
    },
    /// A write's savepoint could not be rolled back or released while the transaction stayed
    /// open, so that write's work could not be kept apart from the batch's; the savepoint's own
    /// failure is beside this one.
    #[error("the savepoint of write {job_index} could not be ended")]
    SavepointNotEnded {
        /// The position of the write in the batch.
        job_index: usize,
        /// That write's failure; absent when the write was refused or ran whole.
        #[source]
        source: Option<WriteJobFailure>,
    },
    /// The commit failed.
    #[error("the batch's commit failed")]
    Commit(#[source] rusqlite::Error),
    /// The writer was closed at its drain bound or ended before the batch committed; SQLite's
    /// interrupt of the batch's work is the stop's own and reads as this.
    #[error("the database writer stopped before the batch committed")]
    Stopped,
}

/// A batch that did not commit: why, beside the failures of ending a write's savepoint and of
/// rolling the batch back when those failed too, and how each write that failed alone before it
/// failed.
#[derive(Debug)]
pub(crate) struct FailedBatch {
    /// Why the batch did not commit.
    pub(crate) failure: CleanupFailures<BatchFailure, rusqlite::Error>,
    /// The failures of the batch's writes that failed alone before it failed or stopped, in order.
    pub(crate) earlier_write_failures: Vec<WriteJobFailure>,
}

/// The writer's position immediately after a transaction commits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitPosition {
    /// Transactions that committed at least one write.
    pub batches: u64,
    /// Committed write requests across those transactions. This includes a successful
    /// request affecting zero rows. Refused and rolled-back requests do not count.
    pub writes: u64,
}

/// A batch that committed, as the thread answers it.
#[derive(Debug)]
pub(crate) struct CommittedBatch {
    /// Every write's outcome, in the batch's order.
    pub(crate) outcomes: Vec<WriteJobOutcome>,
    /// The position including this batch's successful writes.
    pub(crate) position: CommitPosition,
    /// The name of each read run after the batch's commit that failed and why it did, in the
    /// reads' order.
    pub(crate) after_commit_failures: Vec<(&'static str, rusqlite::Error)>,
}

/// The thread's answer to one batch: the batch once it committed, or why it did not.
pub(crate) type BatchAnswer = Result<CommittedBatch, Box<FailedBatch>>;

/// The thread's answer to one checkpoint: what SQLite reports of it, or its failure, beside the
/// failure of putting the busy timeout back when that failed too.
pub(crate) type CheckpointAnswer = Result<CheckpointResult, CleanupFailures<rusqlite::Error>>;

/// What one requested checkpoint did: SQLite's report, the frames it moved itself, and the store's
/// page size, by which its frames count in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointReport {
    /// What SQLite reports of the checkpoint.
    pub(crate) result: CheckpointResult,
    /// The frames this checkpoint moved: its count less the count a `NOOP` checkpoint read just
    /// before it, with no batch between.
    pub(crate) moved_frames: i64,
    /// The store's page size in bytes.
    pub(crate) page_size: i64,
}

impl CheckpointReport {
    /// The bytes of write-ahead log the checkpoint moved into the store; none when it moved none.
    pub(crate) fn checkpointed_bytes(self) -> u64 {
        u64::try_from(self.moved_frames.saturating_mul(self.page_size)).unwrap_or(0)
    }
}

/// The thread's answer to one requested checkpoint: its report, or its failure as
/// [`CheckpointAnswer`]'s.
pub(crate) type RequestedCheckpointAnswer =
    Result<CheckpointReport, CleanupFailures<rusqlite::Error>>;

/// The thread's answer to one requested `PRAGMA optimize`: done, or SQLite's failure.
pub(crate) type OptimizeAnswer = Result<(), CleanupFailures<rusqlite::Error>>;

/// The thread's last answer, as it exits: its connection's close, or why that failed, beside the
/// close's own failure when turning off an ended writer's closing checkpoint failed first.
pub(crate) type ThreadExit = Result<(), CleanupFailures<rusqlite::Error>>;

/// What the pump asks of the thread, one request at a time. A maintenance request carries the
/// meter of the metered run that asked for it, if any, which measures the thread's statements for
/// it. The thread closes its connection and exits once the pump drops its sender.
#[derive(Debug)]
pub(crate) enum ThreadRequest {
    /// Run `jobs` as one transaction, each under a savepoint of its own.
    Batch {
        /// The writes, in the order they were queued.
        jobs: Vec<MeteredWrite>,
        /// Where the answer goes.
        reply: oneshot::Sender<BatchAnswer>,
    },
    /// Run a WAL checkpoint in `mode`, answering busy at once rather than waiting on a reader.
    Checkpoint {
        /// The checkpoint's mode.
        mode: CheckpointMode,
        /// The asking run's meter.
        meter: Option<ProcessorMeter>,
        /// Where the answer goes.
        reply: oneshot::Sender<RequestedCheckpointAnswer>,
    },
    /// Run `PRAGMA optimize`, which analyzes the tables whose statistics have gone stale.
    Optimize {
        /// The asking run's meter.
        meter: Option<ProcessorMeter>,
        /// Where the answer goes.
        reply: oneshot::Sender<OptimizeAnswer>,
    },
    /// Repack the file: truncate the log, then `VACUUM`; a canceled repack does not start, and
    /// one the queue interrupts once it is canceled rolls back.
    Repack {
        /// Canceled once the repack is to give way.
        cancel: CancellationToken,
        /// The asking run's meter.
        meter: Option<ProcessorMeter>,
        /// Where the answer goes.
        reply: oneshot::Sender<RepackAnswer>,
    },
    /// Copy the database into the file at `destination`, serving the requests that come meanwhile
    /// and stopping before its next step once `cancel` is canceled.
    Backup {
        /// The exclusively created empty file and its owner.
        destination: BackupDestination,
        /// Canceled once the run that asked for the copy stops.
        cancel: CancellationToken,
        /// The asking run's meter.
        meter: Option<ProcessorMeter>,
        /// Where the answer goes.
        reply: oneshot::Sender<BackupAnswer>,
    },
}

impl DatabaseWriter {
    /// Queues `job` and returns at once, with no await before the send, so a caller can queue
    /// inside a lock and await the write outside it. `on_commit` runs once the write commits. The
    /// writer's thread measures the write's statements on the meter of the metered run whose task
    /// queues it, if any. Fails at once for an ended writer and for a write larger than the queue.
    pub fn enqueue(
        &self,
        job: WriteJob,
        on_commit: Option<CommitHook>,
    ) -> Result<PendingWrite, WriteError> {
        self.queue_job(job, on_commit, None)
    }

    /// Runs `statements` as [`DatabaseWriter::write`] does and reads the result inside the same
    /// savepoint. Keep `read` to bounded row lookups on the writer's thread. A failed lookup
    /// rolls back this write. Only a successful commit runs the optional hook and releases
    /// the result to the caller.
    pub async fn write_and_read<T, Read>(
        &self,
        statements: Vec<WriteStatement>,
        on_commit: Option<CommitHook>,
        read: Read,
    ) -> Result<T, WriteError>
    where
        T: Send + 'static,
        Read: FnOnce(WriteRead<'_>, &[StatementResult]) -> rusqlite::Result<T> + Send + 'static,
    {
        let job = WriteJob {
            statements,
            events: Vec::new(),
        };
        let (result, mut value) = oneshot::channel();
        let capture: ReadResult = Box::new(move |reader, statements| {
            let _unheard = result.send(read(reader, statements)?);
            Ok(())
        });
        self.queue_job(job, on_commit, Some(capture))?.await?;
        Ok(value
            .try_recv()
            .expect("a committed write finished its read"))
    }

    fn queue_job(
        &self,
        job: WriteJob,
        on_commit: Option<CommitHook>,
        read: Option<ReadResult>,
    ) -> Result<PendingWrite, WriteError> {
        if let Some(reason) = self.shared.end_reason() {
            return Err(WriteError::Ended(reason));
        }
        let size = job.events.len().max(1);
        if size > WRITE_QUEUE_CAPACITY {
            return Err(WriteError::TooLarge { size });
        }
        let (reply, answer) = oneshot::channel();
        self.messages
            .send(QueueMessage::Write(WriteRequest {
                job: MeteredWrite {
                    job,
                    meter: ProcessorMeter::of_current_run(),
                    read,
                },
                size,
                on_commit,
                reply,
            }))
            .map_err(|_unsent| WriteError::Closed)?;
        Ok(PendingWrite { answer })
    }
}

impl WriteRead<'_> {
    /// Read exactly one row. Refuses statements that write or return no columns, and fails
    /// on an unexpected row count or a query error.
    pub fn query_row<T>(
        &self,
        sql: &str,
        params: impl Params,
        decode: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut statement = self.0.prepare_cached(sql)?;
        if !statement.readonly() || statement.column_count() == 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        statement.query_one(params, decode)
    }
}

impl fmt::Debug for MeteredWrite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MeteredWrite")
            .field("job", &self.job)
            .field("meter", &self.meter)
            .field("read", &self.read.is_some())
            .finish()
    }
}
