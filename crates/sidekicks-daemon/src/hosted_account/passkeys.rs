//! A local view of verified additions. Only the service selects the credential
//! for a removal, and only under the grant and chain head that supplied the view.

use std::sync::Arc;

use sidekicks_contracts::account::sign_in::{
    AccountPasskey, AccountPasskeyListResponse, AccountPasskeyRemoveRequest, AccountSelection,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust::chain::VerifiedChain;
use sidekicks_contracts::trust_statement::{
    AccountPasskeyRemovedKind, MachineIdentityKey, PasskeyId, TrustStatement, TrustStatementHash,
    UnsignedAccountPasskeyRemovedStatement,
};
use sidekicks_contracts::webauthn::credential::{
    WebAuthnCredentialRevoke, WebAuthnCredentialRevokeRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use tokio_util::sync::CancellationToken;

use super::profile::call_failure;
use super::statements::{sign, statement_time};
use super::{HostedSignIn, Session};

/// The active additions and the machine key verified against the same head.
pub(super) struct VerifiedPasskeys {
    head: TrustStatementHash,
    machine: MachineIdentityKey,
    entries: Vec<(PasskeyId, AccountPasskey)>,
}

impl VerifiedPasskeys {
    /// Use only the additions the common verifier found active, in signed order.
    pub(super) fn from_chain(
        mut trusted: VerifiedChain<'_>,
        statements: &[TrustStatement],
        machine: MachineIdentityKey,
    ) -> Self {
        trusted.passkeys.sort_unstable_by_key(|key| key.position);
        let entries = trusted
            .passkeys
            .into_iter()
            .map(|key| {
                (
                    key.passkey_id.clone(),
                    AccountPasskey {
                        addition: statement_hash(&statements[key.position]),
                        platform: key.platform.clone(),
                        added_at: key.added_at.clone(),
                        revoked_device: key.revoked_device.cloned(),
                    },
                )
            })
            .collect();
        Self {
            head: trusted.head_hash,
            machine,
            entries,
        }
    }
}

impl HostedSignIn {
    /// Read the latest verified passkeys. As for the account read, any token
    /// rotation must finish even when the window abandons the query.
    pub(crate) async fn list_passkeys(
        self: &Arc<Self>,
        selected: AccountSelection,
        cancellation: CancellationToken,
    ) -> Result<AccountPasskeyListResponse, HandlerError> {
        let account = Arc::clone(self);
        self.finishing
            .spawn(async move {
                let mut session = cancellation
                    .run_until_cancelled(account.session.lock())
                    .await
                    .ok_or(HandlerError::Canceled)?;
                let keys = account
                    .current_passkeys(&mut session, &selected, &cancellation)
                    .await?;
                Ok(AccountPasskeyListResponse {
                    head: keys.head,
                    passkeys: keys.entries.into_iter().map(|(_, entry)| entry).collect(),
                })
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    async fn current_passkeys(
        self: &Arc<Self>,
        session: &mut Session,
        selected: &AccountSelection,
        cancellation: &CancellationToken,
    ) -> Result<VerifiedPasskeys, HandlerError> {
        let origin = &selected.expected_relay_origin;
        let user = selected.expected_user_id;
        self.verify_grant(session, origin, user, cancellation)
            .await?;
        self.refresh_trust(session, origin, user, cancellation)
            .await
    }

    /// Refuse a changed selection before signing. A lost response must never
    /// submit the mutation again or make an unconfirmed statement durable.
    pub(crate) async fn remove_passkey(
        self: &Arc<Self>,
        request: AccountPasskeyRemoveRequest,
        cancellation: &CancellationToken,
    ) -> Result<EmptyPayload, HandlerError> {
        let mut session = self.session.lock().await;
        let keys = self
            .current_passkeys(&mut session, &request.account, cancellation)
            .await?;
        if keys.head != request.head {
            return Err(changed());
        }
        let (passkey_id, _) = keys
            .entries
            .into_iter()
            .find(|(_, entry)| entry.addition == request.addition)
            .ok_or_else(changed)?;
        let pair = session
            .credentials
            .as_mut()
            .expect("the selected grant is current");
        let statement = UnsignedAccountPasskeyRemovedStatement {
            kind: AccountPasskeyRemovedKind::Value,
            previous_hash: keys.head,
            issued_at: statement_time(&pair.calls).ok_or_else(changed)?,
            passkey_id,
        };
        let MachineIdentityKey::Ed25519 { public_key } = keys.machine;
        let signature = sign(
            &self.services.identity,
            &self.services.machines.local_machine().machine_id,
            &public_key,
            &statement,
        )
        .await
        .map_err(|reason| {
            DomainError::new(reason.message(), RefusalCode::DeviceStatementRefused)
        })?;
        if cancellation.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        // The relay also acknowledges an already absent key. Verify its actual
        // continuation under this same grant, even if the window has closed.
        pair.trust_due = true;
        let result = pair
            .calls
            .call::<WebAuthnCredentialRevoke>(&WebAuthnCredentialRevokeRequest::Statement(
                statement.sign(signature),
            ))
            .await;
        let confirmed = match result {
            Err(error) => Err(call_failure(error)),
            Ok(receipt) => {
                let account = &request.account;
                self.refresh_trust(
                    &mut session,
                    &account.expected_relay_origin,
                    account.expected_user_id,
                    &self.services.stop,
                )
                .await
                .and_then(|keys| {
                    if keys
                        .entries
                        .iter()
                        .any(|(_, entry)| entry.addition == request.addition)
                    {
                        Err(DomainError::new(
                            "Removal unconfirmed · Check the list",
                            RefusalCode::DeviceStatementRefused,
                        )
                        .into())
                    } else {
                        Ok(receipt)
                    }
                })
            }
        };
        // A missing reply can follow a successful removal. Retry only the read.
        if session
            .credentials
            .as_ref()
            .is_some_and(|pair| pair.trust_due)
            && !self.services.stop.is_cancelled()
        {
            self.retry_renewal(&mut session);
        }
        confirmed
    }
}

fn changed() -> HandlerError {
    DomainError::new(
        "The passkey list changed · Check it before removing a passkey",
        RefusalCode::DeviceStatementRefused,
    )
    .into()
}
