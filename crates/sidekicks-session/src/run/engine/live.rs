//! What the engine holds per live run, under one lock never held across an await: the runs no
//! driver has yet, the runs being continued, the provider changes and terminal writes in flight,
//! what a live run's turn carries and the sessions an undo's rollback write holds; and the guards
//! that settle each entry on every exit path.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::run_setup_gates::RunTerminalContext;
use tokio::sync::{Notify, SetOnce, SetOnceError};

use crate::run::engine::turns::StepCount;
use crate::run::engine::usage_tallies::RunUsageTallySlot;
use crate::run::restart::outranking_limit;

/// A run no driver has yet, from `starting` until the driver has it or the run ends. It is
/// claimable while its setup gates run and after a start that left it live without a driver, and
/// settling from the gates' end until its start settles, when an interrupt waits for `settled`. The
/// flags are atomics because the start and every call routed around it share the entry, which
/// stays theirs after it leaves the map.
pub(super) struct StartingRun {
    /// Set from the entry's insert until the gates end, and again once a start leaves the run
    /// live without a driver.
    pub(super) is_claimable: AtomicBool,
    /// Whether an interrupt claimed the run.
    pub(super) is_interrupted: AtomicBool,
    /// Set by the run's end while the entry is in the map.
    pub(super) has_ended: AtomicBool,
    /// Whether the driver has the run, once the start has settled and its `running` write landed.
    pub(super) settled: SetOnce<bool>,
}

impl StartingRun {
    /// Whether an interrupt may claim the run at once.
    pub(super) fn is_claimable(&self) -> bool {
        self.is_claimable.load(Ordering::Acquire)
    }

    /// Whether the run ended while no driver had it.
    pub(super) fn has_ended(&self) -> bool {
        self.has_ended.load(Ordering::Acquire)
    }
}

/// A run being continued, an interrupted run on its next turn or a paused run by its resume, until
/// its `running` write landed or its continue failed.
pub(super) struct ContinuingRun {
    /// Whether its next turn has started: once the driver started it or took the resume, or at
    /// once when the provider started it.
    pub(super) is_turn_started: AtomicBool,
    /// Set once the continue has settled.
    pub(super) settled: SetOnce<()>,
}

/// An undo's rollback write on a session, in progress from the provider's confirmed cut until the
/// write lands or fails.
pub(super) struct UndoWrite {
    /// Set once the write has ended, on every path.
    pub(super) ended: SetOnce<()>,
}

/// A provider's change of a run that passed its check for a continue, in flight until its write
/// lands or is refused.
pub(super) struct ProviderChange {
    /// Set once the change's write has landed or been refused.
    pub(super) landed: SetOnce<()>,
}

/// One terminal write of a run, in flight until it lands or is refused, linked to the one before it
/// that was still in flight when it began, so a waiter reads every end written before it.
pub(super) struct EndingWrite {
    /// The write before it still in flight when it began.
    pub(super) previous: Option<Arc<EndingWrite>>,
    /// Set once the write has landed or been refused.
    pub(super) landed: SetOnce<()>,
}

/// One entry in a turn's list of cuts: the limit that cut it and the stop's own identity, which no
/// other stop shares. The turn is the list's key; the hand carries the same cut as the turn with
/// that identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LimitCut {
    /// The limit that cut the turn.
    pub(super) limit: RunLimit,
    /// The stop that made the cut, from [`LiveRuns::next_stop_id`].
    pub(super) stop_id: u64,
}

