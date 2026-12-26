//! The start's pass over the turn ends the last run left: each committed before this run's follow
//! heard its session and past its run's mark, owed a capture, with neither a snapshot ref nor a
//! row, is recorded as stopped, whatever ended the run, a crash or a kill among it. One the pass
//! cannot check is recorded unchecked and stays past its run's mark, and each later pass checks it
//! again. A stored turn end that does not read holds its run's mark where it stands for the
//! daemon's run, so each later start reads it again, and no other run waits on it. Then each run's
//! mark moves past what is settled, a turn end a row records for good among it.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::sync::{Arc, LazyLock};

use jiff::Timestamp;
use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::turn_attribution::TURN_END_EVENT_TYPES;
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::messages::WriteJob;
use sidekicks_store::database::writer::{PendingWrite, WriteError};
use sidekicks_workspace::git::turn_snapshot::service::run_refs::RunSnapshotRefs;

use super::{
    LastRunPass, LastRunUnreadError, TurnCapture, TurnEnding, log_checkout_unread, turn_point,
    uncaptured_turn_statement,
};
use crate::checkpoints::schema::UncapturedTurnCause;
use crate::checkpoints::store::uncovered::settle_unchecked_turn_statement;

// The turn ends of every run bound to a checkout past the run's mark, each with the cause its row
// records, if any, each run's read on the run index from its mark on.
static SELECT_TURN_ENDS_PAST_MARKS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.session_id, event.sequence, event.run_id, event.turn_number,
       event.occurred_at,
       (SELECT uncaptured.cause FROM checkpoint_uncaptured_turns AS uncaptured
         WHERE uncaptured.run_id = event.run_id
           AND uncaptured.turn_number = event.turn_number)
  FROM run_execution_contexts AS context
  JOIN runs AS run ON run.run_id = context.run_id
  JOIN session_events AS event
    ON event.session_id = run.session_id AND event.run_id = run.run_id
 WHERE event.type IN ({})
   AND event.turn_number IS NOT NULL
   AND event.sequence > COALESCE(
         (SELECT mark.settled_through FROM checkpoint_turn_end_marks AS mark
           WHERE mark.run_id = run.run_id), -1)",
        sql_list_of(TURN_END_EVENT_TYPES)
    )
});

// A run's mark, never moved back, so a mark written from an older reading keeps the newer. A run
// purged meanwhile has no row left and writes none.
const UPSERT_MARK_SQL: &str = "INSERT INTO checkpoint_turn_end_marks (run_id, settled_through)
  SELECT @runId, @settledThrough
   WHERE EXISTS (SELECT 1 FROM runs WHERE run_id = @runId)
  ON CONFLICT (run_id) DO UPDATE
    SET settled_through = MAX(settled_through, excluded.settled_through)";

// A turn end past its run's mark, and the cause its row records, if any.
struct LastRunTurnEnd {
    ending: TurnEnding,
    recorded: Option<UncapturedTurnCause>,
}

// The turn ends past their runs' marks that read, and the runs holding one that did not.
#[derive(Default)]
struct LastRunListing {
    ends: Vec<LastRunTurnEnd>,
    unreadable_runs: BTreeSet<RunId>,
}

