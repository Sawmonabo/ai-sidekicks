//! An approval card raiser for a test whose runs raise no card.

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;

use super::{ApprovalCardRaiser, PortError, REFUSED_PORT_CALL, WorkflowApprovalCardRequest};

/// Refuses every raise and answers each withdrawal as complete.
pub(crate) struct WithdrawnCards;

impl ApprovalCardRaiser for WithdrawnCards {
    fn raise(&self, _request: WorkflowApprovalCardRequest) -> BoxFuture<'_, Result<(), PortError>> {
        Box::pin(async { Err(REFUSED_PORT_CALL.into()) })
    }

    fn withdraw(
        &self,
        _session_id: SessionId,
        wait_ids: Vec<UuidTextForm>,
    ) -> BoxFuture<'_, Result<Vec<Result<(), PortError>>, PortError>> {
        let answers = wait_ids.iter().map(|_| Ok(())).collect();
        Box::pin(async { Ok(answers) })
    }
}
