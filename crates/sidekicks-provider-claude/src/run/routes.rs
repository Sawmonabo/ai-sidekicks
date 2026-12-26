//! Which Claude session each dispatched run is bound to, and the runtime binding its deliveries are
//! attributed on. A session's turn has one holder at a time, a run or a command Claude Code runs as
//! a turn of its own, so no second turn starts while one is in flight; a command holds it by the
//! uuid it was written under until the `result` naming that uuid, its drop, a write of it that
//! never left or the process's end, so a turn Claude Code runs meanwhile does not free it: the run
//! leading such a turn holds the session's turn over the command, which holds it again once that
//! run lets go. A turn Claude Code starts by itself is held for it from its first frame until its
//! run holds it or fails to open, so no turn of the daemon's takes it while that run opens; a
//! command keeps its hold under it as under a run. A run's binding outlives its turn's hold, since
//! a paused run takes its next turn on the same binding, and goes when the run ends; a run whose
//! turn ended with a message Claude Code has yet to take carries its hold through that turn's
//! settlement, into the turn Claude Code starts with it. A helper Claude Code started is a child
//! run, routed by the provider's own agent id, which its frames and hook callbacks carry. A run
//! apart from the session's process, such as a review of the staged changes, holds no turn there
//! and is routed only to how it is stopped. A queued run that the session's own `/compact` runs
//! first for is routed to its session while the compaction's call runs, so its steers follow the
//! command. Each change of a session's turn holder is kept with its wall-clock time, so a request
//! the export reports later is joined to the run that held the turn when it began.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

mod children;
pub(crate) mod continuation;
mod interrupt;

/// How many changes of one session's turn holder the routes keep for the export's time join; past
/// it the oldest goes, and a request that began before every kept change counts on no run.
const TURN_HOLDINGS_KEPT: usize = 256;

/// Where a helper's child run lives: its session, the agent id its frames and hook callbacks
/// carry, the run it was started beneath, the binding the lead's process is attributed on, whether
/// the daemon refused the run, and whether the helper's reported effort is recorded on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeChildRunRoute {
    /// The role that supplies the helper's saved hooks.
    pub(crate) role: Option<String>,
    /// The saved helper's model rounds per turn.
    pub(crate) turn_cap: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
    /// The open turn when this helper has a cap.
    pub(crate) turn_number: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The helper's agent id, as Claude Code gave it.
    pub(crate) agent_id: SubagentId,
    /// The run it was started beneath: its launching helper's, else the lead's.
    pub(crate) parent_run_id: RunId,
    /// The binding the lead's process is attributed on.
    pub(crate) binding_id: RuntimeBindingId,
    /// Whether the daemon refused the run, which ended at its setup and only absorbs the helper's
    /// frames, so no helper it launches is started beneath it.
    pub(crate) is_refused: bool,
    /// Whether the effort the helper's own hook reported is recorded on the run, done once.
    pub(crate) is_effort_reported: bool,
    /// This invocation's background event, retained for outstanding move requests.
    pub(crate) backgrounded: Arc<OnceLock<()>>,
}

/// A run and the runtime binding its deliveries are attributed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeBoundRun {
    /// The run.
    pub(crate) run_id: RunId,
    /// Its binding.
    pub(crate) binding_id: RuntimeBindingId,
}

/// Where a run is routed: a lead run on its session's process, a helper's child run, or a run
/// apart from the process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeRunRoute {
    /// A lead run, bound until it ends, whether or not it holds the turn now.
    Lead {
        /// Its session.
        session_id: SessionId,
        /// Its binding.
        binding_id: RuntimeBindingId,
    },
    /// A helper's child run.
    Child(ClaudeChildRunRoute),
    /// A run apart from its session's process.
    Apart,
}

/// The session's turn is held by another run, or by a command, which refuses a turn the daemon
/// opens and another command's hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TurnHeld;

/// Why a run could not take its session's turn again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldAgainRefusal {
    /// The routes hold no binding for the run.
    NoBinding,
    /// Another run holds the turn, or a command does and the daemon opens the turn.
    TurnHeld,
}

/// Stops a run apart from its session's process; `is_end_written` is `true` when the daemon writes
/// the run's end itself, so the run must not end it again.
pub(crate) type ClaudeApartRunStop = Box<dyn FnOnce(bool) + Send>;

