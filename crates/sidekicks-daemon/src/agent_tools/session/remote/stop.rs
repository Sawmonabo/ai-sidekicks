//! A stop follows the exact delivered opening. Neither a name match nor a
//! later message from the same session can authorize another interruption.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::SessionPeerStop;
use sidekicks_contracts::session::peer::stop::SessionPeerStopRequest;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;

use super::directory::{Choice, unavailable};
use super::{Peers, ToolResult, answer};
use crate::agent_tools::session::{acting_level, send::send_error};
use crate::orchestration::session_messages::states::StopOrigins;

impl Choice {
    pub(in crate::agent_tools::session) async fn stop(
        &self,
        call: &CallbackToolInvocation,
        origins: &StopOrigins,
    ) -> ToolResult {
        acting_level(call)?;
        let id = SessionId::new(&self.session.line.id).map_err(|_| unavailable())?;
        self.answer::<SessionPeerStop>(
            &SessionPeerStopRequest {
                source: call.session_id,
                target: self.session.target,
                turn: origins.remote_turn(id),
            },
            call.standing.as_ref(),
        )
        .await
    }
}

pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    peers.method::<SessionPeerStop>(builder, |call, request| {
        Box::pin(async move {
            let authority = call.authority();
            let listing = call.listing().await?;
            let Some(target) = listing.selected(request.target) else {
                return answer(Err(unavailable()));
            };
            let origins = match call
                .executor
                .actions
                .messages
                .peer_stop_origins(&call.endpoint, &request)
                .await
            {
                Ok(origins) => origins,
                Err(error) => return answer(Err(send_error(error))),
            };
            answer(
                call.executor
                    .stop_selected(&authority, target, origins)
                    .await,
            )
        })
    })
}
