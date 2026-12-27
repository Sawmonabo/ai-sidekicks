//! Local selections under a single account. The caller never supplies signing material or
//! chooses how another computer authenticates.

use std::sync::Arc;

use serde::Serialize;
use sidekicks_contracts::device::{
    ControlPlaneCallRequest as Request, ControlPlaneCallResponse, DeviceForget, DeviceLinkCancel,
    DevicePushAddressUpdate, DeviceStatementList,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::registration::{
    MachineRemoteControlUpdate, MachineRemoteControlUpdateRequest,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::relay::{RelayConnectionFailedDetails, RelayConnectionFailureReason};
use sidekicks_contracts::trust_statement::TrustStatementHash;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{HostedSignIn, RemoteGrant, SignedCalls};
use crate::hosted_account::oauth_client::{CALL_TIMEOUT, RelayOAuthError};
use crate::hosted_account::profile::{call_failure, not_signed_in};

pub(super) struct Call<'a> {
    pub(super) service: &'a Arc<HostedSignIn>,
    pub(super) origin: CallOrigin,
    pub(super) grant: RemoteGrant,
    pub(super) calls: SignedCalls,
    pub(super) cancel: CancellationToken,
}

impl HostedSignIn {
    /// Match the account and verified head that supplied a local selection.
    /// A cloned grant's copy of the head can lag the live account.
    pub(crate) async fn check_selection(
        &self,
        grant: &RemoteGrant,
        head: &TrustStatementHash,
    ) -> Result<(), HandlerError> {
        let session = self.session.lock().await;
        grant.check(&session)?;
        if session
            .remote
            .as_ref()
            .and_then(|remote| remote.head.as_ref())
            != Some(head)
        {
            return Err(refused());
        }
        Ok(())
    }

    /// No remote channel may use the installation's authority. Respect cancellation until
    /// submission. Finish a submitted statement even if the requesting window goes away.
    pub(crate) async fn forward(
        self: &Arc<Self>,
        origin: &CallOrigin,
        request: Request,
        cancellation: &CancellationToken,
    ) -> Result<ControlPlaneCallResponse, HandlerError> {
        self.require_local(origin)?;
        timeout(CALL_TIMEOUT, async {
            let grant = cancellation
                .run_until_cancelled(self.remote_grant())
                .await
                .ok_or(HandlerError::Canceled)?
                .ok_or_else(not_signed_in)?;
            if let Request::DeviceLinkCancel { input } = &request {
                // Even if the issuer cannot be reached, never sign for this link again.
                grant.links.cancel(&input.pairing_id)?;
            }
            let (calls, _) = cancellation
                .run_until_cancelled(self.verified_calls(&grant, false))
                .await
                .ok_or(HandlerError::Canceled)??;
            let cancel = cancellation.child_token();
            let _end = cancel.clone().drop_guard();
            let service = Arc::clone(self);
            let origin = origin.clone();
            self.finishing
                .spawn(async move {
                    Call {
                        service: &service,
                        origin,
                        grant,
                        calls,
                        cancel,
                    }
                    .run(request)
                    .await
                })
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
        })
        .await
        .map_err(|_elapsed| {
            call_failure(RelayOAuthError::ConnectionFailed(
                RelayConnectionFailedDetails {
                    reason: RelayConnectionFailureReason::TimedOut,
                },
            ))
        })?
    }
}

impl Call<'_> {
    async fn run(&self, request: Request) -> Result<ControlPlaneCallResponse, HandlerError> {
        self.check()?;
        match request {
            Request::DeviceLinkStart { input } => response(self.start(input).await?),
            Request::DeviceLinkRead { input } => response(self.comparison(input).await?),
            Request::DeviceLinkConfirm { input } => response(self.confirm(input).await?),
            Request::DeviceLinkCancel { input } => {
                response(self.send::<DeviceLinkCancel>(&input).await?)
            }
            Request::DeviceRename { input } => response(self.rename_device(input).await?),
            Request::DeviceRevoke { input } => response(self.revoke(input).await?),
            Request::DeviceForget { input } => {
                self.selected(&input.statement_head).await?;
                response(self.send::<DeviceForget>(&input).await?)
            }
            Request::DeviceStatementList { input } => {
                response(self.send::<DeviceStatementList>(&input).await?)
            }
            Request::DevicePushAddressUpdate { input } => {
                response(self.send::<DevicePushAddressUpdate>(&input).await?)
            }
            Request::MachineRename { input } => response(self.rename_machine(input).await?),
            Request::MachineRemove { input } => response(self.remove(input).await?),
            Request::MachineRemoteControlUpdate { input } => {
                // This computer's switch also has a durable local half. Only its
                // settings writer can change it, even for a local caller.
                if input.machine_id == self.grant.identity.machine_id {
                    return Err(call_failure(RelayOAuthError::Procedure(
                        RefusalCode::MachinePermissionDenied,
                    )));
                }
                self.selected(&input.statement_head).await?;
                response(
                    self.send::<MachineRemoteControlUpdate>(&MachineRemoteControlUpdateRequest {
                        machine_id: input.machine_id,
                        enabled: false,
                        expected_head: Some(input.statement_head),
                    })
                    .await?,
                )
            }
        }
    }

    pub(super) fn check(&self) -> Result<(), HandlerError> {
        if self.cancel.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        if self.grant.stop.is_cancelled() {
            return Err(not_signed_in());
        }
        Ok(())
    }

    pub(super) async fn selected(&self, head: &TrustStatementHash) -> Result<(), HandlerError> {
        self.service.check_selection(&self.grant, head).await?;
        self.check()
    }

    // A lease covers just this request. Never carry one back into the account lock:
    // signing out drains these leases under that lock.
    pub(super) async fn send<M: Method>(
        &self,
        input: &M::Params,
    ) -> Result<M::Result, HandlerError> {
        self.check()?;
        let _hold = self.grant.hold().ok_or_else(not_signed_in)?;
        self.grant
            .stop
            .run_until_cancelled(self.calls.call::<M>(input))
            .await
            .ok_or_else(not_signed_in)?
            .map_err(call_failure)
    }
}

pub(super) fn refused() -> HandlerError {
    call_failure(RelayOAuthError::Procedure(
        RefusalCode::DeviceStatementRefused,
    ))
}

fn response(reply: impl Serialize) -> Result<ControlPlaneCallResponse, HandlerError> {
    let value =
        serde_json::to_value(reply).map_err(|error| HandlerError::Internal(Box::new(error)))?;
    Ok(ControlPlaneCallResponse(AnyValue(value)))
}
