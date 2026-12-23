//! The daemon's recovery state as the status read serves it: `rebuilding` while the restart's pass
//! runs, `blocked` once the local store has failed, and `degraded` while a session's history is
//! damaged. The whole daemon refuses writes until the pass has listed what it must rebuild, and a
//! call that names no session until the pass ends; from then a session the pass listed refuses
//! every call that names it until it is rebuilt and its runs settled, and every event until the
//! pass comes to settle those runs. A damaged session, open at its last good point or unreadable,
//! refuses its writes. A run halted after the restart on a question for the person lists its
//! session `blocked`, or under its damage, and refuses nothing; the read forgets a halt once its
//! run has ended, and a failed resume once the session's next run starts.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use sidekicks_contracts::daemon::recovery::{
    DaemonRecoveryHaltedRun, DaemonRecoverySession, DaemonRecoverySessionState,
    DaemonRecoveryState, DaemonRecoveryStatus, DaemonWriteRefusedRecovery,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::directory::SessionListDamage;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::recovery::{
    SessionHistoryDamagedDetails, SessionHistoryDamagedRecovery, SessionRebuildingDetails,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_queue::service::answer_continue::HaltedRunRecord;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};

/// The statements the status read runs: the read of a halted run's stored state.
pub const RECOVERY_STATUS_STATEMENT_CAPACITY: usize = 1;

// Why the status read could not check its halted runs against their stored states.
#[derive(Debug, thiserror::Error)]
enum HaltCheckError {
    #[error("a halted run's stored state could not be read or decoded")]
    Read(#[from] rusqlite::Error),
    #[error("the read pool could not run the halted runs' read")]
    Pool(#[from] DatabaseReadError),
}

/// A session's last good point: the last event it opens at, and the first one that is damaged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LastGoodPoint {
    /// The last event the session opens at.
    pub(crate) last_sequence: SafeInt<0>,
    /// When the event at `last_sequence` happened.
    pub(crate) last_occurred_at: WireInstant,
    /// The first damaged event.
    pub(crate) damaged_from_sequence: SafeInt<0>,
}

/// Why a session takes no write, with the details its refusal carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionWriteRefusal {
    /// The restart's pass has yet to rebuild the session.
    Rebuilding(SessionRebuildingDetails),
    /// The session's history is damaged.
    HistoryDamaged(SessionHistoryDamagedDetails),
}

// Where a session the pass listed stands: rebuilding refuses every event, and settling takes the
// events of the runs the pass settles while it still refuses the calls that name it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListedSessionStage {
    Rebuilding,
    Settling,
    Continuing,
}

// Where one damaged session stands, with what each state carries.
enum SessionRecovery {
    Degraded(LastGoodPoint),
    Damaged,
}

/// Holds the daemon's recovery state as the restart's pass and the person's repairs move it.
pub struct RecoveryStatusTracker {
    state: Mutex<TrackerState>,
}

struct TrackerState {
    // Nothing is trusted until the first pass ends, so a status read before it says rebuilding.
    is_pass_running: bool,
    // No write is taken until the pass knows which sessions it must rebuild.
    is_pass_listing: bool,
    has_store_failed: bool,
    // The damaged sessions, in id order, which is the order they were created in.
    sessions: BTreeMap<SessionId, SessionRecovery>,
    directory: Weak<SessionListFeed>,
    // The sessions the pass has yet to rebuild and settle, kept apart from the damaged ones: after
    // a repair of the file that is every session, too many for each status read to carry.
    rebuilding_sessions: HashMap<SessionId, ListedSessionStage>,
    // The runs that need the person, by session and run, each session holding at least one. Only
    // the status read sees them; no refusal does.
    halted_runs: BTreeMap<SessionId, BTreeMap<RunId, DaemonRecoveryHaltedRun>>,
}

