//! The timed fires a provider keeps for a session: when each holds the session awake and when it
//! wakes the session from its sleep, and their rows, kept so the daemon's next start finds each
//! sleeping session's fires. A one-shot fire holds the session until two minutes after it fires,
//! and a sleeping session wakes two minutes before it. A recurring job holds the session for as
//! long as the provider reports it, with no time of the daemon's own, since its runs are the
//! provider's to make and a sleeping session's job makes none. The idle sleep stores a session's
//! fires as its driver reports them, replacing its rows whole when they changed. A fire with no
//! job id is a wake-up, which a resume never brings back, so it wakes no sleeping session. A row
//! that does not read is logged and left out, never failing the read of the others, and the rows
//! of a session closed or deleted go at the daemon's next start.

use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::sync::LazyLock;

use jiff::{SignedDuration, Timestamp};
use rusqlite::Connection;
use rusqlite::types::Value;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::instant::{NotAnInstant, WireInstant};
use sidekicks_provider::driver::idle_sleep::KeptSchedule;
use sidekicks_provider::port::session_schedule_store::SessionScheduleStore;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use crate::idle_sleep::{IdleSleepError, SessionIdleSleep, SleepPhase};

/// How long before a one-shot fire its sleeping session wakes, and how long after it the session
/// stays held.
pub(super) const FIRE_MARGIN: SignedDuration = SignedDuration::from_mins(2);

// The rows of each session that is neither closed nor being deleted, each session's in its order.
static SELECT_KEPT_SCHEDULES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT kept.session_id, kept.fires_at, kept.cron, kept.next_fire_at, kept.expires_at,
    kept.job_id
  FROM session_kept_schedules AS kept
  JOIN sessions ON sessions.id = kept.session_id
  WHERE sessions.state NOT IN ('{closed}', '{purge_requested}')
  ORDER BY kept.session_id, kept.position",
        closed = <&'static str>::from(SessionState::Closed),
        purge_requested = <&'static str>::from(SessionState::PurgeRequested),
    )
});

// Drops the rows of every session closed, being deleted or gone, which a crash before the close's
// own delete left.
static DELETE_CLOSED_SESSIONS_SCHEDULES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM session_kept_schedules
  WHERE NOT EXISTS (SELECT 1 FROM sessions
    WHERE sessions.id = session_kept_schedules.session_id
      AND sessions.state NOT IN ('{closed}', '{purge_requested}'))",
        closed = <&'static str>::from(SessionState::Closed),
        purge_requested = <&'static str>::from(SessionState::PurgeRequested),
    )
});

const SELECT_SESSION_KEPT_SCHEDULES_SQL: &str = "SELECT fires_at, cron, next_fire_at, expires_at,
    job_id
  FROM session_kept_schedules WHERE session_id = ?1 ORDER BY position";

const DELETE_KEPT_SCHEDULES_SQL: &str =
    "DELETE FROM session_kept_schedules WHERE session_id = @sessionId";

const INSERT_KEPT_SCHEDULE_SQL: &str = "INSERT INTO session_kept_schedules
    (session_id, position, job_id, fires_at, cron, next_fire_at, expires_at)
  VALUES (@sessionId, @position, @jobId, @firesAt, @cron, @nextFireAt, @expiresAt)";

/// The stored kept schedules the daemon's start takes up: each open session's, in its order, and
/// the sessions with a row that did not read, which is left out so their rows are written again.
#[derive(Default)]
pub(super) struct StoredSchedules {
    /// Each open session's schedules that read, by session, in each session's order.
    pub(super) schedules: Vec<(SessionId, KeptSchedule)>,
    /// The sessions with a row that did not read.
    pub(super) damaged_sessions: HashSet<SessionId>,
}