/// Who opened the turn a run holds: the daemon, with a message it writes or a turn it continues,
/// or Claude Code by itself, with no input the daemon wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeTurnOpener {
    /// The daemon's message or continuation.
    Daemon,
    /// Claude Code by itself, as for a background task's notification.
    ClaudeCode,
}

/// What holds a session's turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnHolder {
    /// A run, which keeps the turn through its settlement when it carries it over; a run leading a
    /// turn Claude Code started by itself while a command held the turn keeps that command, which
    /// holds the turn again when the run lets it go, and keeps it too once the daemon writes into
    /// that turn and makes it the daemon's.
    Run {
        run_id: RunId,
        is_carried: bool,
        opener: ClaudeTurnOpener,
        waiting_command: Option<Uuid>,
    },
    /// A command Claude Code runs as a turn of its own, by the uuid it was written under: held
    /// until the `result` naming that uuid, its drop before its turn, a write of it that never
    /// left or the process's end, and kept through a cut of the conversation in place.
    Command { command_uuid: Uuid },
    /// A turn Claude Code started by itself whose run is opening: held from its first frame until
    /// that run holds it or fails to open, keeping a command waiting for its own turn.
    ClaudeCodeOpening { waiting_command: Option<Uuid> },
}

/// A session's turn: its holder, and how many times its holder changed or a run's end was written
/// on it, so a waiter wakes on any of those since its mark, even when a new hold follows a release
/// at once.
#[derive(Debug, Default)]
struct TurnState {
    holder: Option<TurnHolder>,
    changes: u64,
    // A completed delivery can wake waiters without changing the holder.
    holder_generation: u64,
    // A lead result may leave its holder and pending input receipt intact.
    // Only controls for the turn that ended expire in that case.
    ends_in_place: u64,
    opening: Option<Arc<continuation::ClaudeContinuationOpening>>,
}

// One change of who holds a session's turn: the run that took it with its binding, or none, from
// the Unix millisecond it changed by the wall clock.
struct TurnHolding {
    from_ms: u64,
    run: Option<ClaudeBoundRun>,
}

#[derive(Default)]
struct RouteTables {
    turns: HashMap<SessionId, watch::Sender<TurnState>>,
    turn_holdings: HashMap<SessionId, VecDeque<TurnHolding>>,
    bindings: HashMap<RunId, (SessionId, RuntimeBindingId)>,
    children: HashMap<RunId, ClaudeChildRunRoute>,
    apart_stops: HashMap<RunId, ClaudeApartRunStop>,
    // Each queued run a session's own `/compact` runs first for, with whether the command is
    // written yet; the signal closes as the compaction's call ends.
    compaction_runs: HashMap<RunId, (SessionId, watch::Receiver<bool>)>,
}

/// The route of a queued run that a session's own `/compact` runs first for, kept until it is
/// dropped as the compaction's call ends.
#[must_use = "the run is routed behind the compaction only while this stands"]
pub(crate) struct ClaudeCompactionRun<'routes> {
    routes: &'routes ClaudeRunRoutes,
    run_id: RunId,
    written: watch::Sender<bool>,
}

/// The run-to-session routes of the Claude driver's sessions. Its lock is never held across an
/// await.
#[derive(Default)]
pub(crate) struct ClaudeRunRoutes {
    tables: Mutex<RouteTables>,
    /// Each process's live foreground waits, including calls whose route is opening.
    pub(crate) routing_bands:
        Mutex<HashMap<SessionId, Arc<Mutex<crate::session::state::ClaudeSessionRoutingBand>>>>,
    // Woken each time a helper's child run is bound.
    child_bound: Notify,
}

impl RouteTables {
    // Changes the session's turn where `change` says it did, counting the change, and answers what
    // `change` answers; a session whose turn is not kept answers as a free turn would, and its turn
    // is kept only once something changes it or a wait follows it, so a session gets no entry from
    // a change that does nothing.
    fn change_turn<T>(
        &mut self,
        session_id: SessionId,
        change: impl FnOnce(&mut TurnState) -> (bool, T),
    ) -> T {
        let outcome = match self.turns.entry(session_id) {
            Entry::Occupied(turn) => {
                let mut answer = None;
                turn.get().send_if_modified(|state| {
                    let (is_changed, outcome) = change(state);
                    answer = Some(outcome);
                    if is_changed {
                        state.changes += 1;
                        state.holder_generation += 1;
                        state.opening = None;
                    }
                    is_changed
                });
                answer.expect("send_if_modified calls its closure once")
            }
            Entry::Vacant(turn) => {
                let mut state = TurnState::default();
                let (is_changed, outcome) = change(&mut state);
                if is_changed {
                    state.changes += 1;
                    state.holder_generation += 1;
                    turn.insert(watch::Sender::new(state));
                }
                outcome
            }
        };
        self.note_holder(session_id);
        outcome
    }

