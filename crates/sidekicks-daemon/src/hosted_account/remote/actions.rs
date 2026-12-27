//! Construct only the statement selected by the person. Check the whole continuation
//! locally before posting, then keep exactly the signed change the account accepted.

use std::sync::Arc;

use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_client::transport::link::Link;
use sidekicks_contracts::device::{
    ConfirmLink, DeviceLinkConfirm, DeviceLinkConfirmRequest, DeviceRename, DeviceRenameRequest,
    DeviceRevoke, DeviceRevokeRequest, DeviceStatementApply, DeviceStatementApplyRequest,
    LinkRecipient, LinkStatement, RemoveMachine, RenameDevice, RenameMachine, RevokeDevice,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::registration::{
    MachineRemove, MachineRemoveRequest, MachineRename, MachineRenameRequest,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{
    ChainStatement, DeviceLinkedKind, DeviceRenamedKind, DeviceRevokedKind, IdentityPublicKey,
    MachineAddedKind, MachineIdentityKey, MachineRemovedKind, MachineRenamedKind, TrustStatement,
    TrustStatementHash, TrustStatementSignature, UnsignedDeviceLinkedStatement,
    UnsignedDeviceRenamedStatement, UnsignedDeviceRevokedStatement, UnsignedMachineAddedStatement,
    UnsignedMachineRemovedStatement, UnsignedMachineRenamedStatement,
};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use tokio::sync::broadcast::error::RecvError;

use super::RemoteGrant;
use super::call::{Call, refused};
use super::link::Proposal;
use crate::hosted_account::profile::{call_failure, not_signed_in};
use crate::hosted_account::statements::{sign, statement_time};

impl Call<'_> {
    pub(super) async fn rename_device(
        &self,
        input: RenameDevice,
    ) -> Result<EmptyPayload, HandlerError> {
        let unsigned = UnsignedDeviceRenamedStatement {
            kind: DeviceRenamedKind::Value,
            previous_hash: input.statement_head,
            issued_at: statement_time(&self.calls).ok_or_else(refused)?,
            device_id: input.device_id,
            name: input.name,
        };
        let signature = self.signature(&unsigned.previous_hash, &unsigned).await?;
        let statement = unsigned.sign(signature);
        self.publish::<DeviceRename>(
            statement.clone().into(),
            DeviceRenameRequest { statement },
            None,
        )
        .await
    }

    pub(super) async fn revoke(&self, input: RevokeDevice) -> Result<EmptyPayload, HandlerError> {
        let unsigned = UnsignedDeviceRevokedStatement {
            kind: DeviceRevokedKind::Value,
            previous_hash: input.statement_head,
            issued_at: statement_time(&self.calls).ok_or_else(refused)?,
            device_id: input.device_id,
        };
        let signature = self.signature(&unsigned.previous_hash, &unsigned).await?;
        let statement = unsigned.sign(signature);
        self.publish::<DeviceRevoke>(
            statement.clone().into(),
            DeviceRevokeRequest { statement },
            None,
        )
        .await
    }

    pub(super) async fn rename_machine(
        &self,
        input: RenameMachine,
    ) -> Result<EmptyPayload, HandlerError> {
        let unsigned = UnsignedMachineRenamedStatement {
            kind: MachineRenamedKind::Value,
            previous_hash: input.statement_head,
            issued_at: statement_time(&self.calls).ok_or_else(refused)?,
            machine_id: input.machine_id,
            name: input.name,
        };
        let signature = self.signature(&unsigned.previous_hash, &unsigned).await?;
        let statement = unsigned.sign(signature);
        self.publish::<MachineRename>(
            statement.clone().into(),
            MachineRenameRequest { statement },
            None,
        )
        .await
    }

    pub(super) async fn remove(&self, input: RemoveMachine) -> Result<EmptyPayload, HandlerError> {
        let unsigned = UnsignedMachineRemovedStatement {
            kind: MachineRemovedKind::Value,
            previous_hash: input.statement_head,
            issued_at: statement_time(&self.calls).ok_or_else(refused)?,
            machine_id: input.machine_id,
        };
        let signature = self.signature(&unsigned.previous_hash, &unsigned).await?;
        let statement = unsigned.sign(signature);
        self.publish::<MachineRemove>(
            statement.clone().into(),
            MachineRemoveRequest { statement },
            None,
        )
        .await
    }

    pub(super) async fn confirm(&self, choice: ConfirmLink) -> Result<EmptyPayload, HandlerError> {
        let checked = self
            .grant
            .links
            .proposal(&choice, self.service.services.clock.now())?;
        let issued_at = statement_time(&self.calls).ok_or_else(refused)?;
        let request = checked.request.clone();
        let (statement, change) = match request.recipient {
            LinkRecipient::Device { device_id } => {
                let unsigned = UnsignedDeviceLinkedStatement {
                    kind: DeviceLinkedKind::Value,
                    previous_hash: checked.head.clone(),
                    issued_at,
                    device_id,
                    identity_key: request.identity_key,
                    channel_key: request.channel_key,
                    name: request.name,
                    platform: request.platform,
                };
                let signature = self.signature(&unsigned.previous_hash, &unsigned).await?;
                let linked = unsigned.sign(signature);
                (
                    LinkStatement::Device(linked.clone()),
                    TrustStatement::from(linked),
                )
            }
            LinkRecipient::Machine { machine_id } => {
                let IdentityPublicKey::Ed25519 { public_key } = request.identity_key else {
                    return Err(refused());
                };
                let unsigned = UnsignedMachineAddedStatement {
                    kind: MachineAddedKind::Value,
                    previous_hash: Some(checked.head.clone()),
                    issued_at,
                    machine_id,
                    identity_key: MachineIdentityKey::Ed25519 { public_key },
                    channel_key: request.channel_key,
                    name: request.name,
                };
                let signature = self.signature(&checked.head, &unsigned).await?;
                let added = unsigned.sign(signature);
                (
                    LinkStatement::Machine(added.clone()),
                    TrustStatement::from(added),
                )
            }
        };
        self.publish::<DeviceLinkConfirm>(
            change,
            DeviceLinkConfirmRequest {
                pairing_id: choice.pairing_id,
                statement,
            },
            Some(checked),
        )
        .await
    }

    async fn signature(
        &self,
        head: &TrustStatementHash,
        statement: &impl ChainStatement,
    ) -> Result<TrustStatementSignature, HandlerError> {
        self.selected(head).await?;
        let MachineIdentityKey::Ed25519 { public_key } =
            self.service.registration_key(&self.grant).await?;
        self.check()?;
        sign(
            &self.service.services.identity,
            &self.grant.identity.machine_id,
            &public_key,
            statement,
        )
        .await
        .map_err(|reason| {
            DomainError::new(reason.message(), RefusalCode::DeviceStatementRefused).into()
        })
    }

    async fn publish<M: Method<Result = EmptyPayload>>(
        &self,
        change: TrustStatement,
        input: M::Params,
        confirm: Option<Arc<Proposal>>,
    ) -> Result<EmptyPayload, HandlerError> {
        let (mut session, trust) = self
            .service
            .device_trust(
                self.origin.clone(),
                vec![change.clone()],
                &self.cancel,
                |_, _| (),
            )
            .await?;
        self.grant.check(&session)?;
        if trust.suffix.statements.len() != 1 {
            return Err(refused());
        }
        let pair = session.credentials.as_mut().ok_or_else(not_signed_in)?;
        self.check()?;
        if let Some(choice) = confirm {
            self.grant
                .links
                .consume(&choice, self.service.services.clock.now())?;
        }
        // From this point the issuer may have committed even without an answer.
        // Never resend the action. A missed continuation is read on renewal.
        pair.trust_due = true;
        let result = match pair.calls.call::<M>(&input).await {
            Ok(receipt) => {
                if matches!(change, TrustStatement::DeviceRevoked { .. }) {
                    // No listeners means no other computer is connected right now.
                    let _subscribers = self
                        .grant
                        .revocations
                        .send(Arc::new(change))
                        .unwrap_or_default();
                }
                self.service
                    .keep_trust(&mut session, trust)
                    .await
                    .map(|_access| {
                        if let Some(pair) = &mut session.credentials {
                            pair.trust_due = false;
                        }
                        receipt
                    })
            }
            Err(error) => Err(call_failure(error)),
        };
        if result.is_err()
            && session
                .credentials
                .as_ref()
                .is_some_and(|pair| pair.trust_due)
            && !self.service.services.stop.is_cancelled()
        {
            self.service.retry_renewal(&mut session);
        }
        result
    }
}

impl RemoteGrant {
    /// Send each accepted revocation on this exact live link. A peer that missed
    /// a predecessor must catch up through the verified channel or account feed.
    pub(crate) fn follow_revocations(
        &self,
        rpc: &JsonRpcClient,
        link: &Link,
    ) -> impl Future<Output = ()> {
        let mut changes = self.revocations.subscribe();
        async move {
            while let Some(next) = self.stop.run_until_cancelled(changes.recv()).await {
                let change = match next {
                    Ok(change) => change,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                };
                let input = DeviceStatementApplyRequest {
                    statements: BoundedVec::new(vec![Arc::unwrap_or_clone(change)])
                        .expect("one statement fits the batch"),
                };
                if rpc
                    .call_on_link::<DeviceStatementApply>(&input, link)
                    .await
                    .is_err()
                {
                    tracing::debug!("A connected computer still needs the account's revocation");
                }
            }
        }
    }
}
