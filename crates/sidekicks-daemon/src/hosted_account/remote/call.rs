//! The local app can submit only a closed set of typed, account-scoped procedures.
//! Every caller shares the account's credential, deadline and proof owner.

use std::sync::Arc;

use sidekicks_contracts::device::{
    ControlPlaneCallRequest as Request, ControlPlaneCallResponse, DeviceForget, DeviceLinkCancel,
    DeviceLinkConfirm, DeviceLinkRedeem, DeviceLinkStart, DevicePushAddressUpdate, DeviceRename,
    DeviceRevoke, DeviceStatementList,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::registration::{
    MachineRemoteControlUpdate, MachineRemove, MachineRename,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::relay::{RelayConnectionFailedDetails, RelayConnectionFailureReason};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{HostedSignIn, SignedCalls};
use crate::hosted_account::oauth_client::{CALL_TIMEOUT, RelayOAuthError};
use crate::hosted_account::profile::{call_failure, not_signed_in};

impl HostedSignIn {
    /// No remote channel may use the local installation's authority. Respect
    /// cancellation until submission and never replay an uncertain mutation.
    pub(crate) async fn forward(
        self: &Arc<Self>,
        origin: &CallOrigin,
        request: Request,
        cancellation: &CancellationToken,
    ) -> Result<ControlPlaneCallResponse, HandlerError> {
        self.require_local(origin)?;
        if let Request::MachineRemoteControlUpdate { input: change } = &request {
            // This computer's own switch also has a durable local half. Only
            // its settings writer can change it, even for a local caller.
            if change.enabled {
                return Err(call_failure(RelayOAuthError::Procedure(
                    RefusalCode::MachineRemoteControlOnlyAtThisComputer,
                )));
            }
            if &change.machine_id == self.services.machines.machine_id() {
                return Err(call_failure(RelayOAuthError::Procedure(
                    RefusalCode::MachinePermissionDenied,
                )));
            }
        }
        timeout(CALL_TIMEOUT, async {
            let grant = cancellation
                .run_until_cancelled(self.remote_grant())
                .await
                .ok_or(HandlerError::Canceled)?
                .ok_or_else(not_signed_in)?;
            let (calls, _) = cancellation
                .run_until_cancelled(self.verified_calls(&grant, false))
                .await
                .ok_or(HandlerError::Canceled)??;
            if cancellation.is_cancelled() {
                return Err(HandlerError::Canceled);
            }
            let _hold = grant.hold().ok_or_else(not_signed_in)?;
            let answer = grant.stop.run_until_cancelled(calls.forward(request)).await;
            answer.ok_or_else(not_signed_in)?
        })
        .await
        .map_err(|_| {
            call_failure(RelayOAuthError::ConnectionFailed(
                RelayConnectionFailedDetails {
                    reason: RelayConnectionFailureReason::TimedOut,
                },
            ))
        })?
    }
}

impl SignedCalls {
    async fn forward(&self, request: Request) -> Result<ControlPlaneCallResponse, HandlerError> {
        match request {
            Request::DeviceLinkStart { input } => {
                self.send_for_window::<DeviceLinkStart>(input).await
            }
            Request::DeviceLinkRedeem { input } => {
                self.send_for_window::<DeviceLinkRedeem>(input).await
            }
            Request::DeviceLinkConfirm { input } => {
                self.send_for_window::<DeviceLinkConfirm>(input).await
            }
            Request::DeviceLinkCancel { input } => {
                self.send_for_window::<DeviceLinkCancel>(input).await
            }
            Request::DeviceRename { input } => self.send_for_window::<DeviceRename>(input).await,
            Request::DeviceRevoke { input } => self.send_for_window::<DeviceRevoke>(input).await,
            Request::DeviceForget { input } => self.send_for_window::<DeviceForget>(input).await,
            Request::DeviceStatementList { input } => {
                self.send_for_window::<DeviceStatementList>(input).await
            }
            Request::DevicePushAddressUpdate { input } => {
                self.send_for_window::<DevicePushAddressUpdate>(input).await
            }
            Request::MachineRename { input } => self.send_for_window::<MachineRename>(input).await,
            Request::MachineRemove { input } => self.send_for_window::<MachineRemove>(input).await,
            Request::MachineRemoteControlUpdate { input } => {
                self.send_for_window::<MachineRemoteControlUpdate>(input)
                    .await
            }
        }
    }

    async fn send_for_window<M: Method>(
        &self,
        input: M::Params,
    ) -> Result<ControlPlaneCallResponse, HandlerError> {
        let reply = self.call::<M>(&input).await.map_err(call_failure)?;
        let value =
            serde_json::to_value(reply).map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(ControlPlaneCallResponse(AnyValue(value)))
    }
}