    // Keeps the session's turn holder from now where it is another run than the last kept one, or
    // none after one; a holder whose binding is not bound yet reads as none until it is.
    fn note_holder(&mut self, session_id: SessionId) {
        let holder = self
            .turns
            .get(&session_id)
            .and_then(|turn| turn.borrow().holder);
        let run = match holder {
            Some(TurnHolder::Run { run_id, .. }) => {
                self.bindings
                    .get(&run_id)
                    .map(|(_, binding_id)| ClaudeBoundRun {
                        run_id,
                        binding_id: binding_id.clone(),
                    })
            }
            Some(TurnHolder::Command { .. } | TurnHolder::ClaudeCodeOpening { .. }) | None => None,
        };
        if run.is_none() && !self.turn_holdings.contains_key(&session_id) {
            return;
        }
        let holdings = self.turn_holdings.entry(session_id).or_default();
        if holdings.back().is_some_and(|last| last.run == run) {
            return;
        }
        if holdings.len() >= TURN_HOLDINGS_KEPT {
            holdings.pop_front();
        }
        holdings.push_back(TurnHolding {
            from_ms: read_unix_time_ms(),
            run,
        });
    }

    // Releases the session's turn where `run_id` holds it, to the command it holds the turn over.
    fn release_run(&mut self, session_id: SessionId, run_id: RunId) {
        self.change_turn(session_id, |state| match state.holder {
            Some(TurnHolder::Run {
                run_id: held,
                waiting_command,
                ..
            }) if held == run_id => {
                state.holder = holder_after_run(waiting_command);
                (true, ())
            }
            Some(
                TurnHolder::Run { .. }
                | TurnHolder::Command { .. }
                | TurnHolder::ClaudeCodeOpening { .. },
            )
            | None => (false, ()),
        });
    }
}

impl ClaudeRunRoutes {
    /// How many times the session's turn has changed hands or seen a run's end written, the mark
    /// [`Self::when_turn_changed_after`] waits past; 0 for a session whose turn is not kept.
    pub(crate) fn turn_mark(&self, session_id: SessionId) -> u64 {
        let turns = &self.lock().turns;
        turns
            .get(&session_id)
            .map_or(0, |turn| turn.borrow().changes)
    }

    /// The session's turn mark, its turn kept from now, free, where nothing kept it yet, so a wait
    /// past the mark answers at the session's first change rather than at once.
    pub(crate) fn follow_turn_mark(&self, session_id: SessionId) -> u64 {
        let turns = &mut self.lock().turns;
        turns.entry(session_id).or_default().borrow().changes
    }

    /// Answers `true` once the session's turn has changed hands or seen a run's end written since
    /// `mark` was taken, at once when it already has, when the session's turn is not kept, or once
    /// it is closed with its session; `false` when `deadline` passes first. A turn held for the
    /// run of a turn Claude Code started by itself counts only once that run holds it or the hold
    /// goes. A release followed at once by a new hold still answers `true`, so the caller's next
    /// try may be refused again.
    pub(crate) async fn when_turn_changed_after(
        &self,
        session_id: SessionId,
        mark: u64,
        deadline: Duration,
    ) -> bool {
        let Some(mut receiver) = self
            .lock()
            .turns
            .get(&session_id)
            .map(watch::Sender::subscribe)
        else {
            return true;
        };
        // Any count but the mark is a change: one past it, or a turn forgotten with its session
        // and begun again from 0. Claude Code's own turn still opening its run has settled in
        // neither hand, so a caller trying again then would only be refused.
        let changed = receiver.wait_for(|state| {
            state.changes != mark
                && !matches!(state.holder, Some(TurnHolder::ClaudeCodeOpening { .. }))
        });
        match tokio::time::timeout(deadline, changed).await {
            // A closed turn is a session gone, which holds nothing.
            Ok(Ok(_) | Err(_)) => true,
            Err(_elapsed) => false,
        }
    }

