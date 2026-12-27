//! A settings handoff can only name the authenticated device. Outbound pushes
//! run in the current grant and use its signed control-plane transport.

use std::sync::Arc;

use sidekicks_contracts::attention::PushNotice;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::device::DeviceNotificationSettingsUpdateRequest;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::push::DevicePushSend;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_session::attention::service::AttentionService;
use sidekicks_session::attention::service::push::DevicePush;
use tokio_util::sync::CancellationToken;

use super::{HostedSignIn, RemoteGrant, not_signed_in};

mod seal;

impl HostedSignIn {
    /// Persist only this link's settings and serialize the write with account
    /// changes and revocations. Refuse local callers and forwarded machines.
    pub(crate) async fn notification_settings(
        &self,
        attention: &AttentionService,
        caller: CallOrigin,
        request: DeviceNotificationSettingsUpdateRequest,
        cancellation: &CancellationToken,
    ) -> Result<EmptyPayload, HandlerError> {
        let CallOrigin::ForwardedDevice { device_id, .. } = &caller else {
            return Err(not_linked());
        };
        let device_id = device_id.clone();
        let (session, trust) = self
            .device_trust(caller, Vec::new(), cancellation, |chain, statements| {
                chain
                    .devices
                    .iter()
                    .find(|device| device.device_id == &device_id)
                    .map(|device| statement_hash(&statements[device.position]))
            })
            .await?;
        if trust.ended.is_some() {
            return Err(not_signed_in());
        }
        let grant = session.remote.as_ref().ok_or_else(not_signed_in)?;
        let link = trust.view.ok_or_else(not_linked)?;
        if cancellation.is_cancelled() || grant.stop.is_cancelled() || grant.displaced() {
            return Err(HandlerError::Canceled);
        }
        attention
            .set_device_notifications(&grant.identity, &device_id, &link, &request)
            .await?;
        Ok(EmptyPayload {})
    }

    /// Deliver once, provided the verified recipient still has no live gateway.
    /// Neither a refusal nor an invalid subscription produces a receipt.
    pub(crate) async fn send_push(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        mut push: DevicePush,
    ) -> bool {
        let id = PeerId::Device {
            device_id: push.device_id.clone(),
        };
        {
            // On restart the verified feed may publish after the first attention
            // change. Keep that decision until a real snapshot or cancellation.
            let mut peers = grant.peers();
            let Ok(current) = peers.wait_for(|view| !view.is_empty()).await else {
                return false;
            };
            if !current.contains_key(&id)
                || grant.displaced()
                || grant.relay_devices.has_gateway(&id)
            {
                return false;
            }
            if let PushNotice::Show {
                machine_name,
                machine_id,
                ..
            } = &mut push.notice
            {
                let here = PeerId::Machine {
                    machine_id: machine_id.clone(),
                };
                let Some(machine) = current.get(&here) else {
                    return false;
                };
                if current
                    .keys()
                    .any(|peer| matches!(peer, PeerId::Machine { .. }) && peer != &here)
                {
                    *machine_name = NonEmptyText::new(machine.name().to_owned());
                }
            }
        }
        let Some(request) = seal::request(push) else {
            return false;
        };
        if self
            .signed_call::<DevicePushSend>(grant, request)
            .await
            .is_err()
        {
            tracing::debug!("The push service did not confirm delivery");
            return false;
        }
        true
    }
}

fn not_linked() -> HandlerError {
    DomainError::new(
        "Only a linked device can send its notification settings",
        RefusalCode::AuthCallerRefused,
    )
    .into()
}