impl SessionIdleSleep {
    /// Stores each awake session's timed fires as its driver reports them, so the next start
    /// resumes a session whose recurring job was made since the last store; the daemon's stop
    /// awaits it just before its drivers shut down, since they forget their sessions then. A read
    /// or a store that fails is written to the log.
    pub async fn store_awake_schedules(&self) {
        let awake: Vec<SessionId> = lock(&self.sessions)
            .iter()
            .filter(|(_, entry)| matches!(entry.phase, SleepPhase::Awake { .. }))
            .map(|(session_id, _)| *session_id)
            .collect();
        for session_id in awake {
            if let Err(error) = self.store_driver_schedules(session_id).await {
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a session's timed fires were not read at the daemon's stop, so its next start \
                     may not resume it"
                );
            }
        }
    }

    // Reads `session_id`'s timed fires from its driver and stores them. Fails as the driver's
    // resolution or its read fails; a failed store is logged by the store itself.
    pub(super) async fn store_driver_schedules(
        &self,
        session_id: SessionId,
    ) -> Result<(), IdleSleepError> {
        let (driver, _) = self.session_driver(session_id).await?;
        let holds = driver.idle_sleep_holds(session_id).await?;
        self.keep_schedules(session_id, &holds.schedules).await;
        Ok(())
    }

    // Keeps `schedules` as `session_id`'s timed fires, which its armed wake follows, and stores
    // them when they differ from those stored; answers whether they are stored. A failed store is
    // logged once and tried again at the session's next store.
    pub(super) async fn keep_schedules(
        &self,
        session_id: SessionId,
        schedules: &[KeptSchedule],
    ) -> bool {
        {
            let mut sessions = lock(&self.sessions);
            let Some(entry) = sessions.get_mut(&session_id) else {
                return true;
            };
            if entry.are_schedules_stored && entry.kept_schedules == schedules {
                return true;
            }
            entry.kept_schedules = schedules.to_vec();
        }
        let stored = self
            .deps
            .writer
            .write(replace_schedules_statements(session_id, schedules))
            .await;
        // The guard ends with this block, before any wait.
        let is_stored = {
            let mut sessions = lock(&self.sessions);
            sessions.get_mut(&session_id).map(|entry| match &stored {
                // A newer read kept other fires while this one was written; the next store
                // stores them.
                Ok(_) => {
                    entry.are_schedules_stored = entry.kept_schedules == schedules;
                    entry.store_failures.mark_succeeded();
                    true
                }
                Err(error) => {
                    entry.are_schedules_stored = false;
                    if entry.store_failures.is_first_failure() {
                        tracing::warn!(
                            session_id = %session_id,
                            error = error as &(dyn Error + 'static),
                            "a session's timed fires were not stored; it is not slept until a \
                             later store goes through"
                        );
                    }
                    false
                }
            })
        };
        let Some(is_stored) = is_stored else {
            // `forget` let the session go while this write ran, so its delete may have landed
            // first; a forgotten session keeps no rows.
            self.delete_forgotten_schedules(session_id).await;
            return stored.is_ok();
        };
        is_stored
    }

    // Deletes the rows of every session closed, being deleted or gone, as at the daemon's start,
    // after a crash before a close's own delete. A delete that fails is written to the log; the
    // next start deletes them, and the start's read leaves them out meanwhile.
    pub(super) async fn delete_closed_sessions_schedules(&self) {
        let deleted = self
            .deps
            .writer
            .write(vec![delete_closed_sessions_schedules_statement()])
            .await;
        if let Err(error) = deleted {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the timed fires of closed sessions were not removed; the next start removes them"
            );
        }
    }

    // Deletes the rows of `session_id`, which `forget` let go while a store of it ran. A delete
    // that fails is written to the log; the next start, which forgets the closed session, deletes
    // them.
    async fn delete_forgotten_schedules(&self, session_id: SessionId) {
        let deleted = self
            .deps
            .writer
            .write(vec![delete_schedules_statement(session_id)])
            .await;
        if let Err(error) = deleted {
            tracing::warn!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "a closed session's timed fires were not removed; the next start removes them"
            );
        }
    }
}

impl SessionScheduleStore for SessionIdleSleep {
    fn hold_released(&self, session_id: SessionId) {
        if let Some(entry) = lock(&self.sessions).get_mut(&session_id) {
            entry.release = None;
        }
    }

    fn store_schedules(&self, session_id: SessionId) {
        self.hold_released(session_id);
        // Once the idle sleep stopped, the daemon's stop stores each awake session's fires itself
        // just before the drivers shut down; they forget their sessions as they close, so a store
        // then would write each session's fires away.
        if self.transitions.is_closed() {
            return;
        }
        let idle_sleep = self.shared();
        // Two stores of one session may race, an older read stored last; `keep_schedules` then
        // finds the fires it keeps unlike the next check's read, which stores them again.
        self.transitions.spawn(async move {
            if let Err(error) = idle_sleep.store_driver_schedules(session_id).await {
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a session's changed timed fires were not read; its next store, at a check \
                     while it is awake and unheld, before its sleep or at the daemon's stop, \
                     stores them"
                );
            }
        });
    }
}

