//! Verify the account's first passkey or the assertion admitting this machine before saving a grant.

use std::borrow::Cow;
use std::collections::BTreeSet;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::account::methods::{AccountChainOpen, AccountChainOpenRequest};
use sidekicks_contracts::account::oauth::{
    OAuthAuthorizationCodeRequest, OAuthAuthorizationCodeResponse, OAuthFirstPasskey,
    OAuthPushedAuthorizationRequest,
};
use sidekicks_contracts::account::sign_in::AccountSignInFailureReason as Failure;
use sidekicks_contracts::device::{DeviceStatementList, DeviceStatementListRequest};
use sidekicks_contracts::trust::canonical::{bound_challenge, canonical_bytes, statement_hash};
use sidekicks_contracts::trust::chain::{check_chain, passkey_checks};
use sidekicks_contracts::trust::passkey::{AuthenticationCheck, CredentialCheck};
use sidekicks_contracts::trust_statement::{
    AccountPasskeyAddedKind, ChainStatement, ChannelPublicKey, MachineAddedKind,
    MachineIdentityKey, TrustStatement, TrustStatementSignature,
    UnsignedAccountPasskeyAddedStatement, UnsignedMachineAddedStatement,
};
use sidekicks_contracts::webauthn::ceremony::{AuthenticationResponse, PublicKeyCredentialType};
use sidekicks_contracts::wire::base64::Base64Text;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_store::machine::identity_key::MachineIdentity;

use super::credential_provider::SignedCalls;
use crate::passkey_check::verify_passkey;

/// A known machine needs no change to the chain. Both forms of admission require local proof.
pub(super) async fn verify_sign_in(
    calls: &SignedCalls,
    identity: &MachineIdentity,
    request: &OAuthPushedAuthorizationRequest,
    grant: &OAuthAuthorizationCodeRequest,
    reply: &OAuthAuthorizationCodeResponse,
) -> Result<(), Failure> {
    let relying_party = calls.client.relay.host_str().ok_or(Failure::Refused)?;
    let origins = [calls.client.relay.origin().ascii_serialization()];
    let identity_key = MachineIdentityKey::Ed25519 {
        public_key: request.identity_key.clone(),
    };
    let channel_key = ChannelPublicKey::X25519 {
        public_key: request.channel_key.clone(),
    };
    match (
        &reply.sidekicks_first_passkey,
        &reply.sidekicks_machine_added,
    ) {
        (None, None) => Ok(()),
        (Some(_), Some(_)) => Err(Failure::Refused),
        (Some(first), None) => {
            check_first_passkey(first, grant, relying_party, &origins).await?;
            let issued_at = jiff::Timestamp::try_from(calls.client.issued_at())
                .ok()
                .and_then(WireInstant::from_timestamp)
                .ok_or(Failure::Refused)?;
            let machine = UnsignedMachineAddedStatement {
                kind: MachineAddedKind::Value,
                previous_hash: None,
                issued_at: issued_at.clone(),
                machine_id: request.machine_id.clone(),
                identity_key,
                channel_key,
                name: request.machine_name.clone(),
            };
            let signature = sign(identity, request, &machine).await?;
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
            let signature = sign(identity, request, &passkey).await?;
            calls
                .call::<AccountChainOpen>(&AccountChainOpenRequest {
                    machine_added,
                    passkey_added: passkey.sign(signature),
                })
                .await
                .map_err(|error| error.reason())?;
            Ok(())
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
            let chain = calls
                .call::<DeviceStatementList>(&DeviceStatementListRequest { after: None })
                .await
                .map_err(|error| error.reason())?;
            let mut verified = BTreeSet::new();
            for signature in passkey_checks(&chain.statements, relying_party, &origins) {
                check_assertion(&signature.check).await?;
                verified.insert(signature.place);
            }
            let trusted = check_chain(&chain.statements, &verified)
                .map_err(|_error| Failure::PasskeyNotVerified)?;
            let latest = trusted
                .latest_machine_added
                .get(&request.machine_id)
                .ok_or(Failure::PasskeyNotVerified)?;
            if latest.statement != &TrustStatement::from(added.clone())
                || !trusted.machines.iter().any(|machine| {
                    machine.machine_id == &request.machine_id
                        && machine.identity_key == &identity_key
                        && machine.channel_key == &channel_key
                })
            {
                return Err(Failure::PasskeyNotVerified);
            }
            Ok(())
        }
    }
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

async fn sign<S: ChainStatement>(
    identity: &MachineIdentity,
    request: &OAuthPushedAuthorizationRequest,
    statement: &S,
) -> Result<TrustStatementSignature, Failure> {
    let (signature, MachineIdentityKey::Ed25519 { public_key }) = identity
        .sign(canonical_bytes(statement).as_bytes())
        .await
        .map_err(|_error| Failure::CredentialStoreUnavailable)?;
    if public_key != request.identity_key {
        return Err(Failure::MachineKeyChanged);
    }
    Ok(TrustStatementSignature::Machine {
        machine_id: request.machine_id.clone(),
        signature: Base64Text::encode(&signature.to_bytes())
            .expect("an Ed25519 signature fits a statement"),
    })
}
