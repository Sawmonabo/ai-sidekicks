//! The asking computer keeps the provider's wait and background-task rules.
//! The owning computer runs one disposable copy until its answer or cancellation.

use std::sync::Arc;

use sidekicks_contracts::session::peer::SessionPeerAsk;
use sidekicks_contracts::session::peer::ask::SessionPeerAskRequest;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};

use super::directory::{Choice, unavailable};
use super::{Peers, ToolResult, answer, caller_endpoint, check_caller, while_authorized};

impl Choice {
    /// The approved caller can move this one request into an existing task.
    /// The task then owns cancellation, including a stop from the provider.
    pub(in crate::agent_tools::session) async fn ask_copy(
        self,
        question: FreeFormText<{ usize::MAX }>,
    ) -> ToolResult {
        let request = SessionPeerAskRequest {
            target: self.session.target,
            question,
        };
        self.answer::<SessionPeerAsk>(&request, None).await
    }
}

pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    let peers = Arc::clone(peers);
    builder.register::<SessionPeerAsk, _>(move |request, context| {
        let peers = Arc::clone(&peers);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let caller = caller_endpoint(&context, &grant)?;
            let ask = async {
                let listing = executor
                    .directory
                    .read_entries()
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                let Some(other) = listing.selected(request.target) else {
                    return answer(Err(unavailable()));
                };
                let copy = executor
                    .prepare_question(other, request.question.into_string())
                    .await;
                check_caller(&context, &grant)?;
                let result = match copy {
                    Ok(copy) => copy.await,
                    Err(error) => Err(error),
                };
                answer(result)
            };
            // Dropping the driver future cancels its hidden copy. A link lost
            // during this one-shot call cannot restart it on reconnection.
            while_authorized(&context, &grant, &caller, ask).await
        })
    })
}