    /// Counts a turn freed though its holder does not change: a run's end written, or the end of
    /// the session's own `/compact` at its turn's settlement. An unkept turn has no waiter to wake.
    pub(crate) fn note_turn_freed(&self, session_id: SessionId) {
        if let Some(turn) = self.lock().turns.get(&session_id) {
            turn.send_modify(|state| state.changes += 1);
        }
    }

    /// Whether a run, command or Claude Code's own opening holds the session's turn.
    pub(crate) fn is_turn_held(&self, session_id: SessionId) -> bool {
        self.with_idle_turn(session_id, || ()).is_none()
    }

    /// Reserve a transition before a new turn can start. Do not reenter routes from `take`.
    pub(crate) fn with_idle_turn<T>(&self, id: SessionId, take: impl FnOnce() -> T) -> Option<T> {
        let routes = self.lock();
        routes
            .turns
            .get(&id)
            .is_none_or(|turn| turn.borrow().holder.is_none())
            .then(take)
    }

    /// Whether a run holds the session's turn, over a command or not.
    pub(crate) fn is_turn_held_by_run(&self, session_id: SessionId) -> bool {
        self.lock()
            .turns
            .get(&session_id)
            .is_some_and(|turn| matches!(turn.borrow().holder, Some(TurnHolder::Run { .. })))
    }

    /// Whether a turn Claude Code started by itself holds the session's turn while its run opens.
    pub(crate) fn is_turn_opening(&self, session_id: SessionId) -> bool {
        self.lock().turns.get(&session_id).is_some_and(|turn| {
            matches!(
                turn.borrow().holder,
                Some(TurnHolder::ClaudeCodeOpening { .. })
            )
        })
    }

    /// Whether a command holds the session's turn or waits under the run, or the opening of the
    /// run, holding it: written, and its own `result`, its drop or the process's end not yet read.
    pub(crate) fn is_turn_held_for_command(&self, session_id: SessionId) -> bool {
        self.lock().turns.get(&session_id).is_some_and(|turn| {
            matches!(
                turn.borrow().holder,
                Some(
                    TurnHolder::Command { .. }
                        | TurnHolder::Run {
                            waiting_command: Some(_),
                            ..
                        }
                        | TurnHolder::ClaudeCodeOpening {
                            waiting_command: Some(_)
                        }
                )
            )
        })
    }

    /// Whether a run whose turn the daemon opened holds the session's turn, rather than a run
    /// Claude Code started by itself or a command, whose own turn the stream knows by the command's
    /// own frames.
    pub(crate) fn is_turn_held_by_daemon(&self, session_id: SessionId) -> bool {
        self.lock().turns.get(&session_id).is_some_and(|turn| {
            matches!(
                turn.borrow().holder,
                Some(TurnHolder::Run {
                    opener: ClaudeTurnOpener::Daemon,
                    ..
                })
            )
        })
    }

    /// Binds a run to the session its opening frame goes to and the binding its deliveries are
    /// attributed on, and gives it the session's turn, opened by `opener`; a run that holds the
    /// turn already takes the new binding and keeps the turn, made the daemon's where the daemon
    /// opens it now. A turn Claude Code opened takes the turn over a command, which holds it again
    /// when the run lets go, and which the run keeps once the daemon opens the turn it holds; it
    /// takes the turn held for its own opening too, with the command waiting under that. Fails
    /// with [`TurnHeld`] when another run holds the turn, or a command alone or Claude Code's own
    /// opening and the daemon opens it.
    pub(crate) fn hold_turn(
        &self,
        run_id: RunId,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        opener: ClaudeTurnOpener,
    ) -> Result<(), TurnHeld> {
        self.lock()
            .bind_turn(run_id, session_id, binding_id, opener)
    }

    /// Gives a run the session's turn again on the binding it already holds, as a paused run's
    /// next turn does, opened by `opener`, over a command as [`Self::hold_turn`] takes it. Fails
    /// with [`HoldAgainRefusal::NoBinding`] for a run the routes hold no binding for, and
    /// [`HoldAgainRefusal::TurnHeld`] when another run holds it, or a command alone or Claude
    /// Code's own opening and the daemon opens it.
    pub(crate) fn hold_turn_again(
        &self,
        run_id: RunId,
        opener: ClaudeTurnOpener,
    ) -> Result<(), HoldAgainRefusal> {
        let mut tables = self.lock();
        let Some(&(session_id, _)) = tables.bindings.get(&run_id) else {
            return Err(HoldAgainRefusal::NoBinding);
        };
        tables.change_turn(session_id, |state| {
            take_turn(state, run_id, opener)
                .map_or((false, Err(HoldAgainRefusal::TurnHeld)), |is_changed| {
                    (is_changed, Ok(()))
                })
        })
    }

