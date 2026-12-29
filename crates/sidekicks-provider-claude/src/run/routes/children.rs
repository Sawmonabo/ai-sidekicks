//! The routes of the helpers' child runs: each bound to its session and the agent id Claude Code
//! gave its helper, found by that id, marked once the helper's reported effort is recorded, and
//! dropped when its helper or its session's process ends.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use tokio::pin;

use super::{ClaudeChildRunRoute, ClaudeRunRoutes, RouteTables};

impl ClaudeRunRoutes {
    /// Binds a helper's child run to its session and the agent id Claude Code gave it.
    pub(crate) fn bind_child_run(&self, run_id: RunId, route: ClaudeChildRunRoute) {
        self.lock().children.insert(run_id, route);
        self.child_bound.notify_waiters();
    }

    /// The child run of the helper Claude Code named `agent_id` on a session, waiting for its
    /// binding when the helper's frames came ahead of it; dropping the future ends the wait.
    pub(crate) async fn bound_child_run_for(
        &self,
        session_id: SessionId,
        agent_id: &str,
    ) -> (RunId, ClaudeChildRunRoute) {
        loop {
            let bound = self.child_bound.notified();
            pin!(bound);
            // Registered before the read, so a binding between the two still wakes it.
            bound.as_mut().enable();
            if let Some(child) = self.child_route_for(session_id, agent_id) {
                return child;
            }
            bound.await;
        }
    }

    /// Marks the child run `run_id`'s reported effort recorded; a run no route binds is left alone.
    pub(crate) fn mark_effort_reported(&self, run_id: RunId) {
        if let Some(route) = self.lock().children.get_mut(&run_id) {
            route.is_effort_reported = true;
        }
    }

    /// A continuation can reuse the run id. Its fresh background event distinguishes it
    /// from the invocation whose end we observed.
    pub(crate) fn retire_child_run(&self, run_id: RunId, prior: &ClaudeChildRunRoute) -> bool {
        let mut tables = self.lock();
        if tables
            .children
            .get(&run_id)
            .is_some_and(|current| Arc::ptr_eq(&current.backgrounded, &prior.backgrounded))
        {
            tables.children.remove(&run_id);
            drop(tables);
            self.child_bound.notify_waiters();
            return true;
        }
        false
    }

    /// A control addressed to a helper by Claude Code's id is safe only while it
    /// still names this invocation alone. Two bindings can overlap during handoff.
    pub(crate) fn controls_child(
        &self,
        run_id: RunId,
        session_id: SessionId,
        agent_id: &str,
    ) -> bool {
        self.lock()
            .unique_child(run_id, session_id, agent_id)
            .is_some()
    }

    /// A continued helper can keep both ids while taking a new invocation.
    pub(crate) fn controls_invocation(&self, run_id: RunId, target: &ClaudeChildRunRoute) -> bool {
        self.lock()
            .unique_child(run_id, target.session_id, target.agent_id.as_str())
            .is_some_and(|route| {
                !route.is_refused && Arc::ptr_eq(&route.backgrounded, &target.backgrounded)
            })
    }

    /// The child run of the helper Claude Code named `agent_id` on a session, if one is bound.
    pub(crate) fn child_run_for(&self, session_id: SessionId, agent_id: &str) -> Option<RunId> {
        self.lock()
            .children
            .iter()
            .find(|(_, route)| {
                route.session_id == session_id && route.agent_id.as_str() == agent_id
            })
            .map(|(run_id, _)| *run_id)
    }

    /// The child run of the helper Claude Code named `agent_id` on a session and its route, if one
    /// is bound.
    pub(crate) fn child_route_for(
        &self,
        session_id: SessionId,
        agent_id: &str,
    ) -> Option<(RunId, ClaudeChildRunRoute)> {
        self.lock()
            .children
            .iter()
            .find(|(_, route)| {
                route.session_id == session_id && route.agent_id.as_str() == agent_id
            })
            .map(|(run_id, route)| (*run_id, route.clone()))
    }

    /// Whether a helper of the session still has its child run bound, so it has not ended.
    pub(crate) fn has_child_run_on(&self, session_id: SessionId) -> bool {
        self.lock()
            .children
            .values()
            .any(|route| route.session_id == session_id)
    }

    /// Drops every child route on a session whose process is gone; its helpers went with it.
    pub(crate) fn retire_child_routes(&self, session_id: SessionId) {
        self.lock().remove_children(session_id);
        self.child_bound.notify_waiters();
    }

    /// The reader sees a replacement before its child run is bound.
    pub(crate) fn helper_changed(&self) {
        self.child_bound.notify_waiters();
    }

    /// Wait for a helper change without racing the original control check.
    pub(crate) async fn until_helper_released(
        &self,
        current: crate::session::transport::channel::ClaudeControlGuard,
    ) {
        loop {
            let changed = self.child_bound.notified();
            if !current() {
                return;
            }
            changed.await;
        }
    }
}

impl RouteTables {
    fn remove_children(&mut self, session_id: SessionId) {
        self.children
            .retain(|_, route| route.session_id != session_id);
    }

    // Once a parent finishes it no longer owns a route. Its surviving helpers
    // still belong to the process and become roots for the engine to settle.
    pub(super) fn take_child_roots(&mut self, session_id: SessionId) -> Vec<RunId> {
        let mut roots = Vec::new();
        for (run, route) in &self.children {
            if route.session_id != session_id || route.is_refused {
                continue;
            }
            let parent = &route.parent_run_id;
            if self
                .bindings
                .get(parent)
                .is_some_and(|(id, _)| *id == session_id)
                || self
                    .children
                    .get(parent)
                    .is_some_and(|owner| owner.session_id == session_id && !owner.is_refused)
            {
                continue;
            }
            roots.push(*run);
        }
        self.remove_children(session_id);
        roots
    }

    fn unique_child(
        &self,
        run_id: RunId,
        session: SessionId,
        agent: &str,
    ) -> Option<&ClaudeChildRunRoute> {
        let mut owners = self
            .children
            .iter()
            .filter(|(_, route)| route.session_id == session && route.agent_id.as_str() == agent);
        let (owner, route) = owners.next()?;
        (*owner == run_id && owners.next().is_none()).then_some(route)
    }
}
