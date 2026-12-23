//! A session whose history cannot be rebuilt whole. Its last good point is every event before the
//! first one that cannot be read: a row that is not a well-formed event, an event its registered
//! shape refuses, or one the projections' fold cannot take. The session's projections are rebuilt
//! through that point and it opens there, read-only, until the person continues it from there or
//! deletes it. The damaged rows are never moved, rewritten or deleted; a continue skips them. The
//! same `Delete session` also deletes a session whose create never finished.

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionTargetRequest;
use sidekicks_contracts::session::recovery::{
    SessionDamagedEventsSkippedPayload, SessionHistoryDamagedRecovery,
    SessionRecoveryRefusedDetails, SessionRecoveryRefusedReason,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::directory::lookups::{is_unfinished_create, session_exists};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::service::{
    EventsReadAfterSequenceRequest, SessionService, SessionServiceError,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_store::events::projection::ProjectionFailure;
use sidekicks_store::events::session::append_lock::{SESSION_APPEND_LOCK, SessionAppendHold};
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::read::SessionLogReadError;
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use tokio_util::sync::CancellationToken;

use crate::projection_rebuild::{
    ProjectionRebuildError, ProjectionRebuildRequest, ProjectionRebuildService, REBUILD_PAGE_SIZE,
    mark_stale_statement,
};
use crate::restart_settle::{LiveRunsEnd, RestartSettle, RestartSettleError};
use crate::status::{LastGoodPoint, RecoveryStatusTracker};
use crate::stop_intent::{StopIntentError, StopIntentFile};

/// The statements damaged history's own reads run: the last event before a damaged one, whether a
/// session has a row, and whether its create never finished.
pub const DAMAGED_HISTORY_STATEMENT_CAPACITY: usize = 3;

// The last event the session opens at: the newest one before the first damaged event that no
// skipped range holds.
static SELECT_LAST_EVENT_BEFORE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sequence, occurred_at FROM session_events AS event
  WHERE session_id = @session_id AND sequence < @before_sequence
    AND {}
  ORDER BY sequence DESC
  LIMIT 1",
        outside_skipped_ranges_sql("event")
    )
});

/// Why `Delete session` deletes a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionDeletion {
    /// Its history is damaged; any state but `provisioning`.
    DamagedHistory,
    /// Its create never finished: `provisioning`, `archived`, `closed` or left marked by a failed
    /// purge, never activated.
    UnfinishedCreate,
}

/// Why a [`SessionDeletePurge`] did not delete the session.
#[derive(Debug, thiserror::Error)]
pub enum SessionDeletePurgeError {
    /// The planning session is still needed to deliver a seed to another session.
    #[error(transparent)]
    Refused(DomainError),
    /// The session had left the states its deletion takes by the purge's mark, as a create that
    /// finished meanwhile leaves them.
    #[error("the session is no longer in a state its deletion takes")]
    NotDeletable,
    /// The purge refused the session for another reason or stopped, leaving its rows for a later
    /// purge to finish.
    #[error(transparent)]
    Failed(Box<dyn Error + Send + Sync>),
}

/// Deletes every row of one session for `Delete session`; a damaged session's copy set aside
/// stays.
pub trait SessionDeletePurge: Send + Sync {
    /// Purges `session_id` from the states `deletion` takes, answering once its rows are gone;
    /// fails with [`SessionDeletePurgeError::NotDeletable`] when the session left those states,
    /// and [`SessionDeletePurgeError::Failed`] when it was otherwise refused or its purge stopped.
    fn purge_deleted_session(
        &self,
        session_id: SessionId,
        deletion: SessionDeletion,
    ) -> BoxFuture<'_, Result<(), SessionDeletePurgeError>>;
}

/// What damaged history reads, writes and rebuilds through.
pub struct DamagedHistoryDeps {
    /// The reads of a session's last good point and of its row.
    pub reads: Arc<DatabaseReadPool>,
    /// The pages of a session's log, read for its first unreadable event.
    pub session_events: Arc<SessionService>,
    /// The append of the skip a continue writes.
    pub appender: Arc<SessionEventAppender>,
    /// The writer a continue flushes before it reads the head, and marks a cursor stale through.
    pub writer: Arc<DatabaseWriter>,
    /// The rebuilds through a last good point, and past the skip.
    pub projection_rebuild: Arc<ProjectionRebuildService>,
    /// What the restart left in a continued session, settled.
    pub restart_settle: Arc<RestartSettle>,
    /// The engine a continue hands its hold of the session's appends back to, which then lets go
    /// what each run it ended held.
    pub run_engine: Arc<RunEngine>,
    /// The purge `Delete session` runs.
    pub purge: Arc<dyn SessionDeletePurge>,
    /// The recovery state that says which sessions are damaged.
    pub status: Arc<RecoveryStatusTracker>,
    /// The intent the person's Stop left, under which a continue ends runs as the Stop does.
    pub stop_intent: Arc<StopIntentFile>,
}

