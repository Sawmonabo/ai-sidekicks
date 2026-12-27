//! The sending computer owns the call and its wake. The receiving computer
//! verifies the conversation and reads a turn, without following another peer.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::SessionPeerWait;
use sidekicks_contracts::session::peer::wait::PeerWaitRequest;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_session::messaging::waits::{PeerWait, WaitTarget};

use super::directory::Choice;
use super::{AgentToolError, Peers, ToolResult, caller_endpoint, while_authorized};

pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    peers: &Arc<Peers>,
) -> Result<(), RegistrationError> {
    let peers = Arc::clone(peers);
    builder.register::<SessionPeerWait, _>(move |request, context| {
        let peers = Arc::clone(&peers);
        Box::pin(async move {
            let (executor, grant) = peers.admit(&context).await?;
            let caller = caller_endpoint(&context, &grant)?;
            while_authorized(&context, &grant, &caller, async {
                executor
                    .actions
                    .messages
                    .read_peer_wait(request)
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?
                    .ok_or(HandlerError::Canceled)
            })
            .await
        })
    })
}

impl Choice {
    /// Pin the turn before registering any of the targets in this call.
    pub(in crate::agent_tools::session) async fn wait_target(
        &self,
        call: &CallbackToolInvocation,
        session_id: SessionId,
    ) -> ToolResult<WaitTarget> {
        let owner = self.owner();
        let target = self.session.target;
        let selection = owner
            .query::<SessionPeerWait>(&PeerWaitRequest {
                target,
                continuation: None,
            })
            .await?;
        Ok(WaitTarget {
            caller_run: call.terminal.is_none().then_some(call.run_id),
            wake_id: crate::agent_tools::session::wait::wake_id(),
            session_id,
            name: self.session.line.name.clone(),
            terminal_provider: None,
            remote: Some(PeerWait {
                machine: owner.endpoint.machine.clone(),
                pin: owner.endpoint.pin.clone(),
                target,
                selection,
            }),
            result: None,
            message_id: None,
            started: false,
        })
    }
}