/// Every map is bounded by the live runs, and the undo writes by the undos in flight: an entry
/// leaves when its run, its start, its continue, its write, its turn or its last waiter ends, on
/// every exit path. A turn's cuts are bounded by the stops in flight or landed with a row, each
/// leaving when its stop withdraws it or its turn's end is written, so they can outlive their run's
/// end until then; a provider process's exit and a restart's settle end every open turn of the run.
#[derive(Default)]
pub(super) struct LiveRuns {
    /// The runs no driver has yet.
    pub(super) starting: HashMap<RunId, Arc<StartingRun>>,
    /// The starts in flight of each run, from just before its `starting` write until its driver
    /// has it or the start returns: a run its start is opening holds no binding yet.
    pub(super) starts_in_flight: HashMap<RunId, usize>,
    /// The runs being continued: an interrupted run on its next turn, or a paused run by its
    /// resume.
    pub(super) continuing: HashMap<RunId, Arc<ContinuingRun>>,
    /// Each run's provider changes past their check for a continue and not yet written, which a
    /// resume waits out before it holds the run.
    pub(super) provider_changes: HashMap<RunId, Vec<Arc<ProviderChange>>>,
    /// The newest terminal write in flight of each run.
    pub(super) ending: HashMap<RunId, Arc<EndingWrite>>,
    /// The requested speed and driver until the provider declares a speed or the run ends.
    pub(super) carried_output_speeds: HashMap<
        RunId,
        (
            ProviderToken,
            &'static sidekicks_provider::driver::ProviderDescriptor,
        ),
    >,
    /// The open turn's steps, counted against its step bound.
    pub(super) step_counts: HashMap<RunId, StepCount>,
    /// Usage-counted agent turns, independent of the session's tool-step counter.
    pub(super) agent_rounds: HashMap<RunId, sidekicks_provider::port::run_host::AgentRounds>,
    /// Every cut of each turn, by run and turn number, one per stop that cut it, from before its
    /// reached event is written until that turn's end is written, or until its stop withdraws it
    /// for want of a pending row naming the turn; a turn's list is never empty.
    pub(super) cut_turns: HashMap<(RunId, SafeInt<1>), Vec<LimitCut>>,
    /// Each run's limits whose interrupt is owed and not yet handed to the interventions service:
    /// one whose reached event is being written or landed, or one whose hand failed after the
    /// service answered with its row pending, so a stop retried at that limit sends the interrupt
    /// alone; one leaves when its interrupt is handed, its write is refused or its run ends. The
    /// step limit's outlives the turn that reached it, so a later step or turn end of the run
    /// hands its interrupt again, and every one is handed again once the provider runs again:
    /// with the move back to `running` out of a wait or `pausing`, or once it took a resume.
    pub(super) reached_limits: HashSet<(RunId, RunLimit)>,
    /// Each run whose token limit left `reached_limits` once its interrupt was handed, or once its
    /// helper's stop was asked of the driver, until the run ends, so its provider's next tool call
    /// is still denied with the limit.
    pub(super) token_limit_handed_runs: HashSet<RunId>,
    /// Each run whose step limit's interrupt is being handed to the interventions service, so
    /// one goes at a time.
    pub(super) step_interrupts_in_flight: HashSet<RunId>,
    /// The wake of each run someone waits on to read `running` again, while anyone waits.
    pub(super) running_waits: HashMap<RunId, Arc<Notify>>,
    /// Each live run's usage tally, from its first usage report until it ends.
    pub(super) usage_tallies: HashMap<RunId, RunUsageTallySlot>,
    /// Each live helper's own run by the binding its readings come on and its provider's id, from
    /// its first usage report until the run ends.
    pub(super) helper_runs: HashMap<(RuntimeBindingId, SubagentId), RunId>,
    /// Each session's undo rollback writes in progress, oldest first, each until it ends.
    pub(super) undo_writes: HashMap<SessionId, Vec<Arc<UndoWrite>>>,
    /// Each stop whose cut a limit row names since that row's write was queued, so the stop keeps
    /// its cut even where the daemon's stop cuts it before its hand answers; one leaves when its
    /// row's write fails, when its stop keeps its cut or when the cut leaves its turn's list, so
    /// the marks are bounded by the cuts.
    pub(super) rowed_cuts: HashSet<u64>,
    /// The identity the next limit stop's cut takes.
    pub(super) next_stop_id: AtomicU64,
    /// Each run ended under its caller's hold of its session's appends, whose terminal hooks wait
    /// until that caller lets the hold go through `RunEngine::release_session_hold`, by session.
    pub(super) held_ends: HashMap<SessionId, Vec<RunTerminalContext>>,
}

impl LiveRuns {
    /// Removes `own` from `map` only while it is still the entry for `run_id`: a start, continue
    /// or write that settled leaves its own entry only, so a newer one for the same run is never
    /// removed by an older one.
    pub(super) fn remove_own<Entry>(
        map: &mut HashMap<RunId, Arc<Entry>>,
        run_id: &RunId,
        own: &Arc<Entry>,
    ) {
        if map
            .get(run_id)
            .is_some_and(|current| Arc::ptr_eq(current, own))
        {
            map.remove(run_id);
        }
    }

