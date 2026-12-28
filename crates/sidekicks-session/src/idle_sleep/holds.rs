//! What keeps a session's process up, each read where its owner keeps it: a turn the run engine
//! has in flight, a message waiting in the session's queue, a command the running set holds, and
//! the holds the session's provider keeps (its open requests, a side question and its timed fires).
//! The holds the daemon's own parts register are counted by the idle sleep itself.

use jiff::Timestamp;
use rusqlite::Connection;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemState;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::idle_sleep::{IdleSleepHolds, KeptSchedule};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::idle_sleep::IdleSleepError;
use crate::idle_sleep::kept_schedules::holds_awake;
use crate::queue_store::QueueItemReader;
use crate::run::live_count::is_live;
use crate::run::read::RunStateReader;

/// Where a session's holds are read.
pub(super) struct HoldSources<'sources> {
    /// The read pool the runs and the queue are read on.
    pub(super) pool: &'sources DatabaseReadPool,
    /// The sessions' running commands.
    pub(super) running_commands: &'sources RunningCommandSets,
    /// The session's driver.
    pub(super) driver: &'sources dyn ProviderDriver,
}

/// What one read of a session's holds found: whether one holds the session awake, and the timed
/// fires its provider keeps, which the idle sleep stores for the session.
pub(super) struct SessionHolds {
    /// Whether anything holds the session awake.
    pub(super) is_held: bool,
    /// A queued prompt can wait for another writer. Active work and unanswered
    /// requests still need their original process.
    pub(super) prevents_release: bool,
    /// Queued and paused runs still own their settings even if the process can sleep.
    pub(super) has_runs: bool,
    /// The timed fires the provider keeps.
    pub(super) schedules: Vec<KeptSchedule>,
}

/// A session's live runs as one read found them, each by its id and state in id order, so two
/// reads compare equal only where no run started, ended or moved between them.
pub(super) type LiveRunStates = Vec<(RunId, RunState)>;

/// Reads `session_id`'s live runs on `reader`, each by its id and state in id order. Fails when
/// SQLite refuses the read or a stored run does not read.
fn read_live_run_states(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<LiveRunStates> {
    let mut runs: LiveRunStates = RunStateReader::new(reader)
        .list_live_runs(Some(session_id))?
        .into_iter()
        .map(|live| (live.run_id, live.run.state))
        .collect();
    runs.sort_unstable_by_key(|(run_id, _)| *run_id);
    Ok(runs)
}

/// Reads `session_id`'s live runs on `pool`, as [`read_live_run_states`] does. Fails as the pool
/// or the read fails.
pub(super) async fn read_live_runs(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<LiveRunStates, IdleSleepError> {
    pool.read(
        ReadLength::Short,
        move |reader| -> Result<LiveRunStates, IdleSleepError> {
            Ok(read_live_run_states(reader, &session_id)?)
        },
    )
    .await
}

/// Reads every hold on `session_id` at `now`. Fails as the driver's read, the pool or the read
/// fails.
pub(super) async fn read_session_holds(
    sources: &HoldSources<'_>,
    session_id: SessionId,
    now: Timestamp,
) -> Result<SessionHolds, IdleSleepError> {
    let provider_holds = sources.driver.idle_sleep_holds(session_id).await?;
    let (runs, is_message_waiting) = sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, IdleSleepError> {
                let runs = read_live_run_states(reader, &session_id)?;
                // A message the run has not taken yet; one not delivered is the person's to resend.
                let is_message_waiting = !QueueItemReader::new(reader)
                    .list(&session_id, None, Some(QueueItemState::Queued))?
                    .is_empty();
                Ok((runs, is_message_waiting))
            },
        )
        .await?;
    let process_busy = sources.running_commands.has_running_commands(session_id)
        || provider_busy(&provider_holds, now);
    Ok(SessionHolds {
        is_held: process_busy
            || is_message_waiting
            || runs.iter().any(|(_, state)| is_live(*state)),
        prevents_release: process_busy || runs.iter().any(|(_, state)| *state != RunState::Queued),
        has_runs: !runs.is_empty(),
        schedules: provider_holds.schedules,
    })
}

pub(super) fn provider_busy(holds: &IdleSleepHolds, now: Timestamp) -> bool {
    holds.open_requests > 0
        || holds.is_side_question_running
        || holds
            .schedules
            .iter()
            .any(|schedule| holds_awake(schedule, now))
}
