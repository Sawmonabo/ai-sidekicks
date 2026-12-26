//! Control requests name the current turn or a native task. A request waiting on
//! the input writer must still refer to the invocation observed before the wait.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeChildRunRoute, ClaudeRunRoutes, ClaudeTurnOpener, TurnHolder, TurnState};
use crate::run::start::ClaudeRunStart;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeControlGuard;

impl TurnState {
    pub(super) fn changed_from(&mut self, prior: Option<TurnHolder>) {
        // Claude can send the first tool use before its self-started turn
        // receives a run. Carry that opening only into its native admission.
        if !matches!(
            (prior, self.holder),
            (
                None | Some(TurnHolder::Command { .. } | TurnHolder::ClaudeCodeOpening { .. }),
                Some(
                    TurnHolder::ClaudeCodeOpening { .. }
                        | TurnHolder::Run {
                            opener: ClaudeTurnOpener::ClaudeCode,
                            ..
                        }
                )
            )
        ) {
            self.invocation.send_replace(());
        }
        self.changes += 1;
        self.holder_generation += 1;
        self.opening = None;
    }
}

impl ClaudeRunRoutes {
    /// Keep the invocation alive across an ordinary self-start, never a replacement turn.
    pub(crate) fn watch_lead(&self, session: SessionId) -> tokio::sync::watch::Receiver<()> {
        self.lock()
            .turns
            .entry(session)
            .or_default()
            .borrow()
            .invocation
            .subscribe()
    }

    /// Require the same invocation in delivery and at the process reader,
    /// which can already have seen a new start for the same helper.
    pub(crate) fn watch_helper(
        self: &Arc<Self>,
        run: RunId,
        route: &ClaudeChildRunRoute,
    ) -> impl Fn() -> bool + Send + Sync + use<> {
        let routes = Arc::clone(self);
        let route = route.clone();
        let band = lock(&routes.routing_bands).get(&route.session_id).cloned();
        move || {
            if let Some(band) = &band {
                let band = lock(band);
                let agent = route.agent_id.as_str();
                if band
                    .helper_tasks
                    .get(agent)
                    .is_some_and(|task| task.registered.is_some())
                    && band
                        .active_helper(agent)
                        .is_none_or(|start| !Arc::ptr_eq(&start.backgrounded, &route.backgrounded))
                {
                    return false;
                }
            }
            routes.controls_invocation(run, &route)
        }
    }

    /// A paused lead keeps its binding after its turn has released the session.
    pub(crate) fn owns_idle_lead(&self, session: SessionId, run: RunId) -> bool {
        let tables = self.lock();
        tables
            .bindings
            .get(&run)
            .is_some_and(|(bound, _)| *bound == session)
            && tables
                .turns
                .get(&session)
                .is_none_or(|turn| turn.borrow().holder.is_none())
    }
}

impl ClaudeRunStart {
    fn process_control(
        &self,
        live: &Arc<LiveClaudeSession>,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Option<ClaudeControlGuard> {
        let slot = self.slots.observe_interrupt(live)?;
        let (_, account) = live.account.admission()?;
        let check: ClaudeControlGuard =
            Arc::new(move || slot.is_current(false) && account.upgrade().is_some() && current());
        check().then_some(check)
    }

    /// A runless interrupt is exclusively for an unsuccessful native opening.
    /// It may leave a command waiting beneath the opening, but no run.
    pub(crate) fn lead_control(
        &self,
        live: &Arc<LiveClaudeSession>,
        run: Option<RunId>,
    ) -> Option<ClaudeControlGuard> {
        let session = live.session_id;
        let (turn, mark, ends, binding) = {
            let tables = self.routes.lock();
            let turn = tables.turns.get(&session)?;
            let state = turn.borrow();
            let binding = match (run, state.holder) {
                (Some(id), Some(TurnHolder::Run { run_id, .. })) if id == run_id => Some(
                    tables
                        .bindings
                        .get(&id)
                        .filter(|(bound, _)| *bound == session)?
                        .clone(),
                ),
                (None, None | Some(TurnHolder::Command { .. })) => None,
                _ => return None,
            };
            (
                turn.subscribe(),
                state.holder_generation,
                state.invocation.subscribe(),
                binding,
            )
        };
        let routes = Arc::clone(&self.routes);
        self.process_control(live, move || {
            let tables = routes.lock();
            tables.turns.get(&session).is_some_and(|current| {
                let state = current.borrow();
                turn.same_channel(&current.subscribe())
                    && state.holder_generation == mark
                    && matches!(ends.has_changed(), Ok(false))
            }) && run.and_then(|id| tables.bindings.get(&id)) == binding.as_ref()
        })
    }

    /// A helper can resume with the same run and task ids. Check the original
    /// route and any newer native registration seen before delivery retires it.
    pub(crate) fn helper_control(
        &self,
        live: &Arc<LiveClaudeSession>,
        run: RunId,
        route: &ClaudeChildRunRoute,
    ) -> Option<ClaudeControlGuard> {
        if route.session_id != live.session_id {
            return None;
        }
        self.process_control(live, self.routes.watch_helper(run, route))
    }
}
