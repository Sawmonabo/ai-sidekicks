//! Verify the account's first passkey or the assertion admitting this machine before saving a grant.

use std::borrow::Cow;
use std::collections::BTreeSet;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::account::methods::{
    AccountChainOpen, AccountChainOpenRequest, AccountRead, AccountReadResponse,
};
use sidekicks_contracts::account::oauth::{
    OAuthAuthorizationCodeRequest, OAuthAuthorizationCodeResponse, OAuthFirstPasskey,
    OAuthPushedAuthorizationRequest,
};
use sidekicks_contracts::account::sign_in::{
    AccountSignInFailureReason as Failure, AccountSignOutCause,
};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::device::{DeviceStatementList, DeviceStatementListRequest};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust::canonical::{bound_challenge, canonical_bytes, statement_hash};
use sidekicks_contracts::trust::chain::{EndedKey, check_chain, passkey_checks};
use sidekicks_contracts::trust::passkey::{AuthenticationCheck, CredentialCheck};
use sidekicks_contracts::trust_statement::{
    AccountPasskeyAddedKind, ChainStatement, ChannelPublicKey, MachineAddedKind,
    MachineAddedStatement, MachineIdentityKey, TrustStatement, TrustStatementSignature,
    UnsignedAccountPasskeyAddedStatement, UnsignedMachineAddedStatement,
};
use sidekicks_contracts::webauthn::ceremony::{AuthenticationResponse, PublicKeyCredentialType};
use sidekicks_contracts::wire::base64::{Base64Array, Base64Text};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_store::machine::identity_key::{IdentityKeyError, MachineIdentity};
use sidekicks_store::machine::registry::trust::{TrustReadError, TrustedSuffix};

use super::HostedSignInStart;
use super::credential_provider::SignedCalls;
use super::oauth_client::RelayOAuthError;
use super::passkeys::VerifiedPasskeys;
use crate::passkey_check::verify_passkey;

/// Verify the signed user before opening the chain. The first machine supplies
/// its own opening. Every other grant must continue the retained history.
pub(super) async fn verify_sign_in(
    services: &HostedSignInStart,
    calls: &SignedCalls,
    origin: &SiteOrigin,
    request: &OAuthPushedAuthorizationRequest,
    grant: &OAuthAuthorizationCodeRequest,
    reply: &OAuthAuthorizationCodeResponse,
) -> Result<(AccountReadResponse, TrustedSuffix), Failure> {
    let user = calls
        .call::<AccountRead>(&EmptyPayload {})
        .await
        .map_err(|error| error.reason())?;
    if user.user_id != reply.sidekicks_user_id {
        return Err(Failure::Refused);
    }
    let identity = &services.identity;
    let relying_party = calls.client.relay.host_str().ok_or(Failure::Refused)?;
    let origins = [calls.client.relay.origin().ascii_serialization()];
    let identity_key = MachineIdentityKey::Ed25519 {
        public_key: request.identity_key.clone(),
    };
    let channel_key = ChannelPublicKey::X25519 {
        public_key: request.channel_key.clone(),
    };
    let opening = match (
        &reply.sidekicks_first_passkey,
        &reply.sidekicks_machine_added,
    ) {
        (None, None) => None,
        (Some(_), Some(_)) => return Err(Failure::Refused),
        (Some(first), None) => {
            check_first_passkey(first, grant, relying_party, &origins).await?;
            let issued_at = statement_time(calls).ok_or(Failure::Refused)?;
            let machine = UnsignedMachineAddedStatement {
                kind: MachineAddedKind::Value,
                previous_hash: None,
                issued_at: issued_at.clone(),
                machine_id: request.machine_id.clone(),
                identity_key,
                channel_key,
                name: request.machine_name.clone(),
            };
            let signature = sign(
                identity,
                &request.machine_id,
                &request.identity_key,
                &machine,
            )
            .await?;
            let machine_added = machine.sign(signature);
            let passkey = UnsignedAccountPasskeyAddedStatement {
                kind: AccountPasskeyAddedKind::Value,
                previous_hash: statement_hash(&machine_added),
                issued_at,
                passkey_id: first.passkey_id.clone(),
                public_key: first.public_key.clone(),
                platform: first
                    .provider_name
                    .clone()
                    .unwrap_or_else(|| first.browser.clone()),
            };
            let signature = sign(
                identity,
                &request.machine_id,
                &request.identity_key,
                &passkey,
            )
            .await?;
            Some(AccountChainOpenRequest {
                machine_added,
                passkey_added: passkey.sign(signature),
            })
        }
        (None, Some(added)) => {
            if added.machine_id != request.machine_id
                || added.identity_key != identity_key
                || added.channel_key != channel_key
                || !matches!(
                    added.signatures.as_slice(),
                    [TrustStatementSignature::Passkey { .. }]
                )
            {
                return Err(Failure::PasskeyNotVerified);
            }
            None
        }
    };
    let VerifiedTrust { suffix, ended, .. } = verify_trust(
        services,
        calls,
        origin,
        user.user_id,
        opening,
        reply.sidekicks_machine_added.as_ref(),
    )
    .await
    .map_err(|error| match error {
        TrustError::Relay(error) => error.reason(),
        TrustError::Invalid => Failure::PasskeyNotVerified,
        TrustError::Identity(IdentityKeyError::Lost | IdentityKeyError::Changed) => {
            Failure::MachineKeyChanged
        }
        TrustError::Identity(_) | TrustError::History(_) => Failure::CredentialStoreUnavailable,
    })?;
    if ended.is_some() {
        return Err(Failure::MachineKeyChanged);
    }
    Ok((user, suffix))
}