/// Why the turn ends the last run left could not be read.
#[derive(Debug, thiserror::Error)]
pub enum LastRunReadError {
    /// The read pool did not run the read.
    #[error("the read pool did not run the read of the turn ends the last run left")]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused the read; a stored turn end that does not read fails no read.
    #[error("the turn ends the last run left could not be read")]
    Read(#[from] rusqlite::Error),
}

impl TurnCapture {
    // Reads the turn ends past each run's mark, waits for the writer to have published every
    // write before the read, so a turn end the follow hears has been heard, leaves the follow
    // each turn end at or past the first it heard in its session, and settles the rest; then
    // writes each run's mark. A read that fails lists nothing, so no mark is written, and is
    // answered to the dry run's readers until a sweep's read lists them.
    pub(super) async fn settle_last_run(self: Arc<Self>) {
        let read = self
            .pool
            .read(ReadLength::Long, read_turn_ends_past_marks)
            .await;
        let found = match read {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the turn ends the last run left could not be read, so the next sweep reads \
                     them again"
                );
                let unread = LastRunUnreadError::Read(Arc::new(error));
                self.last_run_pass.send_replace(LastRunPass::Unread(unread));
                return;
            }
        };
        // Held writes wait for the file's check, which runs on its own, and a damaged file's
        // writer ends and answers at once, so the flush never waits on this start.
        self.writer.flush().await;
        let taken = self.take_last_run_ends(found);
        let mut refs_by_run = HashMap::new();
        for (ending, is_unchecked) in taken {
            self.settle_last_run_end(ending, is_unchecked, &mut refs_by_run)
                .await;
        }
        self.write_marks().await;
        self.last_run_pass.send_replace(LastRunPass::Settled);
    }

    // Settles each turn end of `found` the follow did not hear that a row records for good, lists
    // the others as unsettled, and answers them, each with whether a row records it unchecked;
    // the first turn end the follow heard in each session is read here alone, so it goes. A run
    // holding a turn end that did not read keeps its mark.
    fn take_last_run_ends(&self, found: LastRunListing) -> Vec<(TurnEnding, bool)> {
        let mut turn_ends = lock(&self.turn_ends);
        let first_heard = turn_ends.first_heard.take().unwrap_or_default();
        for run_id in found.unreadable_runs {
            turn_ends.runs.entry(run_id).or_default().has_unreadable_end = true;
        }
        let mut taken = Vec::with_capacity(found.ends.len());
        for LastRunTurnEnd { ending, recorded } in found.ends {
            if first_heard
                .get(&ending.session_id)
                .is_some_and(|&first| ending.sequence >= first)
            {
                continue;
            }
            let run = turn_ends.runs.entry(ending.run_id).or_default();
            match recorded {
                None => {
                    run.unsettled.insert(ending.sequence, None);
                    taken.push((ending, false));
                }
                Some(UncapturedTurnCause::CaptureUnchecked) => {
                    run.unsettled.insert(ending.sequence, None);
                    taken.push((ending, true));
                }
                Some(
                    UncapturedTurnCause::CheckoutUnread
                    | UncapturedTurnCause::StepFailed
                    | UncapturedTurnCause::ServiceStopped
                    | UncapturedTurnCause::LeftBehind,
                ) => run.settle(ending.sequence),
            }
        }
        turn_ends.is_last_run_listed = true;
        taken
    }

    // Settles `ending`, `is_unchecked` when a row records it unchecked: a run with no execution
    // context owes nothing, its unchecked row deleted, a ref present means it was captured, a
    // missing ref records it as stopped, and a checkout that does not read for a lasting cause
    // records it as the live capture does. Where the pass cannot tell, a checkout that does not
    // read for a cause that can pass, a session damaged at or before the turn's start among them,
    // or refs that do not read, the turn end stays unsettled and recorded unchecked, so the next
    // start checks it again; a run whose refs did not read, in `refs_by_run` as `None`, is
    // not read again in this pass.
    async fn settle_last_run_end(
        &self,
        ending: TurnEnding,
        is_unchecked: bool,
        refs_by_run: &mut HashMap<RunId, Option<RunSnapshotRefs>>,
    ) {
        if matches!(refs_by_run.get(&ending.run_id), Some(None)) {
            self.leave_unchecked(ending, is_unchecked).await;
            return;
        }
        let checkout = match self.read_checkout(ending).await {
            Ok(Some(checkout)) => checkout,
            Ok(None) => {
                if is_unchecked {
                    self.settle_found(ending, is_unchecked, None).await;
                } else {
                    self.forget(ending);
                }
                return;
            }
            Err(error) => {
                log_checkout_unread(ending, &error);
                if error.can_pass() {
                    self.leave_unchecked(ending, is_unchecked).await;
                } else {
                    let cause = UncapturedTurnCause::CheckoutUnread;
                    self.settle_found(ending, is_unchecked, Some(cause)).await;
                }
                return;
            }
        };
        let point = turn_point(ending, checkout.turn);
        let refs = match refs_by_run.entry(ending.run_id) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => {
                let owner_folder = session_storage_folder(&self.data_folder, &ending.session_id);
                let read = self
                    .snapshots
                    .read_run_snapshot_refs(
                        checkout.checkout.place.as_ref(),
                        point.run_key(),
                        &owner_folder,
                    )
                    .await;
                unread.insert(read.inspect_err(|error| {
                    tracing::warn!(
                        session_id = %ending.session_id,
                        run_id = %ending.run_id,
                        error = error as &(dyn Error + 'static),
                        "a run's snapshots could not be read, so the turn ends the last run left \
                         of it are recorded unchecked and read again at the next start"
                    );
                }).ok())
            }
        };
        match refs {
            Some(refs) if refs.holds(&point) => self.settle_found(ending, is_unchecked, None).await,
            Some(_) => {
                let cause = UncapturedTurnCause::ServiceStopped;
                self.settle_found(ending, is_unchecked, Some(cause)).await;
            }
            None => self.leave_unchecked(ending, is_unchecked).await,
        }
    }

    // Settles `ending` as the pass found it: captured where `found` is `None`, else not captured
    // for `found`. A row recording it unchecked is deleted or given `found`, and a turn end with
    // no row and not captured is given one; it is settled once the write owed is kept.
    async fn settle_found(
        &self,
        ending: TurnEnding,
        is_unchecked: bool,
        found: Option<UncapturedTurnCause>,
    ) {
        let unchecked = UncapturedTurnCause::CaptureUnchecked;
        let (cause, statement) = match (is_unchecked, found) {
            (true, found) => (
                found.unwrap_or(unchecked),
                settle_unchecked_turn_statement(ending.run_id, ending.turn_number, found),
            ),
            (false, Some(cause)) => (cause, uncaptured_turn_statement(ending, cause, None)),
            (false, None) => {
                self.settle(ending);
                return;
            }
        };
        if self.write_turn_row(ending, cause, statement).await {
            self.settle(ending);
        }
    }

    // Leaves `ending` unsettled, so its run's mark stays below it, and records it unchecked where
    // no row records it yet.
    async fn leave_unchecked(&self, ending: TurnEnding, is_unchecked: bool) {
        if !is_unchecked {
            let cause = UncapturedTurnCause::CaptureUnchecked;
            let statement = uncaptured_turn_statement(ending, cause, None);
            self.write_turn_row(ending, cause, statement).await;
        }
    }

    /// Writes each run's mark that moved since it was last written, in one write, once the start's
    /// pass has listed the turn ends the last run left, and drops each run's entry left with
    /// nothing to settle or write. A write not kept leaves the marks as they were, so the next
    /// start reads more, never less.
    pub(crate) async fn write_marks(&self) {
        let Some((marks, pending)) = self.enqueue_marks() else {
            return;
        };
        match pending.await {
            Ok(_committed) => {
                let mut turn_ends = lock(&self.turn_ends);
                for (run_id, through) in marks {
                    if let Entry::Occupied(mut run) = turn_ends.runs.entry(run_id) {
                        let written_mark = &mut run.get_mut().written_mark;
                        *written_mark = (*written_mark).max(Some(through));
                        if run.get().is_spent() {
                            run.remove();
                        }
                    }
                }
            }
            Err(error) => log_marks_unwritten(&error),
        }
    }

    // Queues the write of each run's mark that moved since it was last written, in one write, once
    // the start's pass has listed the turn ends the last run left; answers the marks with the
    // write, or `None` when no mark moved or the writer refused it, which is logged.
    pub(super) fn enqueue_marks(&self) -> Option<(Vec<(RunId, u64)>, PendingWrite)> {
        let marks: Vec<(RunId, u64)> = {
            let turn_ends = lock(&self.turn_ends);
            if !turn_ends.is_last_run_listed {
                return None;
            }
            turn_ends
                .runs
                .iter()
                .filter_map(|(run_id, run)| {
                    let through = run.settled_through()?;
                    let has_moved = run.written_mark.is_none_or(|written| written < through);
                    has_moved.then_some((*run_id, through))
                })
                .collect()
        };
        if marks.is_empty() {
            return None;
        }
        let job = WriteJob {
            statements: marks
                .iter()
                .map(|&(id, through)| mark_statement(id, through))
                .collect(),
            events: Vec::new(),
        };
        match self.writer.enqueue(job, None) {
            Ok(pending) => Some((marks, pending)),
            Err(error) => {
                log_marks_unwritten(&error);
                None
            }
        }
    }
}