    /// Registers `run_id` as being continued, its next turn started already as `is_turn_started`
    /// says, and answers its entry; `None`, nothing changed, while another continue or a resume
    /// holds the run.
    pub(super) fn insert_continuing(
        &mut self,
        run_id: RunId,
        is_turn_started: bool,
    ) -> Option<Arc<ContinuingRun>> {
        if self.continuing.contains_key(&run_id) {
            return None;
        }
        let entry = Arc::new(ContinuingRun {
            is_turn_started: AtomicBool::new(is_turn_started),
            settled: SetOnce::new(),
        });
        self.continuing.insert(run_id, Arc::clone(&entry));
        Some(entry)
    }

    /// Marks a provider's change of `run_id` in flight, past its check for a continue, and answers
    /// the mark its guard settles.
    pub(super) fn mark_provider_change(&mut self, run_id: RunId) -> Arc<ProviderChange> {
        let mark = Arc::new(ProviderChange {
            landed: SetOnce::new(),
        });
        self.provider_changes
            .entry(run_id)
            .or_default()
            .push(Arc::clone(&mark));
        mark
    }

    /// A new stop's cut at `limit`, with an identity no other stop's cut has.
    pub(super) fn new_cut(&self, limit: RunLimit) -> LimitCut {
        LimitCut {
            limit,
            stop_id: self.next_stop_id.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Withdraws the cut the stop `stop_id` made of the turn `key` names, wherever it sits among
    /// that turn's cuts, with its row's mark, and forgets the turn once it holds none.
    pub(super) fn withdraw_cut(&mut self, key: (RunId, SafeInt<1>), stop_id: u64) {
        self.rowed_cuts.remove(&stop_id);
        if let Some(cuts) = self.cut_turns.get_mut(&key) {
            cuts.retain(|cut| cut.stop_id != stop_id);
            if cuts.is_empty() {
                self.cut_turns.remove(&key);
            }
        }
    }

    /// The limit the turn `key` names ends with: the highest-ranked of its cuts, or `None` when
    /// no stop holds a cut of it.
    pub(super) fn current_limit(&self, key: &(RunId, SafeInt<1>)) -> Option<RunLimit> {
        self.cut_turns
            .get(key)?
            .iter()
            .map(|cut| cut.limit)
            .reduce(outranking_limit)
    }

    /// Marks a run that ended while no driver has it: an entry still settling learns it ended; a
    /// claimable one has nothing left to claim.
    pub(super) fn mark_starting_run_ended(&mut self, run_id: &RunId) {
        if let Some(starting) = self.starting.get(run_id) {
            starting.has_ended.store(true, Ordering::Release);
            if starting.is_claimable() {
                self.starting.remove(run_id);
            }
        }
    }
}

/// Holds a run's step limit interrupt in flight until its hand settles on any exit path, the
/// daemon's own shutdown of the stop's task included.
pub(super) struct StepInterruptGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The run being stopped.
    pub(super) run_id: RunId,
}

impl Drop for StepInterruptGuard<'_> {
    fn drop(&mut self) {
        lock(self.live)
            .step_interrupts_in_flight
            .remove(&self.run_id);
    }
}

/// Holds a limit stop's cut of a turn until the stop keeps it for the row that names it, and
/// withdraws it on every other exit path, the daemon's own shutdown of the stop's task included.
pub(super) struct CutGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The turn the stop cut, by run and turn number, while the guard still holds its cut; `None`
    /// where the stop cut no turn.
    pub(super) key: Option<(RunId, SafeInt<1>)>,
    /// The stop that made the cut.
    pub(super) stop_id: u64,
}

impl CutGuard<'_> {
    /// Keeps the cut past the stop, since a pending row names it.
    pub(super) fn keep(mut self) {
        if self.key.take().is_some() {
            lock(self.live).rowed_cuts.remove(&self.stop_id);
        }
    }

    /// Withdraws the cut now, where the stop goes on naming no turn. Never called while the live
    /// runs are locked.
    pub(super) fn withdraw(&mut self) {
        if self.key.is_some() {
            self.withdraw_locked(&mut lock(self.live));
        }
    }

    /// Withdraws the cut now from `live`, the live runs the caller holds locked, whether or not a
    /// row names it.
    pub(super) fn withdraw_locked(&mut self, live: &mut LiveRuns) {
        if let Some(key) = self.key.take() {
            live.withdraw_cut(key, self.stop_id);
        }
    }
}