/// Why this machine could not continue its verified account history.
#[derive(Debug, thiserror::Error)]
pub(super) enum TrustError {
    /// The issuer could not supply the continuation.
    #[error(transparent)]
    Relay(#[from] RelayOAuthError),
    /// This machine's pinned keys were unavailable.
    #[error(transparent)]
    Identity(#[from] IdentityKeyError),
    /// Reading the retained prefix failed.
    #[error(transparent)]
    History(#[from] TrustReadError),
    /// A link, signature or enrollment failed verification.
    #[error("the account's statement history did not verify")]
    Invalid,
}

/// One walk supplies the durable changes, this machine's status and active passkeys.
pub(super) struct VerifiedTrust {
    /// Only the new statements, for the conditional append.
    pub(super) suffix: TrustedSuffix,
    /// Whether the account ended this machine's key.
    pub(super) ended: Option<AccountSignOutCause>,
    /// Active passkeys at this same head.
    pub(super) passkeys: VerifiedPasskeys,
}

/// Check the entire history against the pinned issuer, current keys and any
/// addition the sign-in approved. Refuse forks and invalid proof. A verified change
/// that ends this machine's own key belongs in history even as its sign-in ends.
pub(super) async fn verify_trust(
    services: &HostedSignInStart,
    calls: &SignedCalls,
    origin: &SiteOrigin,
    user_id: UserId,
    opening: Option<AccountChainOpenRequest>,
    added: Option<&MachineAddedStatement>,
) -> Result<VerifiedTrust, TrustError> {
    if calls.client.relay.origin().ascii_serialization() != origin.as_str() {
        return Err(TrustError::Invalid);
    }
    let relying_party = calls.client.relay.host_str().ok_or(TrustError::Invalid)?;
    let origins = [origin.as_str().to_owned()];
    let mut statements = services.machines.read_trust(origin, user_id).await?;
    let retained = statements.len();
    let after = statements.last().map(statement_hash);
    if let Some(opening) = opening {
        if !statements.is_empty() {
            return Err(TrustError::Invalid);
        }
        calls.call::<AccountChainOpen>(&opening).await?;
        statements.extend([
            TrustStatement::from(opening.machine_added),
            opening.passkey_added.into(),
        ]);
    } else {
        let newer = calls
            .call::<DeviceStatementList>(&DeviceStatementListRequest {
                after: after.clone(),
            })
            .await?;
        statements.extend(newer.statements);
    }
    let mut verified = BTreeSet::new();
    for signature in passkey_checks(&statements, relying_party, &origins) {
        check_assertion(&signature.check)
            .await
            .map_err(|_refused| TrustError::Invalid)?;
        verified.insert(signature.place);
    }
    let trusted = check_chain(&statements, &verified).map_err(|_broken| TrustError::Invalid)?;
    let machine_id = &services.machines.local_machine().machine_id;
    let latest = trusted
        .latest_machine_added
        .get(machine_id)
        .ok_or(TrustError::Invalid)?;
    if let Some(added) = added
        && latest.statement != &TrustStatement::from(added.clone())
    {
        return Err(TrustError::Invalid);
    }
    let keys = services.identity.key().await?;
    let active = trusted
        .machines
        .iter()
        .find(|machine| machine.machine_id == machine_id);
    let ended = match active {
        Some(machine)
            if machine.identity_key == &keys.identity_key
                && machine.channel_key == &keys.channel_key =>
        {
            None
        }
        _ if after.is_none()
            || !trusted.ended_keys.iter().any(
                |key| matches!(key, EndedKey::Machine(ended) if *ended == &keys.identity_key),
            ) =>
        {
            return Err(TrustError::Invalid);
        }
        Some(_) => Some(AccountSignOutCause::MachineKeyChanged),
        None => Some(AccountSignOutCause::MachineRemoved),
    };
    let passkeys = VerifiedPasskeys::from_chain(trusted, &statements, keys.identity_key);
    Ok(VerifiedTrust {
        suffix: TrustedSuffix {
            after,
            statements: statements.split_off(retained),
        },
        ended,
        passkeys,
    })
}

async fn check_first_passkey(
    first: &OAuthFirstPasskey,
    grant: &OAuthAuthorizationCodeRequest,
    relying_party: &str,
    origins: &[String],
) -> Result<(), Failure> {
    let challenge = bound_challenge(
        &first.challenge_nonce.decode(),
        &Sha256::digest(grant.code_verifier.as_str()),
    );
    let response = AuthenticationResponse {
        id: first.passkey_id.clone(),
        raw_id: first.passkey_id.clone(),
        response: first.assertion.clone(),
        authenticator_attachment: None,
        client_extension_results: JsonRecord::default(),
        credential_type: PublicKeyCredentialType::Value,
    };
    check_assertion(&AuthenticationCheck {
        response: Cow::Owned(response),
        expected_challenge: Cow::Borrowed(challenge.as_str()),
        expected_origin: origins,
        expected_rp_id: relying_party,
        credential: CredentialCheck {
            id: first.passkey_id.as_str(),
            public_key: first.public_key.cose_key.as_str(),
            counter: 0,
        },
        require_user_verification: true,
    })
    .await
}

async fn check_assertion(check: &AuthenticationCheck<'_>) -> Result<(), Failure> {
    match verify_passkey(check).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Failure::PasskeyNotVerified),
        Err(error) => {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "the sign-in assertion could not be checked"
            );
            Err(Failure::PasskeyNotVerified)
        }
    }
}

/// Use the issuing relay's adjusted clock for every locally signed statement.
pub(super) fn statement_time(calls: &SignedCalls) -> Option<WireInstant> {
    jiff::Timestamp::try_from(calls.client.issued_at())
        .ok()
        .and_then(WireInstant::from_timestamp)
}

/// Sign with the same machine key the verified operation selected. Refuse a
/// replacement or an inaccessible credential before publishing the statement.
pub(super) async fn sign<S: ChainStatement>(
    identity: &MachineIdentity,
    machine_id: &MachineId,
    expected_key: &Base64Array<32>,
    statement: &S,
) -> Result<TrustStatementSignature, Failure> {
    let (signature, MachineIdentityKey::Ed25519 { public_key }) = identity
        .sign(canonical_bytes(statement).as_bytes())
        .await
        .map_err(|_error| Failure::CredentialStoreUnavailable)?;
    if &public_key != expected_key {
        return Err(Failure::MachineKeyChanged);
    }
    Ok(TrustStatementSignature::Machine {
        machine_id: machine_id.clone(),
        signature: Base64Text::encode(&signature.to_bytes())
            .expect("an Ed25519 signature fits a statement"),
    })
}