impl RecoveryStatusTracker {
    /// A tracker for a start whose pass has yet to list the sessions it must rebuild.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(TrackerState {
                is_pass_running: true,
                is_pass_listing: true,
                has_store_failed: false,
                sessions: BTreeMap::new(),
                directory: Weak::new(),
                rebuilding_sessions: HashMap::new(),
                halted_runs: BTreeMap::new(),
            }),
        }
    }

    /// Notify the live directory when recovery changes a row without appending a session event.
    pub fn refresh_directory_on_damage(&self, directory: &Arc<SessionListFeed>) {
        self.lock().directory = Arc::downgrade(directory);
    }

    /// The damaged history a directory row must show, including its last readable instant.
    pub fn list_damage(&self, session_id: &SessionId) -> Option<SessionListDamage> {
        Some(match self.lock().sessions.get(session_id)? {
            SessionRecovery::Degraded(point) => SessionListDamage::Degraded {
                last_applied_at: point.last_occurred_at.clone(),
            },
            SessionRecovery::Damaged => SessionListDamage::Damaged {},
        })
    }

    /// Marks the pass's sessions listed, each one it must rebuild marked rebuilding: the daemon
    /// then takes writes, but for those sessions'.
    pub(crate) fn mark_pass_listed(&self) {
        self.lock().is_pass_listing = false;
    }

    /// Marks the pass ended; the daemon then reads as its store and its sessions stand.
    pub(crate) fn mark_pass_ended(&self) {
        let mut state = self.lock();
        state.is_pass_listing = false;
        state.is_pass_running = false;
    }

    /// Marks the local store failed: the daemon reads blocked from then on.
    pub fn mark_store_failed(&self) {
        self.lock().has_store_failed = true;
    }

    /// Marks a session the pass must rebuild before it takes a write.
    pub(crate) fn mark_session_rebuilding(&self, session_id: &SessionId) {
        self.lock()
            .rebuilding_sessions
            .insert(*session_id, ListedSessionStage::Rebuilding);
    }

    /// Marks a listed session whose runs the pass settles next: it takes their events and still
    /// refuses the calls that name it. A session the pass no longer lists is left as it stands.
    pub(crate) fn mark_session_settling(&self, session_id: &SessionId) {
        if let Some(stage) = self.lock().rebuilding_sessions.get_mut(session_id) {
            *stage = ListedSessionStage::Settling;
        }
    }

    /// Marks a damaged session the person continues from its last good point: it is no longer
    /// damaged, takes the events its continue writes and refuses the calls that name it until the
    /// continue has settled its runs.
    pub(crate) fn mark_session_continuing(&self, session_id: &SessionId) {
        let mut state = self.lock();
        state.sessions.remove(session_id);
        state
            .rebuilding_sessions
            .insert(*session_id, ListedSessionStage::Continuing);
    }

    /// Marks a session's projections current, so it is no longer rebuilding or damaged; its
    /// halted runs stay, since a halt needs the person whatever the projections.
    pub fn mark_session_healthy(&self, session_id: &SessionId) {
        let mut state = self.lock();
        let was_continuing =
            state.rebuilding_sessions.remove(session_id) == Some(ListedSessionStage::Continuing);
        let was_damaged = state.sessions.remove(session_id).is_some();
        if (was_continuing || was_damaged)
            && let Some(feed) = state.directory.upgrade()
        {
            drop(state);
            feed.refresh([*session_id]);
        }
    }

    /// Marks a session deleted, so it is no longer listed, its halted runs with it.
    pub fn mark_session_deleted(&self, session_id: &SessionId) {
        self.mark_session_healthy(session_id);
        self.lock().halted_runs.remove(session_id);
    }

    /// Marks a run of the session that needs the person: a halt on a diverged resume, which
    /// carries no `failure_category`, or a failed resume, which carries one. A run marked again
    /// takes its newest mark.
    pub(crate) fn mark_run_halted(&self, session_id: &SessionId, run: DaemonRecoveryHaltedRun) {
        self.lock()
            .halted_runs
            .entry(*session_id)
            .or_default()
            .insert(run.run_id, run);
    }

    /// Counts resumed runs still waiting for the person's recovery choice.
    pub(crate) fn halted_count(&self, session_id: &SessionId, resumed: &BTreeSet<RunId>) -> u64 {
        self.lock().halted_runs.get(session_id).map_or(0, |runs| {
            runs.values()
                .filter(|run| run.failure_category.is_none() && resumed.contains(&run.run_id))
                .count() as u64
        })
    }

    /// Marks a run of the session as no longer needing the person; the session leaves the status
    /// read with its last such run, unless its history is damaged.
    pub fn mark_run_settled(&self, session_id: &SessionId, run_id: &RunId) {
        self.lock().forget_halted_run(session_id, run_id);
    }

    /// Follows `followers` so that each run's start, `agent.run.starting`, marks every failed
    /// resume of its session settled; a halt on a diverged resume waits for the person's answer.
    /// Dropping the returned attachment detaches it.
    pub fn follow_run_starts(
        self: &Arc<Self>,
        followers: &Arc<SessionEventFollowers>,
    ) -> FollowerAttachment {
        let tracker = Arc::clone(self);
        // Runs on the writer's pump; the marks change under one short lock.
        followers.follow_all(move |event| {
            if event.envelope.event_type() == SessionEventType::AgentRunStarting {
                tracker.settle_failed_resumes(&event.envelope.session_id());
            }
            Ok(())
        })
    }

    // Marks each run of the session whose resume failed settled.
    fn settle_failed_resumes(&self, session_id: &SessionId) {
        let failed: Vec<RunId> = self
            .lock()
            .halted_runs
            .get(session_id)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter(|run| run.failure_category.is_some())
            .map(|run| run.run_id)
            .collect();
        for run_id in failed {
            self.mark_run_settled(session_id, &run_id);
        }
    }

    /// Marks a session whose history is damaged after `point`, which it opens at read-only.
    pub(crate) fn mark_session_at_last_good_point(
        &self,
        session_id: &SessionId,
        point: LastGoodPoint,
    ) {
        self.mark_session_damaged(session_id, SessionRecovery::Degraded(point));
    }

    /// Marks a session none of whose events can be read.
    pub fn mark_session_unreadable(&self, session_id: &SessionId) {
        self.mark_session_damaged(session_id, SessionRecovery::Damaged);
    }

    /// How far the session's history is damaged, which makes it take no write; `None` when it
    /// takes writes.
    pub fn read_session_write_refusal(
        &self,
        session_id: &SessionId,
    ) -> Option<SessionHistoryDamagedRecovery> {
        self.lock()
            .sessions
            .get(session_id)
            .map(SessionRecovery::history_damage)
    }

    /// Why the session takes no appended event: its history is damaged, or the pass is still
    /// rebuilding it and has yet to settle its runs; `None` when it takes the event.
    pub(crate) fn read_session_append_refusal(
        &self,
        session_id: &SessionId,
    ) -> Option<SessionWriteRefusal> {
        let state = self.lock();
        if state.rebuilding_sessions.get(session_id) == Some(&ListedSessionStage::Rebuilding) {
            return Some(rebuilding(session_id));
        }
        state.history_damaged(session_id)
    }

    /// Why the session takes no call that names it: the pass is still rebuilding it, or its
    /// history is damaged; `None` when it takes them.
    pub(crate) fn read_session_call_refusal(
        &self,
        session_id: &SessionId,
    ) -> Option<SessionWriteRefusal> {
        let state = self.lock();
        if state.rebuilding_sessions.contains_key(session_id) {
            return Some(rebuilding(session_id));
        }
        state.history_damaged(session_id)
    }

    /// The session's last good point while it opens read-only at one, `None` otherwise.
    pub(crate) fn read_last_good_point(&self, session_id: &SessionId) -> Option<LastGoodPoint> {
        match self.lock().sessions.get(session_id)? {
            SessionRecovery::Degraded(point) => Some(point.clone()),
            SessionRecovery::Damaged => None,
        }
    }

    /// The sequence a read of the session stops before while its history is damaged: its first
    /// damaged event, or the start of its log when none can be read; `None` when it reads whole.
    pub fn read_damaged_from_sequence(&self, session_id: &SessionId) -> Option<i64> {
        match self.lock().sessions.get(session_id)? {
            SessionRecovery::Degraded(point) => Some(i64::from(point.damaged_from_sequence)),
            SessionRecovery::Damaged => Some(START_OF_LOG_POSITION),
        }
    }

    /// Why the whole daemon takes no write of a call: its store has failed, its pass has not yet
    /// listed the sessions it must rebuild, or the call names no session while the pass runs,
    /// since it may reach any session; `None` when it takes the write.
    pub fn read_daemon_write_refusal(
        &self,
        names_session: bool,
    ) -> Option<DaemonWriteRefusedRecovery> {
        let state = self.lock();
        if state.has_store_failed {
            Some(DaemonWriteRefusedRecovery::Blocked)
        } else if state.is_pass_listing || (state.is_pass_running && !names_session) {
            Some(DaemonWriteRefusedRecovery::Rebuilding)
        } else {
            None
        }
    }

    /// The `recovery` member of the status read: the overall state and, once each in id order,
    /// every damaged session and every session with a halted run, a session the pass is rebuilding
    /// or settling among them only when it is one of those. A halt on a diverged resume whose run
    /// has ended is forgotten first, through one short read on `reads` unless the store has
    /// failed, and every halt is listed as marked when that read fails.
    pub async fn read(&self, reads: &DatabaseReadPool) -> DaemonRecoveryStatus {
        self.forget_ended_halts(reads).await;
        let state = self.lock();
        let session_ids: BTreeSet<SessionId> = state
            .sessions
            .keys()
            .chain(state.halted_runs.keys())
            .copied()
            .collect();
        DaemonRecoveryStatus {
            overall: state.overall(),
            sessions: session_ids
                .into_iter()
                .map(|session_id| state.describe_session(session_id))
                .collect(),
        }
    }

    // Forgets each halt on a diverged resume whose run has ended since, which no answer reaches,
    // unless its mark has changed since it was read. A failed resume's mark names a run already
    // ended and stays until the session's next run. A store that has failed is not read.
    async fn forget_ended_halts(&self, reads: &DatabaseReadPool) {
        let halts: Vec<(SessionId, DaemonRecoveryHaltedRun)> = {
            let state = self.lock();
            if state.has_store_failed {
                return;
            }
            state
                .halted_runs
                .iter()
                .flat_map(|(session_id, runs)| {
                    runs.values()
                        .filter(|run| run.failure_category.is_none())
                        .map(|run| (*session_id, run.clone()))
                })
                .collect()
        };
        if halts.is_empty() {
            return;
        }
        let ended = reads
            .read(ReadLength::Short, move |reader| {
                let runs = RunStateReader::new(reader);
                let mut ended = Vec::new();
                for (session_id, halt) in halts {
                    if runs
                        .read_run(&halt.run_id)?
                        .is_some_and(|run| run.state.is_terminal())
                    {
                        ended.push((session_id, halt));
                    }
                }
                Ok::<_, HaltCheckError>(ended)
            })
            .await;
        let ended = match ended {
            Ok(ended) => ended,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the status read lists its halted runs unchecked"
                );
                return;
            }
        };
        let mut state = self.lock();
        for (session_id, halt) in ended {
            let is_unchanged = state
                .halted_runs
                .get(&session_id)
                .and_then(|runs| runs.get(&halt.run_id))
                == Some(&halt);
            if is_unchanged {
                state.forget_halted_run(&session_id, &halt.run_id);
            }
        }
    }

    fn mark_session_damaged(&self, session_id: &SessionId, recovery: SessionRecovery) {
        let mut state = self.lock();
        state.rebuilding_sessions.remove(session_id);
        state.sessions.insert(*session_id, recovery);
        if let Some(feed) = state.directory.upgrade() {
            drop(state);
            feed.refresh([*session_id]);
        }
    }

    // A panic while the lock was held leaves the state as whole as each mark leaves it, so a
    // poisoned lock is taken as it stands.
    fn lock(&self) -> MutexGuard<'_, TrackerState> {
        lock(&self.state)
    }
}