    /// Holds the session's turn for a command Claude Code runs as a turn of its own, written under
    /// `command_uuid`, until the `result` naming that uuid, its drop before its turn, a write of it
    /// that never left or the process's end; a cut of the conversation in place keeps it. Fails
    /// with [`TurnHeld`] when a run, another command or Claude Code's own opening holds it.
    pub(crate) fn hold_turn_for_command(
        &self,
        session_id: SessionId,
        command_uuid: Uuid,
    ) -> Result<(), TurnHeld> {
        self.lock()
            .change_turn(session_id, |state| match state.holder {
                None => {
                    state.holder = Some(TurnHolder::Command { command_uuid });
                    (true, Ok(()))
                }
                Some(
                    TurnHolder::Run { .. }
                    | TurnHolder::Command { .. }
                    | TurnHolder::ClaudeCodeOpening { .. },
                ) => (false, Err(TurnHeld)),
            })
    }

    /// Holds the session's turn for a turn Claude Code started by itself while its run opens, from
    /// that turn's first frame until the run takes it through [`Self::hold_turn`] or
    /// [`Self::release_opening_hold`] lets it go; a command holding the turn waits under it. Fails
    /// with [`TurnHeld`] when a run or another opening holds it.
    pub(crate) fn hold_turn_for_opening(&self, session_id: SessionId) -> Result<(), TurnHeld> {
        self.lock().change_turn(session_id, |state| {
            let waiting_command = match state.holder {
                None => None,
                Some(TurnHolder::Command { command_uuid }) => Some(command_uuid),
                Some(TurnHolder::Run { .. } | TurnHolder::ClaudeCodeOpening { .. }) => {
                    return (false, Err(TurnHeld));
                }
            };
            state.holder = Some(TurnHolder::ClaudeCodeOpening { waiting_command });
            (true, Ok(()))
        })
    }

    /// Lets go the turn held for Claude Code's own turn whose run failed to open, to the command
    /// waiting under it; any other holder keeps the turn.
    pub(crate) fn release_opening_hold(&self, session_id: SessionId) {
        self.lock()
            .change_turn(session_id, |state| match state.holder {
                Some(TurnHolder::ClaudeCodeOpening { waiting_command }) => {
                    state.holder = holder_after_run(waiting_command);
                    (true, ())
                }
                Some(TurnHolder::Run { .. } | TurnHolder::Command { .. }) | None => (false, ()),
            });
    }

    /// Releases the hold of the command written under `command_uuid` that no `result` will end:
    /// its text never reached Claude Code, Claude Code dropped it, or its turn ended unnamed. A
    /// run, or the opening of one, holding the turn over it keeps the turn without it; any other
    /// holder keeps the turn.
    pub(crate) fn release_command_turn(&self, session_id: SessionId, command_uuid: Uuid) {
        self.lock()
            .change_turn(session_id, |state| match &mut state.holder {
                Some(TurnHolder::Command { command_uuid: held }) if *held == command_uuid => {
                    state.holder = None;
                    (true, ())
                }
                Some(
                    TurnHolder::Run {
                        waiting_command, ..
                    }
                    | TurnHolder::ClaudeCodeOpening { waiting_command },
                ) if *waiting_command == Some(command_uuid) => {
                    *waiting_command = None;
                    (false, ())
                }
                Some(
                    TurnHolder::Run { .. }
                    | TurnHolder::Command { .. }
                    | TurnHolder::ClaudeCodeOpening { .. },
                )
                | None => (false, ()),
            });
    }

    /// Keeps a run holding its session's turn through the turn's settlement, into the next turn;
    /// a run that holds no turn is left as it is.
    pub(crate) fn carry_turn_over(&self, run_id: RunId) {
        let mut tables = self.lock();
        let Some(&(session_id, _)) = tables.bindings.get(&run_id) else {
            return;
        };
        tables.change_turn(session_id, |state| match &mut state.holder {
            Some(TurnHolder::Run {
                run_id: held,
                is_carried,
                ..
            }) if *held == run_id => {
                *is_carried = true;
                (false, ())
            }
            Some(
                TurnHolder::Run { .. }
                | TurnHolder::Command { .. }
                | TurnHolder::ClaudeCodeOpening { .. },
            )
            | None => (false, ()),
        });
    }