// Logs that the runs' marks were not written with `error`.
pub(super) fn log_marks_unwritten(error: &WriteError) {
    tracing::warn!(
        error = error as &(dyn Error + 'static),
        "the runs' turn-end marks were not written, so the next start reads past the older ones"
    );
}

// Every turn end of a run bound to a checkout past its run's mark, with the cause its row records,
// read row by row: a row that does not read is logged and names its run among those holding one,
// where its run reads.
fn read_turn_ends_past_marks(reader: &Connection) -> Result<LastRunListing, LastRunReadError> {
    let mut statement = reader.prepare_cached(&SELECT_TURN_ENDS_PAST_MARKS_SQL)?;
    let mut rows = statement.query([])?;
    let mut listing = LastRunListing::default();
    while let Some(row) = rows.next()? {
        match read_last_run_turn_end(row) {
            Ok(end) => listing.ends.push(end),
            Err(error) => {
                let run_id = text_column(row, 2, |text| RunId::new(&text)).ok();
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    run_id = run_id.map(tracing::field::display),
                    "a stored turn end did not read, so its run's mark stays below it"
                );
                listing.unreadable_runs.extend(run_id);
            }
        }
    }
    Ok(listing)
}

// One stored turn end past its run's mark, and the cause its row records, if any.
fn read_last_run_turn_end(row: &rusqlite::Row<'_>) -> rusqlite::Result<LastRunTurnEnd> {
    let ending = TurnEnding {
        session_id: text_column(row, 0, |text| SessionId::new(&text))?,
        sequence: safe_int_column::<0>(row, 1)?.get(),
        run_id: text_column(row, 2, |text| RunId::new(&text))?,
        turn_number: safe_int_column(row, 3)?,
        ended_at: text_column(row, 4, stored_turn_end_instant)?,
    };
    Ok(LastRunTurnEnd {
        ending,
        recorded: optional_text_column(row, 5, closed_word)?,
    })
}

// A stored turn end's instant, refused where it does not parse or has no stored form to record it
// by, such as one past the last instant jiff holds or before year 0000.
fn stored_turn_end_instant(text: String) -> Result<Timestamp, NotAnInstant> {
    WireInstant::try_from(text)?
        .timestamp()
        .filter(|&instant| WireInstant::from_timestamp(instant).is_some())
        .ok_or(NotAnInstant)
}

// The write of `run_id`'s mark at `settled_through`.
fn mark_statement(run_id: RunId, settled_through: u64) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_MARK_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@runId", run_id.text().as_str()),
            (
                Cow::Borrowed("@settledThrough"),
                SqlValue::Integer(
                    i64::try_from(settled_through).expect("a log sequence is a safe integer"),
                ),
            ),
        ]),
        expected_row_count: None,
    }
}