/// Whether `schedule` holds its session awake at `now`: a one-shot fire until two minutes after it
/// fires, and a recurring job always, since the provider reports one only while it keeps it.
pub(super) fn holds_awake(schedule: &KeptSchedule, now: Timestamp) -> bool {
    match schedule {
        KeptSchedule::Once { fires_at, .. } => now < shifted(*fires_at, FIRE_MARGIN),
        KeptSchedule::Recurring { .. } => true,
    }
}

/// The earliest instant one of `schedules` wakes its sleeping session: two minutes before its next
/// one-shot job's fire after `now`; `None` when none is ahead. A recurring job books no wake: its
/// session is resumed at once instead. A fire with no job id books none either: it is a wake-up,
/// which a resume does not bring back, so nothing would fire.
pub(super) fn next_wake_at(schedules: &[KeptSchedule], now: Timestamp) -> Option<Timestamp> {
    schedules
        .iter()
        .filter_map(|schedule| match schedule {
            KeptSchedule::Once {
                fires_at,
                job_id: Some(_),
            } => (*fires_at > now).then_some(*fires_at),
            KeptSchedule::Once { job_id: None, .. } | KeptSchedule::Recurring { .. } => None,
        })
        .min()
        .map(|fire| shifted(fire, -FIRE_MARGIN))
}

/// Drops from `schedules` each recurring job whose expiry is at or before `now`, which a resume of
/// the session's conversation no longer restores; answers whether one was dropped.
pub(super) fn drop_expired_jobs(schedules: &mut Vec<KeptSchedule>, now: Timestamp) -> bool {
    let count_before = schedules.len();
    schedules.retain(|schedule| match schedule {
        KeptSchedule::Recurring {
            expires_at: Some(expires_at),
            ..
        } => *expires_at > now,
        KeptSchedule::Once { .. } | KeptSchedule::Recurring { .. } => true,
    });
    schedules.len() < count_before
}

/// Whether `schedules` hold a recurring job, which holds its session awake.
pub(super) fn holds_recurring_job(schedules: &[KeptSchedule]) -> bool {
    schedules
        .iter()
        .any(|schedule| matches!(schedule, KeptSchedule::Recurring { .. }))
}

// `instant` moved by `margin`, held at the ends of time.
fn shifted(instant: Timestamp, margin: SignedDuration) -> Timestamp {
    instant
        .saturating_add(margin)
        .expect("a signed duration carries no calendar unit")
}

/// Every stored kept schedule of a session neither closed nor being deleted, by session, in each
/// session's order; a row whose session id or schedule does not read is logged and left out. Fails
/// when SQLite refuses the read.
pub(super) fn read_stored_schedules(reader: &Connection) -> rusqlite::Result<StoredSchedules> {
    let mut statement = reader.prepare_cached(SELECT_KEPT_SCHEDULES_SQL.as_str())?;
    let rows = statement.query_map([], |row| {
        Ok((
            text_column(row, 0, |text| SessionId::new(&text)),
            stored_schedule(row, 1),
        ))
    })?;
    let mut stored = StoredSchedules::default();
    for row in rows {
        match row? {
            (Ok(session_id), Ok(schedule)) => stored.schedules.push((session_id, schedule)),
            (Ok(session_id), Err(fault)) => {
                log_unreadable_row(Some(session_id), &fault);
                stored.damaged_sessions.insert(session_id);
            }
            // A row whose session id does not read names no session to write again.
            (Err(fault), _) => log_unreadable_row(None, &fault),
        }
    }
    Ok(stored)
}