/// Finds a damaged session's last good point and rebuilds its projections through it, and runs
/// the person's two actions on it, one at a time per session.
pub struct DamagedHistory {
    deps: DamagedHistoryDeps,
    // Held across an action's check and its act, so a delete never meets a session a continue has
    // just opened.
    recovery_actions: KeyedLock<SessionId>,
}

/// Why `Continue from here` or `Delete session` was refused or failed; nothing is written on a
/// refusal.
#[derive(Debug, thiserror::Error)]
pub enum RecoveryActionError {
    /// The purge refused an unfinished hand-off, keeping its destination and step.
    #[error(transparent)]
    DeleteRefused(DomainError),
    /// No session of that id is held.
    #[error("no session {0} is held")]
    NotFound(SessionId),
    /// The session's history is not damaged, or none of it can be read, which leaves only delete.
    #[error("session {session_id} cannot take that recovery action")]
    Refused {
        /// The session.
        session_id: SessionId,
        /// Why.
        reason: SessionRecoveryRefusedReason,
    },
    /// The read of the session's row failed.
    #[error("the session's row could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool failed the read.
    #[error("the session's row could not be read")]
    Pool(#[from] DatabaseReadError),
    /// The head read or a rebuild failed.
    #[error(transparent)]
    Rebuild(#[from] ProjectionRebuildError),
    /// The skip broke its type's checks.
    #[error(transparent)]
    Draft(#[from] SessionEventDraftError),
    /// The skip was not appended.
    #[error("the skip of the damaged events was not appended")]
    Skip(#[source] SessionEventAppendError),
    /// What the restart left in the session was not settled.
    #[error(transparent)]
    Settle(#[from] RestartSettleError),
    /// The session's name was not dropped from the stop intent after its runs ended as the Stop
    /// ends them, so the next start ends them again.
    #[error("the session's name was not dropped from the stop intent")]
    StopIntent(#[source] StopIntentError),
    /// A continue failed after its skip: the session is back at its point, its cursor marked
    /// stale so the next start rebuilds it past the skip, the mark's own failure beside it.
    #[error(transparent)]
    Unfinished(Box<CleanupFailures<RecoveryActionError, WriteError>>),
    /// A continue failed, and letting go what the runs it ended held failed too, beside it.
    #[error(transparent)]
    Unreleased(Box<CleanupFailures<RecoveryActionError, RunEngineError>>),
    /// The purge refused the session for a reason other than its state, or failed.
    #[error("the session was not deleted")]
    Purge(#[source] Box<dyn Error + Send + Sync>),
}

/// Why a session's last good point was not found; the store's own failures, as they came.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DamagedHistoryError {
    /// The rebuild through the point failed other than at an event before it.
    #[error("the session's projections were not rebuilt through its last good point")]
    Rebuild(#[from] ProjectionRebuildError),
    /// A page of the session's log could not be read.
    #[error("a page of the session's log could not be read")]
    Log(#[source] SessionServiceError),
    /// A read of the last event before the damage failed.
    #[error("the session's last good event could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool failed the read.
    #[error("the session's last good event could not be read")]
    Pool(#[from] DatabaseReadError),
}

impl DamagedHistory {
    /// Damaged history over `deps`.
    pub fn new(deps: DamagedHistoryDeps) -> Self {
        Self {
            deps,
            recovery_actions: KeyedLock::new(),
        }
    }

    /// `Continue from here`: under one hold of the session's appends, skips its damaged events
    /// through its head, rebuilds it past them and ends its live runs and pending retries, as the
    /// person's Stop ends them where the stop intent names the session, then drops its name; then
    /// settles what its ended runs left, and it takes work again. Refuses a session not held
    /// [`RecoveryActionError::NotFound`], and one not damaged or with no readable event
    /// [`RecoveryActionError::Refused`]; a failure after the skip leaves the session at its point
    /// and keeps the skip, so the next start rebuilds past it. Whatever the held work answers, the
    /// hold goes back to the run engine, which then lets go what each run it ended held.
    pub async fn continue_from_last_good_point(
        &self,
        session_id: SessionId,
    ) -> Result<(), RecoveryActionError> {
        let _action = self.recovery_actions.acquire(session_id).await;
        let status = &self.deps.status;
        let point = match status.read_session_write_refusal(&session_id) {
            Some(SessionHistoryDamagedRecovery::Degraded) => {
                status.read_last_good_point(&session_id)
            }
            Some(SessionHistoryDamagedRecovery::Damaged) => None,
            None => return Err(self.refusal_of_undamaged(session_id).await),
        };
        let Some(point) = point else {
            return Err(RecoveryActionError::Refused {
                session_id,
                reason: SessionRecoveryRefusedReason::NoReadableEvent,
            });
        };
        let hold = SESSION_APPEND_LOCK.acquire(session_id).await;
        // Every exit of the held work returns here, and the hold is only let go by the release.
        let held = self.skip_and_continue_held(session_id, &point, &hold).await;
        let released = self.deps.run_engine.release_session_hold(hold).await;
        let continued = match held {
            // Nothing was skipped, so the session stays as it was.
            Err(before_skip) => return Err(with_release_failure(before_skip, released)),
            Ok(Err(failure)) => Err(with_release_failure(failure, released)),
            Ok(Ok(())) => match released {
                Ok(()) => self
                    .deps
                    .restart_settle
                    .settle_ended(session_id, None)
                    .await
                    .map_err(RecoveryActionError::from),
                Err(release) => Err(RestartSettleError::from(release).into()),
            },
        };
        match continued {
            Ok(()) => {
                status.mark_session_healthy(&session_id);
                Ok(())
            }
            Err(failure) => Err(self.mark_back_at_point(session_id, point, failure).await),
        }
    }

    /// `Delete session`: every row of the session goes at once, on a session whose create never
    /// finished, its managed workspace and its create's record among them, and on a damaged
    /// session, whose copy set aside stays. Refuses any other session, and one that leaves the
    /// states its deletion takes before the purge marks it, as
    /// [`DamagedHistory::continue_from_last_good_point`] refuses an undamaged one, and fails with
    /// the purge's other refusals.
    pub async fn delete_session(&self, session_id: SessionId) -> Result<(), RecoveryActionError> {
        let _action = self.recovery_actions.acquire(session_id).await;
        let is_create_unfinished = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RecoveryActionError>(is_unfinished_create(reader, &session_id)?)
            })
            .await?;
        let deletion = if is_create_unfinished {
            SessionDeletion::UnfinishedCreate
        } else if self
            .deps
            .status
            .read_session_write_refusal(&session_id)
            .is_some()
        {
            SessionDeletion::DamagedHistory
        } else {
            return Err(self.refusal_of_undamaged(session_id).await);
        };
        match self
            .deps
            .purge
            .purge_deleted_session(session_id, deletion)
            .await
        {
            Ok(()) => Ok(()),
            Err(SessionDeletePurgeError::Refused(refusal)) => {
                Err(RecoveryActionError::DeleteRefused(refusal))
            }
            Err(SessionDeletePurgeError::NotDeletable) => {
                Err(self.refusal_of_undamaged(session_id).await)
            }
            Err(SessionDeletePurgeError::Failed(failure)) => {
                Err(RecoveryActionError::Purge(failure))
            }
        }
    }

    // Skips the session's damaged events through its head under `hold`, then continues it past
    // them; the outer failure is one before the skip landed, the inner one any after it.
    async fn skip_and_continue_held(
        &self,
        session_id: SessionId,
        point: &LastGoodPoint,
        hold: &SessionAppendHold,
    ) -> Result<Result<(), RecoveryActionError>, RecoveryActionError> {
        // An append that let the lock go before its commit lands first, so the head names it.
        self.deps.writer.flush().await;
        let head = self
            .deps
            .projection_rebuild
            .read_head_sequence(session_id)
            .await?;
        let skip = SessionEvent::SessionDamagedEventsSkipped(SessionDamagedEventsSkippedPayload {
            session_id,
            from_sequence: point.damaged_from_sequence,
            to_sequence: sequence_of(head).expect("a damaged log's head is a sequence"),
        });
        self.deps
            .appender
            .append_held(
                hold,
                SessionEventDraft::of_session(session_id, &skip)?,
                SessionEventLinkage::default(),
            )
            .await
            .map_err(RecoveryActionError::Skip)?;
        self.deps.status.mark_session_continuing(&session_id);
        Ok(self.continue_held(session_id, hold).await)
    }

    // The rebuild past the skip and the settle of the live runs, under the continue's hold. Where
    // the stop intent names the session its runs end as the Stop ends them, and its name is
    // dropped once that settle has committed.
    async fn continue_held(
        &self,
        session_id: SessionId,
        hold: &SessionAppendHold,
    ) -> Result<(), RecoveryActionError> {
        self.deps
            .projection_rebuild
            .rebuild(
                ProjectionRebuildRequest {
                    session_id,
                    is_forced: true,
                    before_sequence: None,
                    stop: None,
                },
                Some(hold),
            )
            .await?;
        let is_named = self
            .deps
            .stop_intent
            .read()
            .await
            .is_some_and(|intent| intent.names(&session_id));
        let end = if is_named {
            LiveRunsEnd::AtStop
        } else {
            LiveRunsEnd::AfterRestart(None)
        };
        self.deps
            .restart_settle
            .settle_live(session_id, &BTreeSet::new(), end, Some(hold), None)
            .await?;
        if is_named {
            self.deps
                .stop_intent
                .drop_named(&session_id)
                .await
                .map_err(RecoveryActionError::StopIntent)?;
        }
        Ok(())
    }

    // Puts a session whose continue failed after its skip back at `point`, its cursor marked stale
    // first so the next start rebuilds it past the skip.
    async fn mark_back_at_point(
        &self,
        session_id: SessionId,
        point: LastGoodPoint,
        failure: RecoveryActionError,
    ) -> RecoveryActionError {
        let marked = self
            .deps
            .writer
            .write(vec![mark_stale_statement(&session_id)])
            .await;
        self.deps
            .status
            .mark_session_at_last_good_point(&session_id, point);
        RecoveryActionError::Unfinished(Box::new(CleanupFailures::new(
            failure,
            marked.err().into_iter().collect(),
            "continuing a damaged session",
        )))
    }

    // The refusal of an action on a session the recovery state holds no damage of.
    async fn refusal_of_undamaged(&self, session_id: SessionId) -> RecoveryActionError {
        let exists = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RecoveryActionError>(session_exists(reader, &session_id)?)
            })
            .await;
        match exists {
            Ok(true) => RecoveryActionError::Refused {
                session_id,
                reason: SessionRecoveryRefusedReason::NotDamaged,
            },
            Ok(false) => RecoveryActionError::NotFound(session_id),
            Err(failure) => failure,
        }
    }

    /// Rebuilds the session's projections through its last good point after `failure` stopped its
    /// rebuild, and answers the point: the first event that cannot be read or folded, moved back
    /// to an earlier event that still contradicts the fold. `None` when no event before it can be
    /// read. Each rebuild ends before its next page once `stop` fires, failing with
    /// [`ProjectionRebuildError::Stopped`]; any other failure is the store's own, as it came.
    pub(crate) async fn rebuild_through_last_good_point(
        &self,
        failure: &ProjectionFailure,
        stop: &CancellationToken,
    ) -> Result<Option<LastGoodPoint>, DamagedHistoryError> {
        let session_id = failure.session_id;
        let first_unreadable = self.find_first_unreadable_sequence(session_id).await?;
        let mut damaged_from_sequence = first_unreadable.map_or(failure.sequence, |unreadable| {
            unreadable.min(failure.sequence)
        });
        loop {
            let rebuilt = self
                .deps
                .projection_rebuild
                .rebuild(
                    ProjectionRebuildRequest {
                        session_id,
                        is_forced: true,
                        before_sequence: Some(damaged_from_sequence),
                        stop: Some(stop.clone()),
                    },
                    None,
                )
                .await;
            match rebuilt {
                Ok(_rebuilt) => break,
                Err(ProjectionRebuildError::ProjectionFailure(failures))
                    if failures.original().sequence < damaged_from_sequence =>
                {
                    damaged_from_sequence = failures.original().sequence;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let point = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                read_last_good_point(reader, &session_id, damaged_from_sequence)
            })
            .await?;
        Ok(point)
    }

    // The first event of the session that is not a well-formed event or that its registered shape
    // refuses, read across every type; `None` when every event reads.
    async fn find_first_unreadable_sequence(
        &self,
        session_id: SessionId,
    ) -> Result<Option<i64>, DamagedHistoryError> {
        let mut after_sequence = START_OF_LOG_POSITION;
        loop {
            let page = match self
                .deps
                .session_events
                .read_events_after_sequence(EventsReadAfterSequenceRequest {
                    session_id,
                    after_sequence,
                    limit: Some(REBUILD_PAGE_SIZE),
                    event_types: None,
                    before_sequence: None,
                })
                .await
            {
                Ok(page) => page,
                Err(SessionServiceError::Log(SessionLogReadError::Malformed(malformed))) => {
                    return Ok(Some(malformed.sequence));
                }
                Err(error) => return Err(DamagedHistoryError::Log(error)),
            };
            if let Some(unreadable) = page
                .events
                .iter()
                .find(|envelope| SessionEvent::from_envelope(envelope).is_err())
            {
                return Ok(Some(i64::from(unreadable.sequence)));
            }
            if !page.has_more {
                return Ok(None);
            }
            after_sequence = page.next_sequence;
        }
    }
}

impl From<RecoveryActionError> for HandlerError {
    /// A session not held and an action it cannot take answer their refusals; any other failure is
    /// a fault in the daemon.
    fn from(error: RecoveryActionError) -> Self {
        match error {
            RecoveryActionError::DeleteRefused(refusal) => Self::Refused(refusal),
            RecoveryActionError::NotFound(session_id) => {
                Self::Refused(DomainError::session_not_found(
                    format!("No session {session_id} is held"),
                    SessionTargetRequest { session_id },
                ))
            }
            RecoveryActionError::Refused { session_id, reason } => Self::Refused(
                DomainError::new(
                    format!("Session {session_id} cannot take that recovery action"),
                    RefusalCode::SessionRecoveryRefused,
                )
                .with_detail(SessionRecoveryRefusedDetails { session_id, reason }),
            ),
            fault @ (RecoveryActionError::Read(_)
            | RecoveryActionError::Pool(_)
            | RecoveryActionError::Rebuild(_)
            | RecoveryActionError::Draft(_)
            | RecoveryActionError::Skip(_)
            | RecoveryActionError::Settle(_)
            | RecoveryActionError::StopIntent(_)
            | RecoveryActionError::Unfinished(_)
            | RecoveryActionError::Unreleased(_)
            | RecoveryActionError::Purge(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

// `failure`, with the release's own failure beside it when letting go what the continue's ended
// runs held failed too.
fn with_release_failure(
    failure: RecoveryActionError,
    released: Result<(), RunEngineError>,
) -> RecoveryActionError {
    match released {
        Ok(()) => failure,
        Err(release) => RecoveryActionError::Unreleased(Box::new(CleanupFailures::new(
            failure,
            vec![release],
            "continuing a damaged session",
        ))),
    }
}

// The point a session damaged from `damaged_from_sequence` opens at, `None` when no event before
// it can be read.
fn read_last_good_point(
    reader: &Connection,
    session_id: &SessionId,
    damaged_from_sequence: i64,
) -> Result<Option<LastGoodPoint>, DamagedHistoryError> {
    let Some(damaged_from) = sequence_of(damaged_from_sequence) else {
        return Ok(None);
    };
    Ok(reader
        .prepare_cached(&SELECT_LAST_EVENT_BEFORE_SQL)?
        .query_row(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@before_sequence": damaged_from_sequence,
            },
            |row| {
                let last_sequence: i64 = row.get(0)?;
                let last_occurred_at = text_column(row, 1, WireInstant::try_from)?;
                Ok(
                    sequence_of(last_sequence).map(|last_sequence| LastGoodPoint {
                        last_sequence,
                        last_occurred_at,
                        damaged_from_sequence: damaged_from,
                    }),
                )
            },
        )
        .optional()?
        .flatten())
}

// A stored sequence as the point carries it; the log's sequences start at zero.
fn sequence_of(sequence: i64) -> Option<SafeInt<0>> {
    u64::try_from(sequence).ok().and_then(SafeInt::new)
}

#[cfg(test)]
mod tests;
