//! Resolve run authority against one session move and insert under the move lock.
//! A workflow keeps its own grant. A native helper must match its requesting
//! run on first admission and recheck its own stamp on continuation.

use futures::future::BoxFuture;
use sidekicks_workspace::run_setup_gates::{
    ChildPostureSource, RunSetupContext, RunSetupGate, RunSetupGateError, RunTerminalContext,
};

use super::{
    ExecutionPostureService, GATE_ROUNDS, LiveRunPosture, PostureGateError, RunDelivery,
    resolve_posture,
};

impl ExecutionPostureService {
    /// Restores only the run's permission gate. A live run keeps its existing
    /// checkout and a repeated recovery must not replace a current grant.
    pub async fn rearm_posture(&self, context: &RunSetupContext) -> Result<(), RunSetupGateError> {
        self.admit(context, true).await
    }

    async fn admit(
        &self,
        context: &RunSetupContext,
        rearming: bool,
    ) -> Result<(), RunSetupGateError> {
        let session = context.session_id;
        let id = context.run_id;
        let workflow = context.parent_run.and_then(|parent| parent.workflow_run_id);
        let live_parent = context
            .parent_run
            .filter(|parent| parent.posture_source == ChildPostureSource::Parent);
        let retained = rearming
            || context.parent_run.is_some_and(|parent| {
                matches!(parent.posture_source, ChildPostureSource::Retained(_))
            });
        let follows_session = live_parent.is_none() && workflow.is_none();
        let requested = &context.execution_posture;
        let resolve_error = |error| RunSetupGateError::Failed(Box::new(error));
        if retained && resolve_posture(requested).await.map_err(resolve_error)? != *requested {
            return Err(RunSetupGateError::Failed(Box::new(
                PostureGateError::ChangedRoots,
            )));
        }

        for _ in 0..GATE_ROUNDS {
            let (moved, stores) = {
                let postures = self.postures();
                (
                    postures.moved_by_session.get(&session).cloned(),
                    postures.stores_by_session.get(&session).copied(),
                )
            };
            // Ordinary admissions already read the level. A retained grant can
            // predate this daemon, so recheck even without a move in memory.
            let stored = if follows_session && moved.is_none() && (retained || stores.is_some()) {
                self.stored_posture(context).await?
            } else {
                None
            };
            let target = if follows_session {
                moved.as_ref().or(stored.as_ref()).unwrap_or(requested)
            } else {
                requested
            };
            // A session move can predate the provider's fallback at dispatch.
            // Only a later confirmed move on this live run can supersede it.
            let posture = if retained
                && (target == requested || RunDelivery::is_manual_fallback(target, requested))
            {
                requested.clone()
            } else {
                resolve_posture(target).await.map_err(resolve_error)?
            };

            let mut postures = self.postures();
            if follows_session
                && (postures.moved_by_session.get(&session) != moved.as_ref()
                    || postures.stores_by_session.get(&session).copied() != stores)
            {
                continue;
            }
            if retained
                && posture
                    .writable_roots()
                    .iter()
                    .any(|root| !requested.writable_roots().contains(root))
            {
                return Err(RunSetupGateError::Failed(Box::new(
                    PostureGateError::ChangedRoots,
                )));
            }
            if let Some(parent) = live_parent
                && !postures.by_run.get(&parent.run_id).is_some_and(|live| {
                    live.session_id == session
                        && live.workflow_run_id == workflow
                        && live.posture == posture
                })
            {
                return Err(RunSetupGateError::Failed(Box::new(
                    PostureGateError::ParentUnavailable,
                )));
            }
            if rearming && postures.by_run.contains_key(&id) {
                return Ok(());
            }
            postures.by_run.insert(
                id,
                LiveRunPosture {
                    session_id: session,
                    workflow_run_id: workflow,
                    tool_access: None,
                    posture,
                },
            );
            return Ok(());
        }
        Err(RunSetupGateError::Failed(Box::new(
            PostureGateError::Unsettled,
        )))
    }
}

impl RunSetupGate for ExecutionPostureService {
    fn assert_run_ready<'a>(
        &'a self,
        context: &'a RunSetupContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>> {
        Box::pin(self.admit(context, false))
    }

    fn on_run_terminal<'a>(
        &'a self,
        context: &'a RunTerminalContext,
    ) -> BoxFuture<'a, Result<(), RunSetupGateError>> {
        self.postures().by_run.remove(&context.run_id);
        Box::pin(std::future::ready(Ok(())))
    }
}
