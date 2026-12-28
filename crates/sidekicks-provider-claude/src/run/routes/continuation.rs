//! A resume owns only the turn it acquired. A cancelled bring-up or a
//! refused input must never undo a later binding or an existing turn.

use std::sync::{Arc, OnceLock};

use sidekicks_provider::driver::session_control::held_run_continue::ContinueAdmission;

use crate::session::arrivals::ClaudeTurnAtRead;

use super::{
    ClaudeBoundRun, ClaudeRunRoutes, ClaudeTurnOpener, RouteTables, RunId, RuntimeBindingId,
    SessionId, TurnHeld, TurnHolder, TurnState, take_turn, watch,
};

/// A closed lead's next turn can be reserved before its prompt is recorded.
/// Frames waiting in the arrival queue keep the exact input's receipt.
#[derive(Debug)]
pub(crate) struct ClaudeContinuationOpening {
    uuid: String,
    receipt: OpeningReceipt,
}

#[derive(Debug)]
enum OpeningReceipt {
    Hand(ContinueAdmission),
    // A direct recovery without a queue hand still gets a provider receipt.
    Direct(OnceLock<bool>),
}

impl ClaudeContinuationOpening {
    /// Follow the existing hand without retaining its dispatch guard.
    pub(crate) fn new(uuid: &str, admission: Option<ContinueAdmission>) -> Self {
        Self {
            uuid: uuid.to_owned(),
            receipt: match admission {
                Some(admission) => OpeningReceipt::Hand(admission),
                None => OpeningReceipt::Direct(OnceLock::new()),
            },
        }
    }

    /// Record an exact echo or drop when no queue listener owns the receipt.
    pub(crate) fn settle_direct(&self, taken: bool) {
        if let OpeningReceipt::Direct(receipt) = &self.receipt {
            // A replay cannot replace the first receipt.
            receipt.get_or_init(|| taken);
        }
    }

    /// A matching lead replay may itself be the first positive receipt.
    pub(crate) fn permits(&self, echo: Option<&str>) -> bool {
        let taken = match &self.receipt {
            OpeningReceipt::Hand(admission) => admission.settled(),
            OpeningReceipt::Direct(receipt) => receipt.get().copied(),
        };
        taken.unwrap_or(echo == Some(self.uuid.as_str()))
    }
}

impl RouteTables {
    pub(super) fn bind_turn(
        &mut self,
        run_id: RunId,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        opener: ClaudeTurnOpener,
    ) -> Result<(), TurnHeld> {
        self.change_turn(session_id, |state| {
            take_turn(state, run_id, opener)
                .map_or((false, Err(TurnHeld)), |is_changed| (is_changed, Ok(())))
        })?;
        // A rebind onto another session leaves the turn it held there.
        if let Some((bound_session, _)) = self.bindings.insert(run_id, (session_id, binding_id))
            && bound_session != session_id
        {
            self.release_run(bound_session, run_id);
        }
        self.note_holder(session_id);
        Ok(())
    }
}

/// The exact hold assigned by a continuation, including its session lifetime.
pub(crate) struct ClaudeContinuationHold {
    routes: Arc<ClaudeRunRoutes>,
    session_id: SessionId,
    run: ClaudeBoundRun,
    turn: watch::Receiver<TurnState>,
    mark: u64,
    opening: Option<Arc<ClaudeContinuationOpening>>,
    acquired: bool,
    pending: bool,
}

impl ClaudeRunRoutes {
    /// Read the lead and its opening under one route lock.
    pub(crate) fn turn_at_read(&self, session_id: SessionId) -> ClaudeTurnAtRead {
        self.run_holding_turn(session_id, |_| true)
            .unwrap_or_default()
    }

    // The run holding the session's turn with its binding, where `is_wanted` takes its opener.
    pub(super) fn run_holding_turn(
        &self,
        session_id: SessionId,
        is_wanted: impl FnOnce(ClaudeTurnOpener) -> bool,
    ) -> Option<ClaudeTurnAtRead> {
        let tables = self.lock();
        let turn = tables.turns.get(&session_id)?.borrow();
        let Some(TurnHolder::Run { run_id, opener, .. }) = turn.holder else {
            return None;
        };
        let (_, binding_id) = tables.bindings.get(&run_id).filter(|_| is_wanted(opener))?;
        Some(ClaudeTurnAtRead {
            lead: Some(ClaudeBoundRun {
                run_id,
                binding_id: binding_id.clone(),
            }),
            opening: turn.opening.clone(),
        })
    }

    /// Reserve the lead for a resume. A hold the same lead already owned survives refusal.
    pub(crate) fn hold_continue(
        self: &Arc<Self>,
        session_id: SessionId,
        run: &ClaudeBoundRun,
        opening: Option<Arc<ClaudeContinuationOpening>>,
    ) -> Result<ClaudeContinuationHold, TurnHeld> {
        let mut tables = self.lock();
        let acquired = tables
            .turns
            .get(&session_id)
            .is_none_or(|turn| turn.borrow().holder.is_none());
        if acquired {
            tables.bind_turn(
                run.run_id,
                session_id,
                run.binding_id.clone(),
                ClaudeTurnOpener::Daemon,
            )?;
        } else if !matches!(tables.turns[&session_id].borrow().holder,
            Some(TurnHolder::Run { run_id, .. }) if run_id == run.run_id)
            || !tables
                .bindings
                .get(&run.run_id)
                .is_some_and(|(bound, binding)| *bound == session_id && binding == &run.binding_id)
        {
            // Do not rewrite another opener or its binding on a provisional write.
            return Err(TurnHeld);
        }
        let turn = tables.turns[&session_id].clone();
        if let Some(opening) = &opening {
            if turn.borrow().opening.is_some() {
                return Err(TurnHeld);
            }
            turn.send_modify(|state| state.opening = Some(Arc::clone(opening)));
        }
        let mark = turn.borrow().holder_generation;
        Ok(ClaudeContinuationHold {
            routes: Arc::clone(self),
            session_id,
            run: run.clone(),
            turn: turn.subscribe(),
            mark,
            opening,
            acquired,
            pending: true,
        })
    }
}

impl ClaudeContinuationHold {
    /// Whether this is still the same process turn on its original binding.
    pub(crate) fn is_current(&self) -> bool {
        self.matches(&self.routes.lock())
    }

    fn matches(&self, tables: &RouteTables) -> bool {
        tables.turns.get(&self.session_id).is_some_and(|turn| {
            let state = turn.borrow();
            self.turn.same_channel(&turn.subscribe())
                && state.holder_generation == self.mark
                && self.opening.as_ref().is_none_or(|opening| {
                    state
                        .opening
                        .as_ref()
                        .is_some_and(|held| Arc::ptr_eq(held, opening))
                })
        }) && tables
            .bindings
            .get(&self.run.run_id)
            .is_some_and(|(session, binding)| {
                *session == self.session_id && binding == &self.run.binding_id
            })
    }

    /// The live process now owns this turn.
    pub(crate) fn installed(&mut self) {
        self.pending = false;
    }

    /// Release this reservation only on definite refusal, if still owned.
    pub(crate) fn release(&self) {
        let mut tables = self.routes.lock();
        if !self.matches(&tables) {
            return;
        }
        if self.acquired {
            tables.release_run(self.session_id, self.run.run_id);
        } else if self.opening.is_some() {
            tables.turns[&self.session_id].send_modify(|state| state.opening = None);
        }
    }
}

impl Drop for ClaudeContinuationHold {
    fn drop(&mut self) {
        if self.pending {
            self.release();
        }
    }
}