/// `session_id`'s stored kept schedules, in its order, read by the table's key; a row that does
/// not read is logged and left out. Fails when SQLite refuses the read.
pub fn read_session_schedules(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<KeptSchedule>> {
    let mut statement = reader.prepare_cached(SELECT_SESSION_KEPT_SCHEDULES_SQL)?;
    let rows = statement.query_map([session_id.text().as_str()], |row| {
        Ok(stored_schedule(row, 0))
    })?;
    let mut schedules = Vec::new();
    for row in rows {
        match row? {
            Ok(schedule) => schedules.push(schedule),
            Err(fault) => log_unreadable_row(Some(session_id), &fault),
        }
    }
    Ok(schedules)
}

// Logs a stored kept schedule's row whose `fault` keeps it from reading, of `session_id` where its
// id read.
fn log_unreadable_row(session_id: Option<SessionId>, fault: &rusqlite::Error) {
    tracing::warn!(
        session_id = session_id.map(tracing::field::display),
        error = fault as &(dyn Error + 'static),
        "a session's stored timed fire does not read and is left out"
    );
}

// The schedule a row stores in its columns from `first` on: the one-shot fire, the cron, the
// recurring job's next run and expiry, and the provider's id for the job, each where the provider
// named one.
fn stored_schedule(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<KeptSchedule> {
    let fires_at = optional_text_column(row, first, stored_instant)?;
    let cron: Option<String> = row.get(first + 1)?;
    let next_fire_at = optional_text_column(row, first + 2, stored_instant)?;
    let expires_at = optional_text_column(row, first + 3, stored_instant)?;
    let job_id: Option<String> = row.get(first + 4)?;
    Ok(match (fires_at, cron) {
        (Some(fires_at), _) => KeptSchedule::Once { fires_at, job_id },
        (None, cron) => KeptSchedule::Recurring {
            cron: cron.expect("the table's check holds a cron where no fire is stored"),
            next_fire_at,
            expires_at,
            job_id,
        },
    })
}

/// The statements that replace `session_id`'s stored schedules with `schedules`, in one write. A
/// fire or a recurring job's stated expiry before the year 0000, which no stored instant writes,
/// is left out; a recurring job with no expiry is stored with none.
fn replace_schedules_statements(
    session_id: SessionId,
    schedules: &[KeptSchedule],
) -> Vec<WriteStatement> {
    let session_text = session_id.text();
    let mut statements = vec![delete_schedules_statement(session_id)];
    for (position, schedule) in schedules.iter().enumerate() {
        let (job_id, fires_at, cron, next_fire_at, expires_at) = match schedule {
            KeptSchedule::Once { fires_at, job_id } => {
                let Some(fires_at) = WireInstant::from_timestamp(*fires_at) else {
                    continue;
                };
                (job_id, Some(fires_at), None, None, None)
            }
            KeptSchedule::Recurring {
                cron,
                next_fire_at,
                expires_at,
                job_id,
            } => {
                let expires_at = match expires_at.map(WireInstant::from_timestamp) {
                    Some(None) => continue,
                    stored => stored.flatten(),
                };
                (
                    job_id,
                    None,
                    Some(cron.as_str()),
                    next_fire_at.and_then(WireInstant::from_timestamp),
                    expires_at,
                )
            }
        };
        statements.push(WriteStatement {
            sql: Cow::Borrowed(INSERT_KEPT_SCHEDULE_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_text.as_str()),
                (
                    Cow::Borrowed("@position"),
                    Value::Integer(
                        i64::try_from(position).expect("a list's position fits an integer"),
                    ),
                ),
                nullable_text_binding("@jobId", job_id.as_deref()),
                nullable_text_binding("@firesAt", fires_at.as_ref().map(WireInstant::as_str)),
                nullable_text_binding("@cron", cron),
                nullable_text_binding(
                    "@nextFireAt",
                    next_fire_at.as_ref().map(WireInstant::as_str),
                ),
                nullable_text_binding("@expiresAt", expires_at.as_ref().map(WireInstant::as_str)),
            ]),
            expected_row_count: Some(1),
        });
    }
    statements
}

// The statement that drops the stored schedules of every session closed, being deleted or gone.
fn delete_closed_sessions_schedules_statement() -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_CLOSED_SESSIONS_SCHEDULES_SQL.as_str()),
        bindings: StatementBindings::None,
        expected_row_count: None,
    }
}

/// The statement that drops every stored schedule of `session_id`.
pub(super) fn delete_schedules_statement(session_id: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_KEPT_SCHEDULES_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            session_id.text().as_str(),
        )]),
        expected_row_count: None,
    }
}

// A stored instant read back as a timestamp.
fn stored_instant(text: String) -> Result<Timestamp, NotAnInstant> {
    WireInstant::try_from(text)?.timestamp().ok_or(NotAnInstant)
}