    /// Drops one run's turn hold, its carry with it, to the command it held the turn over; its
    /// binding stays until the run ends.
    pub(crate) fn unbind_run(&self, run_id: RunId) {
        let mut tables = self.lock();
        if let Some(&(session_id, _)) = tables.bindings.get(&run_id) {
            tables.release_run(session_id, run_id);
        }
    }

    /// Drops `run_id`'s hold on a turn Claude Code opened, to the command it holds the turn over,
    /// as that turn ends with the run paused; a turn the daemon opened for the run, such as its
    /// resume, keeps its hold.
    pub(crate) fn release_turn_claude_code_opened(&self, run_id: RunId) {
        let mut tables = self.lock();
        let Some(&(session_id, _)) = tables.bindings.get(&run_id) else {
            return;
        };
        tables.change_turn(session_id, |state| match state.holder {
            Some(TurnHolder::Run {
                run_id: held,
                opener: ClaudeTurnOpener::ClaudeCode,
                waiting_command,
                ..
            }) if held == run_id => {
                state.holder = holder_after_run(waiting_command);
                (true, ())
            }
            Some(
                TurnHolder::Run { .. }
                | TurnHolder::Command { .. }
                | TurnHolder::ClaudeCodeOpening { .. },
            )
            | None => (false, ()),
        });
    }

    /// Forgets an ended run: its turn hold, to the command it held the turn over, and its binding.
    pub(crate) fn forget_run(&self, run_id: RunId) {
        let mut tables = self.lock();
        if let Some((session_id, _)) = tables.bindings.remove(&run_id) {
            tables.release_run(session_id, run_id);
        }
    }

    /// The run holding this session's turn with its binding, or `None` when none holds it.
    pub(crate) fn lead_run_on(&self, session_id: SessionId) -> Option<ClaudeBoundRun> {
        self.turn_at_read(session_id).lead
    }

    /// The run holding this session's turn on a turn Claude Code started by itself, with its
    /// binding, or `None` when none holds it or the daemon opened the turn it holds.
    pub(crate) fn claude_code_turn_run(&self, session_id: SessionId) -> Option<ClaudeBoundRun> {
        self.run_holding_turn(session_id, |opener| opener == ClaudeTurnOpener::ClaudeCode)
            .and_then(|turn| turn.lead)
    }

    /// The run that held the session's turn at `at_ms`, in Unix milliseconds by the wall clock,
    /// with its binding; `None` when none held it then, or when every kept change is later.
    pub(crate) fn lead_run_at(&self, session_id: SessionId, at_ms: u64) -> Option<ClaudeBoundRun> {
        self.lock()
            .turn_holdings
            .get(&session_id)?
            .iter()
            .rev()
            .find(|holding| holding.from_ms <= at_ms)?
            .run
            .clone()
    }

    /// The binding of the latest run kept as holding the session's turn, which the session's own
    /// spend beside its runs is charged through; `None` when no run of it is kept.
    pub(crate) fn latest_lead_binding(&self, session_id: SessionId) -> Option<RuntimeBindingId> {
        self.lock()
            .turn_holdings
            .get(&session_id)?
            .iter()
            .rev()
            .find_map(|holding| holding.run.as_ref())
            .map(|run| run.binding_id.clone())
    }

    /// Releases the session's turn changes once its process ended and its requests were filed,
    /// keeping only the run that holds the turn now, for the requests of a process after it.
    pub(crate) fn release_turn_holdings(&self, session_id: SessionId) {
        let mut tables = self.lock();
        tables.turn_holdings.remove(&session_id);
        tables.note_holder(session_id);
    }

    /// Every lead run bound to the session, with its binding, whether or not it holds the turn.
    pub(crate) fn bound_runs_on(&self, session_id: SessionId) -> Vec<ClaudeBoundRun> {
        self.lock()
            .bindings
            .iter()
            .filter(|(_, (bound, _))| *bound == session_id)
            .map(|(run_id, (_, binding_id))| ClaudeBoundRun {
                run_id: *run_id,
                binding_id: binding_id.clone(),
            })
            .collect()
    }