impl Default for RecoveryStatusTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HaltedRunRecord for RecoveryStatusTracker {
    fn halt_run(&self, session_id: &SessionId, run: DaemonRecoveryHaltedRun) {
        self.mark_run_halted(session_id, run);
    }
}

impl SessionRecovery {
    fn history_damage(&self) -> SessionHistoryDamagedRecovery {
        match self {
            Self::Degraded(_) => SessionHistoryDamagedRecovery::Degraded,
            Self::Damaged => SessionHistoryDamagedRecovery::Damaged,
        }
    }
}

impl TrackerState {
    // The session leaves the halted runs with its last one.
    fn forget_halted_run(&mut self, session_id: &SessionId, run_id: &RunId) {
        if let Some(runs) = self.halted_runs.get_mut(session_id) {
            runs.remove(run_id);
            if runs.is_empty() {
                self.halted_runs.remove(session_id);
            }
        }
    }

    fn history_damaged(&self, session_id: &SessionId) -> Option<SessionWriteRefusal> {
        let session = self.sessions.get(session_id)?;
        Some(SessionWriteRefusal::HistoryDamaged(
            SessionHistoryDamagedDetails {
                session_id: *session_id,
                recovery: session.history_damage(),
            },
        ))
    }

    fn overall(&self) -> DaemonRecoveryState {
        let own = if self.has_store_failed {
            DaemonRecoveryState::Blocked
        } else if self.is_pass_running {
            DaemonRecoveryState::Rebuilding
        } else {
            DaemonRecoveryState::Healthy
        };
        // A damaged session, open at its last good point or unreadable, reads degraded; a halted
        // run leaves the daemon as it reads.
        let sessions = if self.sessions.is_empty() {
            DaemonRecoveryState::Healthy
        } else {
            DaemonRecoveryState::Degraded
        };
        own.max(sessions)
    }