// A stop dropped before it decided, its task cut by the daemon's stop among them, keeps a cut a
// queued or written row names and withdraws any other.
impl Drop for CutGuard<'_> {
    fn drop(&mut self) {
        if self.key.is_none() {
            return;
        }
        let mut live = lock(self.live);
        if live.rowed_cuts.remove(&self.stop_id) {
            self.key = None;
        } else {
            self.withdraw_locked(&mut live);
        }
    }
}

/// Settles a start's entry on every exit path of the start, its future dropped included: the entry
/// leaves once the driver has the run or the run ended, and stays claimable otherwise.
pub(super) struct StartingGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The run being started.
    pub(super) run_id: RunId,
    /// The start's entry.
    pub(super) entry: Arc<StartingRun>,
    /// Whether the driver has the run.
    pub(super) has_driver_run: bool,
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        {
            let mut live = lock(self.live);
            if self.has_driver_run || self.entry.has_ended() {
                LiveRuns::remove_own(&mut live.starting, &self.run_id, &self.entry);
            } else {
                // A run left live without a driver stays for an interrupt to claim, until its end.
                self.entry.is_claimable.store(true, Ordering::Release);
            }
        }
        settle(&self.entry.settled, self.has_driver_run);
    }
}

/// Holds a run's start in flight from just before its `starting` write until the start lets it go
/// or returns, its future dropped included.
pub(super) struct StartInFlightGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The run being started.
    pub(super) run_id: RunId,
}

impl<'engine> StartInFlightGuard<'engine> {
    /// Marks `run_id`'s start in flight in `live` until the guard drops.
    pub(super) fn new(live: &'engine Mutex<LiveRuns>, run_id: RunId) -> Self {
        *lock(live).starts_in_flight.entry(run_id).or_default() += 1;
        Self { live, run_id }
    }
}

impl Drop for StartInFlightGuard<'_> {
    fn drop(&mut self) {
        let mut live = lock(self.live);
        if let Some(count) = live.starts_in_flight.get_mut(&self.run_id) {
            *count -= 1;
            if *count == 0 {
                live.starts_in_flight.remove(&self.run_id);
            }
        }
    }
}

/// Settles a provider change's mark on every exit path of the change, its future dropped included.
pub(super) struct ProviderChangeGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The run the change moves.
    pub(super) run_id: RunId,
    /// The change's mark.
    pub(super) mark: Arc<ProviderChange>,
}

impl Drop for ProviderChangeGuard<'_> {
    fn drop(&mut self) {
        {
            let mut live = lock(self.live);
            if let Some(marks) = live.provider_changes.get_mut(&self.run_id) {
                marks.retain(|mark| !Arc::ptr_eq(mark, &self.mark));
                if marks.is_empty() {
                    live.provider_changes.remove(&self.run_id);
                }
            }
        }
        settle(&self.mark.landed, ());
    }
}

/// Settles a continue's entry on every exit path of the continue.
pub(super) struct ContinuingGuard<'engine> {
    /// The engine's live runs.
    pub(super) live: &'engine Mutex<LiveRuns>,
    /// The run being continued.
    pub(super) run_id: RunId,
    /// The continue's entry.
    pub(super) entry: Arc<ContinuingRun>,
}

impl Drop for ContinuingGuard<'_> {
    fn drop(&mut self) {
        LiveRuns::remove_own(&mut lock(self.live).continuing, &self.run_id, &self.entry);
        settle(&self.entry.settled, ());
    }
}

/// Sets an entry's settlement from its guard. Each entry has one guard and a guard drops once, so
/// the settlement is empty here; were it set, the first settlement would stand and `value` is
/// dropped.
pub(super) fn settle<Value>(settlement: &SetOnce<Value>, value: Value) {
    if let Err(SetOnceError(later)) = settlement.set(value) {
        drop(later);
    }
}
