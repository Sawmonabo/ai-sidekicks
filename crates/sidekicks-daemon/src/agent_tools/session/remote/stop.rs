//! A stop follows the exact delivered opening. Neither a name match nor a
//! later message from the same session can authorize another interruption.

use std::sync::Arc;

use sidekicks_contracts::session::peer::SessionPeerStop;
use sidekicks_contracts::session::peer::stop::SessionPeerStopRequest;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;

use super::directory::{Choice, unavailable};
use super::read::ReadError;
use super::{Peers, SessionReply, ToolResult, reply};
use crate::agent_tools::session::{acting_level, send::send_error};
use crate::orchestration::session_messages::states::StopOrigins;

impl Choice {
    pub(in crate::agent_tools::session) async fn stop(
        &self,
        call: &CallbackToolInvocation,
        origins: &StopOrigins,
    ) -> ToolResult<SessionReply> {
        acting_level(call)?;
        self.reply::<SessionPeerStop>(
            &SessionPeerStopRequest {
                source: call.session_id,
                target: self.session.target,
                turn: origins.remote_turn(self.session_id()),
            },
            call.standing.as_ref(),
        )
        .await
        .map_err(|error| match error {
            ReadError::Tool(error) => error,
            // A stop has no cursor. Reject an unrelated response.
            ReadError::Position(_) => unavailable(),
        })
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
                return reply(Err(unavailable()));
            };
            let origins = match call
                .executor
                .actions
                .messages
                .peer_stop_origins(&call.endpoint, &request)
                .await
            {
                Ok(origins) => origins,
                Err(error) => return reply(Err(send_error(error))),
            };
            reply(
                call.executor
                    .stop_selected(&authority, target, origins)
                    .await,
            )
        })
    })
}
