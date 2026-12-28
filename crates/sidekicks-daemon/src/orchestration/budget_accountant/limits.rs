//! Session limit changes and report-driven enforcement. An admission always asks for a fresh
//! total, even before the writer's notification has had a chance to run.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::events::SessionSpendLimitReachedPayload;
use sidekicks_contracts::session::cost::{SessionBudgetState, TokensPerRun, UsdMicros};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_queue::admission::spend_hold::SpendHold;
use sidekicks_queue::error::QueueError;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::budget::limits::{SessionLimits, write_session_limits};
use sidekicks_session::directory::lookups::{ENDED_SESSION_STATES_SQL, write_while_session_exists};
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::read::read_session_live_runs;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::keyed_wait::KeyedWaits;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::{CommitHook, DatabaseWriter};
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::events::session::ownership;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::runtime::Handle;

use super::{BudgetAccountant, BudgetAccountantError};

impl SpendHold for BudgetAccountant {
    fn reached(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<UsdMicros>, QueueError>> {
        Box::pin(async move {
            self.is_at_spend_limit(session_id)
                .await
                .map_err(|error| QueueError::AgentStart(Box::new(error)))
        })
    }
}

/// The one setting the person saved. A concurrent change to the other setting is retained.
pub(crate) enum Change {
    /// Session-wide, in whole micro-dollars.
    Spend(Option<UsdMicros>),
    /// Input and output combined, per run.
    Tokens(Option<TokensPerRun>),
}

/// One listener for the runtime. The writer never waits on a provider or on another write.
pub(crate) struct LimitChanges {
    /// Cost changes committed outside the session event log, scoped to the receipt's readers.
    pub(crate) receipts: KeyedWaits<SessionId, ()>,
    accountant: Arc<BudgetAccountant>,
    writer: Arc<DatabaseWriter>,
    engine: Arc<RunEngine>,
    queue: Arc<RunQueue>,
    appender: Arc<SessionEventAppender>,
    changes: Arc<KeyedLock<SessionId>>,
    pending: Mutex<HashMap<SessionId, Reports>>,
    _following: FollowerAttachment,
}

#[derive(Clone, Copy, Default)]
struct Reports {
    spend: bool,
    interrupted: bool,
    stopped: bool,
}

impl LimitChanges {
    /// Starts enforcement before any run is recovered. Reports racing an earlier fold coalesce.
    pub(crate) fn listen(
        accountant: Arc<BudgetAccountant>,
        writer: Arc<DatabaseWriter>,
        engine: Arc<RunEngine>,
        queue: Arc<RunQueue>,
        appender: Arc<SessionEventAppender>,
        followers: &Arc<SessionEventFollowers>,
    ) -> Arc<Self> {
        let runtime = Handle::current();
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let weak = weak.clone();
            let following = followers.follow_all(move |event| {
                let envelope = &event.envelope;
                if envelope.is_historical() {
                    return Ok(());
                }
                let kind = envelope.event_type();
                let reports = Reports {
                    spend: matches!(
                        kind,
                        SessionEventType::UsageTokenCountRecorded
                            | SessionEventType::UsageCostUpdated
                            | SessionEventType::AgentRunRunning
                    ),
                    interrupted: kind == SessionEventType::AgentRunInterrupted
                        && envelope
                            .payload()
                            .get("trigger")
                            .is_some_and(|cause| cause == "spendLimit"),
                    stopped: kind == SessionEventType::AgentRunStopped
                        && envelope
                            .payload()
                            .get("trigger")
                            .is_some_and(|cause| cause == "tokenLimit"),
                };
                if !reports.spend && !reports.interrupted && !reports.stopped {
                    return Ok(());
                }
                if let Some(service) = weak.upgrade() {
                    let session_id = envelope.session_id();
                    if reports.spend && kind != SessionEventType::AgentRunRunning {
                        service.queue.admission().note_spend_change(session_id);
                    }
                    service.note(&runtime, session_id, reports);
                }
                Ok(())
            });
            Self {
                accountant,
                writer,
                engine,
                queue,
                appender,
                changes: Arc::default(),
                receipts: KeyedWaits::default(),
                pending: Mutex::default(),
                _following: following,
            }
        })
    }

    /// Publish a saved duration or later price from the committing writer. A call can end
    /// without a transcript notice, and a missing price may arrive after its caller leaves.
    pub(crate) fn voice_commit(
        self: &Arc<Self>,
        sessions: impl IntoIterator<Item = SessionId> + Send + 'static,
    ) -> CommitHook {
        let runtime = Handle::current();
        let service = Arc::clone(self);
        Box::new(move |_| {
            for id in sessions {
                service.receipts.settle_all(&id, ());
                service.queue.admission().note_spend_change(id);
                service.note(
                    &runtime,
                    id,
                    Reports {
                        spend: true,
                        ..Reports::default()
                    },
                );
            }
        })
    }

    /// A crash can follow a saved raise before the queue records its release.
    /// Revisit the matching ends through the same device and eligibility checks
    /// as a live report. Previously admitted releases belong to queue recovery.
    pub(crate) async fn recover(self: &Arc<Self>) -> Result<(), QueueError> {
        let sessions = self
            .accountant
            .pool
            .read(ReadLength::Short, |reader| {
                let sql = format!(
                    "SELECT b.session_id,
                     b.spend_released_by IS NOT NULL
                       AND (b.spend_held OR COUNT(e.id) FILTER (WHERE e.type=?1)),
                     b.tokens_raised_by IS NOT NULL AND COUNT(e.id) FILTER (WHERE e.type=?2)
                 FROM session_budgets b JOIN sessions s ON s.id=b.session_id
                 LEFT JOIN runs r ON r.session_id=b.session_id
                 LEFT JOIN session_events e ON e.run_id=r.run_id AND e.session_id=b.session_id
                   AND e.run_version=r.run_version AND e.historical=0 AND e.type IN (?1,?2)
                   AND NOT EXISTS (SELECT 1 FROM queue_limit_releases q WHERE q.end_event_id=e.id)
                 WHERE s.state NOT IN ({}) AND {} AND
                       (b.spend_released_by IS NOT NULL OR b.tokens_raised_by IS NOT NULL)
                 GROUP BY b.session_id",
                    *ENDED_SESSION_STATES_SQL,
                    ownership::writable_sql("s.id"),
                );
                let mut statement = reader.prepare(&sql)?;
                let ends = [
                    SessionEventType::AgentRunInterrupted.as_str(),
                    SessionEventType::AgentRunStopped.as_str(),
                ];
                let rows = statement.query_map(ends, |row| {
                    let session_id = text_column(row, 0, |text| SessionId::new(&text))?;
                    let reports = Reports {
                        spend: false,
                        interrupted: row.get(1)?,
                        stopped: row.get(2)?,
                    };
                    Ok((session_id, reports))
                })?;
                Ok::<_, QueueError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let runtime = Handle::current();
        for (session_id, reports) in sessions {
            if reports.interrupted || reports.stopped {
                self.note(&runtime, session_id, reports);
            }
        }
        Ok(())
    }

    fn note(self: &Arc<Self>, runtime: &Handle, session_id: SessionId, reports: Reports) {
        let mut pending = lock(&self.pending);
        if let Some(owed) = pending.get_mut(&session_id) {
            owed.spend |= reports.spend;
            owed.interrupted |= reports.interrupted;
            owed.stopped |= reports.stopped;
        } else {
            // Join the FIFO before the writer can answer a flush, even if an earlier
            // capture is still waiting. Only the detached task waits for its turn.
            let mut admission = ownership::SESSION_WRITES.read(session_id).boxed();
            let started = tokio::task::unconstrained(admission.as_mut()).now_or_never();
            pending.insert(session_id, reports);
            drop(pending);
            let service = Arc::clone(self);
            runtime.spawn(async move {
                let hold = match started {
                    Some(hold) => hold,
                    None => admission.await,
                };
                service.drain(session_id, Arc::new(hold)).await;
            });
        }
    }

    async fn drain(
        self: Arc<Self>,
        session_id: SessionId,
        admission: Arc<KeyReadHold<'static, SessionId>>,
    ) {
        let mut waits = RETRY_WAITS.into_iter();
        loop {
            let reports = {
                let mut pending = lock(&self.pending);
                let next =
                    std::mem::take(pending.get_mut(&session_id).expect("one drain per session"));
                if !next.spend && !next.interrupted && !next.stopped {
                    pending.remove(&session_id);
                    return;
                }
                next
            };
            let result = async {
                let _held = self.changes.acquire(session_id).await;
                if ownership::writable_through::<BudgetAccountantError>(
                    &self.accountant.pool,
                    session_id,
                )
                .await?
                {
                    self.check(session_id, reports, &admission).await?;
                }
                Ok::<_, HandlerError>(())
            }
            .await;
            if let Err(error) = result {
                if matches!(error, HandlerError::Internal(_))
                    && let Some(wait) = waits.next()
                {
                    self.note(&Handle::current(), session_id, reports);
                    tokio::time::sleep(wait).await;
                    continue;
                }
                tracing::error!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not apply the session limits"
                );
            }
            waits = RETRY_WAITS.into_iter();
        }
    }

    /// Persists a change and follows through on any stop or continue even after disconnection.
    pub(crate) async fn update(
        self: Arc<Self>,
        session_id: SessionId,
        change: Change,
        device: DeviceId,
    ) -> Result<SessionBudgetState, HandlerError> {
        // This task can outlive the caller's admission after a disconnect.
        let Some(hold) =
            ownership::admit::<BudgetAccountantError>(&self.accountant.pool, session_id).await?
        else {
            return Err(HandlerError::Refused(SessionAppendRefusal::ReadOnly.into()));
        };
        Arc::clone(&self.changes).run_held(session_id, async move {
            let admission = Arc::new(hold);
            let previous = self.accountant.budget(session_id).await?;
            let mut limits = SessionLimits {
                spend_limit: previous.spend_limit_usd_micros,
                tokens_per_run: previous.tokens_per_run,
            };
            let mut reports = Reports::default();
            match change {
                Change::Spend(limit) => {
                    limits.spend_limit = limit;
                    reports.spend = true;
                    reports.interrupted = previous.spend_limit_usd_micros.is_some_and(|old| {
                        previous.committed_spend_usd_micros.0 >= old.0 &&
                        limit.is_none_or(|new| new.0 > previous.committed_spend_usd_micros.0)
                    });
                }
                Change::Tokens(limit) => {
                    limits.tokens_per_run = limit;
                    reports.stopped = previous.tokens_per_run.is_some_and(|old| limit.is_none_or(|new| new.0 > old.0));
                }
            }
            let statement = write_session_limits(session_id, limits, device.as_str(), &WireInstant::now());
            write_while_session_exists(&self.writer, &session_id, statement).await?;
            if reports.spend {
                self.queue.admission().note_spend_change(session_id);
            }
            if let Err(error) = self.check(session_id, reports, &admission).await {
                if matches!(error, HandlerError::Internal(_)) {
                    self.note(&Handle::current(), session_id, reports);
                }
                return Err(error);
            }
            self.accountant.budget(session_id).await
        }, move |result| {
            if let Err(error) = result {
                tracing::error!(%session_id, %error, "session limit change failed after disconnect");
            }
        }).await.map_err(internal)?
    }

    async fn check(
        &self,
        session_id: SessionId,
        reports: Reports,
        admission: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<(), HandlerError> {
        if (reports.spend || reports.interrupted)
            && let Some(limit) = self.accountant.is_at_spend_limit(session_id).await?
        {
            self.stop(session_id, limit).await?;
        } else if reports.interrupted {
            self.release(session_id, admission).await?;
        }
        if reports.stopped
            && let Some(device) = self.raising_device(session_id, false).await?
        {
            self.queue
                .continue_token_limited_runs(session_id, device, admission)
                .await?;
        }
        Ok(())
    }

    // The last provider can acknowledge an interrupt after the raise. Its event uses the
    // raising device too, and the queue accepts one release per interrupted end.
    async fn raising_device(
        &self,
        session_id: SessionId,
        spend: bool,
    ) -> Result<Option<DeviceId>, HandlerError> {
        Ok(self
            .accountant
            .pool
            .read(ReadLength::Short, move |reader| {
                let sql = if spend {
                    "SELECT spend_released_by FROM session_budgets WHERE session_id = ?1"
                } else {
                    "SELECT tokens_raised_by FROM session_budgets WHERE session_id = ?1"
                };
                Ok::<_, BudgetAccountantError>(reader.query_row(
                    sql,
                    [session_id.text().as_str()],
                    |row| optional_text_column(row, 0, closed_word::<DeviceId>),
                )?)
            })
            .await?)
    }

    async fn release(
        &self,
        session_id: SessionId,
        admission: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<(), HandlerError> {
        let Some(device) = self.raising_device(session_id, true).await? else {
            return Ok(());
        };
        let statement = hold_statement(session_id, false);
        write_while_session_exists(&self.writer, &session_id, statement).await?;
        self.queue
            .continue_spend_limited_runs(session_id, device, admission)
            .await?;
        Ok(())
    }

    async fn stop(&self, session_id: SessionId, limit: UsdMicros) -> Result<(), HandlerError> {
        let read_bound = session_read_bound(&*self.accountant.damage, &session_id, None);
        let (held, live) = self
            .accountant
            .pool
            .read(ReadLength::Short, move |reader| {
                let held: bool = reader.query_row(
                    "SELECT spend_held FROM session_budgets WHERE session_id=?1",
                    [session_id.text().as_str()],
                    |row| row.get(0),
                )?;
                Ok::<_, BudgetAccountantError>((
                    held,
                    read_session_live_runs(reader, &session_id, read_bound)?,
                ))
            })
            .await?;
        if !held {
            let event = SessionEventDraft::new(
                SessionSpendLimitReachedPayload {
                    session_id,
                    spend_limit_usd_micros: limit,
                },
                SessionEvent::SessionSpendLimitReached,
            )
            .map_err(internal)?;
            let linkage = SessionEventLinkage {
                transactional_prelude: vec![hold_statement(session_id, true)],
                ..SessionEventLinkage::default()
            };
            self.appender
                .append(event, linkage)
                .await
                .map_err(internal)?;
        }
        // Give every live provider its stop even if a sibling's interrupt fails.
        let stops = live
            .into_iter()
            .filter(|run| run.state != RunState::Queued)
            .map(|run| self.engine.stop_at_spend_limit(run.run_id));
        for result in join_all(stops).await {
            result.map_err(internal)?;
        }
        Ok(())
    }
}

fn hold_statement(session_id: SessionId, held: bool) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(if held {
            "UPDATE session_budgets SET spend_held=1, spend_released_by=NULL WHERE session_id=@sessionId"
        } else {
            "UPDATE session_budgets SET spend_held=0 WHERE session_id=@sessionId"
        }),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