    // A damaged session keeps its state and carries its halted runs; a session with only halted
    // runs reads blocked, each run carrying its own failure and condition.
    fn describe_session(&self, session_id: SessionId) -> DaemonRecoverySession {
        let halted_runs = self
            .halted_runs
            .get(&session_id)
            .map(|runs| runs.values().cloned().collect());
        let (state, point, failure_category) = match self.sessions.get(&session_id) {
            Some(SessionRecovery::Degraded(point)) => (
                DaemonRecoverySessionState::Degraded,
                Some(point),
                Some(RunFailureCategory::ProjectionFailure),
            ),
            Some(SessionRecovery::Damaged) => (
                DaemonRecoverySessionState::Damaged,
                None,
                Some(RunFailureCategory::ProjectionFailure),
            ),
            None => (DaemonRecoverySessionState::Blocked, None, None),
        };
        DaemonRecoverySession {
            session_id,
            state,
            last_applied_sequence: point.map(|point| point.last_sequence),
            last_applied_at: point.map(|point| point.last_occurred_at.clone()),
            damaged_from_sequence: point.map(|point| point.damaged_from_sequence),
            failure_category,
            recovery_condition: None,
            halted_runs,
        }
    }
}

fn rebuilding(session_id: &SessionId) -> SessionWriteRefusal {
    SessionWriteRefusal::Rebuilding(SessionRebuildingDetails {
        session_id: *session_id,
    })
}

#[cfg(test)]
mod tests;