    /// Where `run_id` is routed, or `None` for a run the routes do not hold.
    pub(crate) fn route_of(&self, run_id: RunId) -> Option<ClaudeRunRoute> {
        let tables = self.lock();
        if let Some((session_id, binding_id)) = tables.bindings.get(&run_id) {
            return Some(ClaudeRunRoute::Lead {
                session_id: *session_id,
                binding_id: binding_id.clone(),
            });
        }
        if let Some(child) = tables.children.get(&run_id) {
            return Some(ClaudeRunRoute::Child(child.clone()));
        }
        tables
            .apart_stops
            .contains_key(&run_id)
            .then_some(ClaudeRunRoute::Apart)
    }

    /// Drops the session's turn hold as a turn ends whose `result` names `ended_input_uuid` as its
    /// input: a run's, to the command it held the turn over, but one that carries over into the
    /// next turn, which keeps it uncarried; a command's only where `ended_input_uuid` is the uuid
    /// the command was written under, so a turn Claude Code ran meanwhile leaves the command
    /// holding, and that command's `result` frees it from under a run, or the opening of one,
    /// holding over it, which keeps the turn; a turn Claude Code started by itself keeps the hold
    /// for its opening run, which the reader may read past before that run holds it; bindings stay.
    pub(crate) fn settle_turn_holds(&self, session_id: SessionId, ended_input_uuid: Option<Uuid>) {
        self.lock()
            .change_turn(session_id, |state| match &mut state.holder {
                Some(
                    TurnHolder::Run {
                        waiting_command, ..
                    }
                    | TurnHolder::ClaudeCodeOpening { waiting_command },
                ) if waiting_command.is_some() && *waiting_command == ended_input_uuid => {
                    *waiting_command = None;
                    (false, ())
                }
                Some(TurnHolder::Run { is_carried, .. }) if *is_carried => {
                    *is_carried = false;
                    state.ends_in_place += 1;
                    (false, ())
                }
                Some(TurnHolder::Command { command_uuid })
                    if ended_input_uuid != Some(*command_uuid) =>
                {
                    state.ends_in_place += 1;
                    (false, ())
                }
                Some(TurnHolder::Run {
                    waiting_command, ..
                }) => {
                    let waiting_command = *waiting_command;
                    state.holder = holder_after_run(waiting_command);
                    (true, ())
                }
                Some(TurnHolder::Command { .. }) => {
                    state.holder = None;
                    (true, ())
                }
                Some(TurnHolder::ClaudeCodeOpening { .. }) => (false, ()),
                None => {
                    state.ends_in_place += 1;
                    (false, ())
                }
            });
    }

    /// Drops the session's turn hold where a run holds it, a carried one included, as a cut of the
    /// conversation in place does, to the command it held the turn over; a command's hold stays
    /// for its own `result`, its drop or the process's end, since Claude Code still runs or drops
    /// that command, and so does the hold of a turn Claude Code started by itself for its opening
    /// run, which Claude Code still runs; bindings stay.
    pub(crate) fn retire_run_turn(&self, session_id: SessionId) {
        self.lock()
            .change_turn(session_id, |state| match state.holder {
                Some(TurnHolder::Run {
                    waiting_command, ..
                }) => {
                    state.holder = holder_after_run(waiting_command);
                    (true, ())
                }
                Some(TurnHolder::Command { .. } | TurnHolder::ClaudeCodeOpening { .. }) | None => {
                    (false, ())
                }
            });
    }

    /// Drops the session's turn hold, a command's, one a run holds the turn over, a carried run's
    /// and one for Claude Code's own opening run included; bindings stay.
    pub(crate) fn retire_run_routes(&self, session_id: SessionId) {
        self.lock()
            .change_turn(session_id, |state| match state.holder {
                Some(_) => {
                    state.holder = None;
                    (true, ())
                }
                None => (false, ()),
            });
    }

    /// Forgets every run binding on a closed session, whose runs can deliver nothing more, and its
    /// turn where nothing holds it; a turn still held is left to its release.
    pub(crate) fn forget_session_bindings(&self, session_id: SessionId) {
        let mut tables = self.lock();
        tables.bindings.retain(|_, (bound, _)| *bound != session_id);
        if let Entry::Occupied(turn) = tables.turns.entry(session_id)
            && turn.get().borrow().holder.is_none()
        {
            turn.remove();
        }
    }

