//! Keep first-session publication, run admission and withdrawal on one boundary.

use std::error::Error;

use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventLinkage;
use sidekicks_store::events::session::ownership;

use super::{
    CheckedStart, RetriedRun, StartedNodeRun, WorkflowRunStart, WorkflowRunStartError,
    WorkflowRunStarter, WorkflowStartArrival, WorkflowStartOutcome, mint_run_id,
};
use crate::engine::WorkflowSession;

impl WorkflowRunStarter {
    // Starts `start`'s run once its checks passed, as `start` says, retrying `retried` where one
    // is given, naming the node run's target where it is one, and replaying the earlier steps
    // `replayed` holds, a node run's or a retry's.
    pub(super) async fn start_checked(
        &self,
        start: WorkflowRunStart,
        mut checked: CheckedStart,
        retried: Option<&RetriedRun>,
        node_run: (Option<WorkflowNodeRun>, Option<StartedNodeRun>),
        session: Option<WorkflowSession<'_>>,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let _hold = ownership::admit::<WorkflowRunStartError>(&self.pool, start.session_id)
            .await?
            .ok_or_else(|| WorkflowRunStartError::Refused(SessionAppendRefusal::ReadOnly.into()))?;
        let workflow_run_id = checked
            .fire
            .as_ref()
            .map_or_else(mint_run_id, |fire| fire.run_id);
        // Held until the start returns, so a leftover sweep leaves what it stores or binds alone.
        let _under_way = self.runs_under_way.hold(workflow_run_id);
        let is_run_owned = checked.project_root.is_some();
        if let Some(reserved) = &session {
            reserved.verify(&start, &checked)?;
        }
        let create = session.and_then(|reserved| reserved.create);
        // Check before creating a session or binding a workspace for a held start.
        if (is_run_owned || create.is_some())
            && let Some(chain_root_run_id) = self.held_chain(&start.chain).await?
        {
            return Ok(WorkflowStartOutcome::HeldOnChain { chain_root_run_id });
        }
        let cancel = match &start.arrival {
            WorkflowStartArrival::Agent(cancel) => {
                crate::agent_tools::admit(Some(cancel))?;
                Some(cancel.clone())
            }
            WorkflowStartArrival::Person | WorkflowStartArrival::Trigger => {
                let cancel = start
                    .receipt
                    .as_ref()
                    .and_then(|receipt| receipt.cancellation.clone());
                if cancel.as_ref().is_some_and(AppendCancellation::is_canceled) {
                    return Err(WorkflowRunStartError::Canceled);
                }
                cancel
            }
        };
        let retire = if let Some(reservation) = create {
            self.appender
                .append(
                    reservation.created,
                    SessionEventLinkage {
                        cancel_before_queue: cancel.clone(),
                        ..SessionEventLinkage::default()
                    },
                )
                .await
                .map_err(|error| {
                    WorkflowRunStartError::append(
                        error,
                        matches!(start.arrival, WorkflowStartArrival::Agent(_)),
                    )
                })?;
            checked.activation = reservation.activation;
            Some(reservation.retire)
        } else {
            None
        };
        // Keep the transaction and its cleanup off every caller's future.
        let outcome = Box::pin(self.prepare_and_write(
            start,
            checked,
            retried,
            node_run,
            workflow_run_id,
            cancel,
        ))
        .await;
        if !matches!(outcome, Ok(WorkflowStartOutcome::Started(_)))
            && let Some(retire) = retire
            && let Err(error) = retire.await
        {
            tracing::error!(%workflow_run_id, error = &error as &(dyn Error + 'static),
                "closing an unused workflow session will resume at startup");
        }
        outcome
    }
}
