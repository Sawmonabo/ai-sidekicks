//! A machine only accepts a continuation of the signed-in account's retained history.
//! Both operations work offline and leave sign-in, enrollment and transport independent.

use std::sync::Arc;

use sidekicks_contracts::device::{
    DeviceStatementApplyRequest, DeviceTrustedListResponse, TrustedDevice,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust::chain::VerifiedChain;
use sidekicks_contracts::trust_statement::{ChannelPublicKey, TrustStatement};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use tokio::sync::MutexGuard;
use tokio_util::sync::CancellationToken;

use super::profile::not_signed_in;
use super::statements::{TrustError, TrustSource, VerifiedTrust, verify_trust};
use super::{HostedSignIn, Session};

impl HostedSignIn {
    /// List this machine's verified links and revocations. Refuse an unknown caller,
    /// changed account or unverified history.
    pub(crate) async fn trusted_devices(
        self: &Arc<Self>,
        caller: CallOrigin,
        cancellation: CancellationToken,
    ) -> Result<DeviceTrustedListResponse, HandlerError> {
        let (_session, trust) = self
            .device_trust(caller, Vec::new(), &cancellation, device_rows)
            .await?;
        if trust.ended.is_some() {
            return Err(not_signed_in());
        }
        Ok(trust.view)
    }

    /// Apply the entire verified continuation or none of it. A device must have
    /// been admitted before this batch. An identical replay changes nothing.
    pub(crate) async fn apply_statements(
        self: &Arc<Self>,
        caller: CallOrigin,
        request: DeviceStatementApplyRequest,
        cancellation: &CancellationToken,
    ) -> Result<EmptyPayload, HandlerError> {
        let (mut session, trust) = self
            .device_trust(
                caller,
                request.statements.into_vec(),
                cancellation,
                |_, _| (),
            )
            .await?;
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        // A valid removal ends access but still acknowledges the committed change.
        let _access = self.keep_trust(&mut session, trust).await?;
        Ok(EmptyPayload {})
    }

    pub(super) async fn device_trust<T>(
        &self,
        caller: CallOrigin,
        updates: Vec<TrustStatement>,
        cancellation: &CancellationToken,
        project: impl FnOnce(VerifiedChain<'_>, &[TrustStatement]) -> T,
    ) -> Result<(MutexGuard<'_, Session>, VerifiedTrust<T>), HandlerError> {
        let (origin, user) = self.selected_account()?;
        let read = async {
            let session = self.session.lock().await;
            let client = session.selected_client(&origin, user)?;
            let trust = verify_trust(
                &self.services,
                &origin,
                user,
                TrustSource::Retained {
                    client,
                    caller,
                    updates,
                },
                |chain, statements, _| project(chain, statements),
            )
            .await
            .map_err(refusal)?;
            Ok((session, trust))
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(HandlerError::Canceled),
            () = self.services.stop.cancelled() => Err(HandlerError::Canceled),
            result = read => result,
        }
    }
}

/// Read only the already retained, verified prefix. A batch cannot admit its own
/// sender. It can revoke that sender or replace a computer's key for the next call.
pub(super) fn trusted_caller(
    caller: &CallOrigin,
    machine: &MachineId,
    retained: &[TrustStatement],
) -> bool {
    match caller {
        CallOrigin::Local(Some(local)) => local.as_str() == machine.as_str(),
        CallOrigin::Local(None) => false,
        CallOrigin::ForwardedDevice {
            device_id: id,
            channel_key,
        } => retained
            .iter()
            .rev()
            .find_map(|entry| match entry {
                TrustStatement::DeviceLinked {
                    device_id,
                    channel_key: ChannelPublicKey::X25519 { public_key },
                    ..
                } => (id == device_id).then(|| public_key.as_bytes() == channel_key),
                TrustStatement::DeviceRevoked { device_id, .. } => {
                    (id == device_id).then_some(false)
                }
                TrustStatement::DeviceRenamed { .. }
                | TrustStatement::AccountPasskeyAdded { .. }
                | TrustStatement::AccountPasskeyRemoved { .. }
                | TrustStatement::MachineAdded { .. }
                | TrustStatement::MachineRenamed { .. }
                | TrustStatement::MachineRemoved { .. } => None,
            })
            .unwrap_or(false),
        CallOrigin::ForwardedMachine {
            machine_id: id,
            channel_key,
            ..
        } => retained
            .iter()
            .rev()
            .find_map(|entry| match entry {
                TrustStatement::MachineAdded {
                    machine_id,
                    channel_key: ChannelPublicKey::X25519 { public_key },
                    ..
                } => (id == machine_id).then(|| public_key.as_bytes() == channel_key),
                TrustStatement::MachineRemoved { machine_id, .. } => {
                    (id == machine_id).then_some(false)
                }
                TrustStatement::MachineRenamed { .. }
                | TrustStatement::AccountPasskeyAdded { .. }
                | TrustStatement::AccountPasskeyRemoved { .. }
                | TrustStatement::DeviceLinked { .. }
                | TrustStatement::DeviceRenamed { .. }
                | TrustStatement::DeviceRevoked { .. } => None,
            })
            .unwrap_or(false),
    }
}

fn device_rows(
    trusted: VerifiedChain<'_>,
    statements: &[TrustStatement],
) -> DeviceTrustedListResponse {
    let active = trusted.devices.into_iter().map(|device| (device, None));
    let revoked = trusted
        .revoked_devices
        .into_iter()
        .map(|entry| (entry.device, Some(entry.revoked_at.clone())));
    let mut devices: Vec<_> = active
        .chain(revoked)
        .map(|(device, revoked_at)| TrustedDevice {
            device_id: device.device_id.clone(),
            name: device.name.clone(),
            platform: device.platform.clone(),
            identity_key: device.identity_key.clone(),
            channel_key: device.channel_key.clone(),
            trusted_by: statement_hash(&statements[device.position]),
            revoked_at,
        })
        .collect();
    devices.sort_by(|left, right| left.device_id.cmp(&right.device_id));
    DeviceTrustedListResponse {
        statement_head: trusted.head_hash,
        devices,
    }
}

fn refusal(error: TrustError) -> HandlerError {
    match error {
        TrustError::Caller => DomainError::new(
            "This device is not linked to the account",
            RefusalCode::AuthCallerRefused,
        )
        .into(),
        TrustError::Invalid => DomainError::new(
            "Couldn't verify the account's device history",
            RefusalCode::DeviceStatementRefused,
        )
        .into(),
        TrustError::Identity(_) | TrustError::History(_) | TrustError::Relay(_) => {
            HandlerError::Internal(Box::new(error))
        }
    }
}