    /// Binds a run apart from its session's process to how it is stopped, until its turn ends.
    pub(crate) fn bind_apart_run(&self, run_id: RunId, stop: ClaudeApartRunStop) {
        self.lock().apart_stops.insert(run_id, stop);
    }

    /// Drops an apart run's route once its turn ended.
    pub(crate) fn forget_apart_run(&self, run_id: RunId) {
        self.lock().apart_stops.remove(&run_id);
    }

    /// Stops a run bound apart from its session's process, answering `false` for any other run;
    /// `is_end_written` as [`ClaudeApartRunStop`] takes it.
    pub(crate) fn stop_apart_run(&self, run_id: RunId, is_end_written: bool) -> bool {
        // Taken out under the lock and called after it, so the stop may reach the routes again.
        let stop = self.lock().apart_stops.remove(&run_id);
        stop.map(|stop| stop(is_end_written)).is_some()
    }

    /// Routes `run_id`, a queued run the session's own `/compact` runs first for, to `session_id`
    /// until the answer is dropped, which the compaction's call does as it ends.
    pub(crate) fn keep_compaction_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> ClaudeCompactionRun<'_> {
        let (written, is_written) = watch::channel(false);
        self.lock()
            .compaction_runs
            .insert(run_id, (session_id, is_written));
        ClaudeCompactionRun {
            routes: self,
            run_id,
            written,
        }
    }

    /// The session whose own `/compact` runs first for the queued run `run_id`, with the signal
    /// that reads `true` once the command is written and closes as the compaction's call ends;
    /// `None` for any other run.
    pub(crate) fn compaction_run_of(
        &self,
        run_id: RunId,
    ) -> Option<(SessionId, watch::Receiver<bool>)> {
        self.lock().compaction_runs.get(&run_id).cloned()
    }

    fn lock(&self) -> MutexGuard<'_, RouteTables> {
        self.tables
            .lock()
            .expect("the run routes' lock is never held across a panic")
    }
}

impl ClaudeCompactionRun<'_> {
    /// Marks the session's `/compact` written, so the run's steers may follow it.
    pub(crate) fn note_written(&self) {
        self.written.send_replace(true);
    }
}

impl Drop for ClaudeCompactionRun<'_> {
    fn drop(&mut self) {
        self.routes.lock().compaction_runs.remove(&self.run_id);
    }
}

// Gives `run_id`, opened by `opener`, the session's turn in `state`: a free turn, or, where Claude
// Code opened the run's turn, one a command holds, which the run then holds over the command, or
// one held for that turn's opening run, with the command waiting under it. The run already
// holding keeps the turn, made the daemon's where the daemon opens it now and never made Claude
// Code's. Answers whether the holder changed, `Some(false)` for the run already holding, and
// `None` when another holder keeps the turn.
fn take_turn(state: &mut TurnState, run_id: RunId, opener: ClaudeTurnOpener) -> Option<bool> {
    let waiting_command = match &mut state.holder {
        None => None,
        Some(TurnHolder::Command { command_uuid }) if opener == ClaudeTurnOpener::ClaudeCode => {
            Some(*command_uuid)
        }
        Some(TurnHolder::ClaudeCodeOpening { waiting_command })
            if opener == ClaudeTurnOpener::ClaudeCode =>
        {
            *waiting_command
        }
        // The run keeps the turn it holds, which the daemon's own input makes the daemon's.
        Some(TurnHolder::Run {
            run_id: held,
            opener: held_opener,
            ..
        }) if *held == run_id => {
            if opener == ClaudeTurnOpener::Daemon {
                *held_opener = ClaudeTurnOpener::Daemon;
            }
            return Some(false);
        }
        Some(
            TurnHolder::Run { .. }
            | TurnHolder::Command { .. }
            | TurnHolder::ClaudeCodeOpening { .. },
        ) => return None,
    };
    state.holder = Some(TurnHolder::Run {
        run_id,
        is_carried: false,
        opener,
        waiting_command,
    });
    Some(true)
}

// What holds the turn once a run, or the opening of one, holding it over `waiting_command`, if
// any, lets it go.
fn holder_after_run(waiting_command: Option<Uuid>) -> Option<TurnHolder> {
    waiting_command.map(|command_uuid| TurnHolder::Command { command_uuid })
}
