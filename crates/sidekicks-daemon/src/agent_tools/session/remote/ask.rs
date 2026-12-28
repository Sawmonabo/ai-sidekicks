//! The asking computer keeps the provider's wait and background-task rules.
//! The owning computer runs one disposable copy until its answer or cancellation.

use std::sync::Arc;

use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::peer::SessionPeerAsk;
use sidekicks_contracts::session::peer::ask::SessionPeerAskRequest;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};

use super::directory::{Choice, unavailable};
use super::{Peers, ToolResult, answer};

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
    peers.method::<SessionPeerAsk>(builder, |call, request| {
        // Dropping the driver future cancels its disposable copy.
        Box::pin(call.while_authorized(async move {
            let listing = call.listing().await?;
            let Some(other) = listing.selected(request.target) else {
                return answer(Err(unavailable()));
            };
            let authority = call.authority();
            let copy = call
                .executor
                .prepare_question(
                    other,
                    request.question.into_string(),
                    SideQuestionId::try_from(mint_uuid_v7()).expect("a minted question id"),
                    move || authority.check(),
                )
                .await;
            call.check()?;
            answer(match copy {
                Ok(copy) => copy.await,
                Err(error) => Err(error),
            })
        }))
    })
}
