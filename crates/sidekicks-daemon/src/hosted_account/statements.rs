//! Verify the account's opening or a continuation of this machine's retained trust.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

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
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::device::history::{DeviceLinks, device_links};
use sidekicks_contracts::device::link::proof::{first_peer, machine_link};
use sidekicks_contracts::device::{
    DeviceLinkRedeemRequest, DeviceLinkRedeemResponse, DeviceStatementList,
    DeviceStatementListRequest, LinkStatement, MachineKeyReplacement, TrustedMachineKey,
};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust::canonical::{bound_challenge, canonical_bytes, statement_hash};
use sidekicks_contracts::trust::chain::{EndedKey, VerifiedChain, check_chain, passkey_checks};
use sidekicks_contracts::trust::passkey::{AuthenticationCheck, CredentialCheck};
use sidekicks_contracts::trust_statement::{
    AccountPasskeyAddedKind, ChainStatement, ChannelPublicKey, IdentityPublicKey, MachineAddedKind,
    MachineAddedStatement, MachineIdentityKey, TrustStatement, TrustStatementHash,
    TrustStatementSignature, UnsignedAccountPasskeyAddedStatement, UnsignedMachineAddedStatement,
};
use sidekicks_contracts::webauthn::ceremony::{AuthenticationResponse, PublicKeyCredentialType};
use sidekicks_contracts::wire::base64::{Base64Array, Base64Text};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_ipc::registry::CallOrigin;
use sidekicks_store::machine::identity_key::{IdentityKeyError, MachineIdentity, Rejoin};
use sidekicks_store::machine::registry::trust::{PriorEnrollment, TrustReadError, TrustedSuffix};

use super::HostedSignInStart;
use super::credential_provider::SignedCalls;
use super::oauth_client::{RelayOAuthClient, RelayOAuthError};
use crate::passkey_check::verify_passkey;
use crate::remote::channel::Peer;

/// Verify the signed user before opening the chain. The first machine supplies
/// its own opening. Every other grant must continue the retained history.
pub(super) async fn verify_sign_in(
    services: &HostedSignInStart,
    calls: &SignedCalls,
    origin: &SiteOrigin,
    request: &OAuthPushedAuthorizationRequest,
    grant: &OAuthAuthorizationCodeRequest,
    reply: &OAuthAuthorizationCodeResponse,
    rejoin: Option<&Rejoin>,
) -> Result<(AccountReadResponse, VerifiedTrust<()>), Failure> {
    let user = sign_in_user(calls, reply.sidekicks_user_id).await?;
    if let Some(rejoin) = rejoin {
        if reply.sidekicks_first_passkey.is_some()
            || reply.sidekicks_machine_added.is_some()
            || request.previous_enrollment.as_ref()
                != rejoin
                    .previous
                    .retained
                    .as_ref()
                    .map(|record| &record.addition)
            || request.earlier_proposals != rejoin.earlier_proposals()
        {
            return Err(Failure::Refused);
        }
        return verify_enrollment(
            services,
            origin,
            user,
            TrustSource::Recovery { calls, rejoin },
        )
        .await;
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
    verify_enrollment(
        services,
        origin,
        user,
        TrustSource::Account {
            calls,
            opening: opening.as_ref(),
            added: reply.sidekicks_machine_added.as_ref(),
        },
    )
    .await
}

/// The receipt and the exact comparison the recipient displayed for that proposal.
#[derive(Clone, Copy)]
pub(super) struct ClaimedLink<'a> {
    pub(super) statement: &'a LinkStatement,
    pub(super) proposal: &'a DeviceLinkRedeemRequest,
    pub(super) comparison: &'a DeviceLinkRedeemResponse,
    pub(super) rejoin: Option<&'a Rejoin>,
}

/// A device link needs a signed account read and the exact comparison that admitted this key.
pub(super) async fn verify_link(
    services: &HostedSignInStart,
    calls: &SignedCalls,
    origin: &SiteOrigin,
    user_id: UserId,
    claim: ClaimedLink<'_>,
) -> Result<(AccountReadResponse, VerifiedTrust<()>), Failure> {
    let user = sign_in_user(calls, user_id).await?;
    verify_enrollment(services, origin, user, TrustSource::Link { calls, claim }).await
}

async fn sign_in_user(
    calls: &SignedCalls,
    expected: UserId,
) -> Result<AccountReadResponse, Failure> {
    let user = calls
        .call::<AccountRead>(&EmptyPayload {})
        .await
        .map_err(|error| error.reason())?;
    if user.user_id != expected {
        return Err(Failure::Refused);
    }
    Ok(user)
}

async fn verify_enrollment(
    services: &HostedSignInStart,
    origin: &SiteOrigin,
    user: AccountReadResponse,
    source: TrustSource<'_>,
) -> Result<(AccountReadResponse, VerifiedTrust<()>), Failure> {
    let linked = matches!(
        &source,
        TrustSource::Link { .. } | TrustSource::Recovery { .. }
    );
    let trust = verify_trust(services, origin, user.user_id, source, |_, _, _| ())
        .await
        .map_err(|error| match error {
            TrustError::Relay(error) => error.reason(),
            TrustError::Invalid | TrustError::Caller if linked => Failure::Refused,
            TrustError::Invalid | TrustError::Caller => Failure::PasskeyNotVerified,
            TrustError::Identity(IdentityKeyError::Lost | IdentityKeyError::Changed) => {
                Failure::MachineKeyChanged
            }
            TrustError::Identity(_) | TrustError::History(_) => Failure::CredentialStoreUnavailable,
        })?;
    if trust.ended.is_some() {
        return Err(Failure::MachineKeyChanged);
    }
    Ok((user, trust))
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
    /// A caller must already be trusted before handing in a continuation.
    #[error("the caller is not trusted at the retained head")]
    Caller,
    /// A link, signature or enrollment failed verification.
    #[error("the account's statement history did not verify")]
    Invalid,
}

/// An authenticated account read can establish an opening. A device can only continue it.
pub(super) enum TrustSource<'a> {
    Account {
        calls: &'a SignedCalls,
        opening: Option<&'a AccountChainOpenRequest>,
        added: Option<&'a MachineAddedStatement>,
    },
    Link {
        calls: &'a SignedCalls,
        claim: ClaimedLink<'a>,
    },
    Recovery {
        calls: &'a SignedCalls,
        rejoin: &'a Rejoin,
    },
    Retained {
        client: &'a RelayOAuthClient,
        caller: CallOrigin,
        updates: Vec<TrustStatement>,
    },
}

/// One walk supplies the durable changes, this machine's status and the requested view.
pub(super) struct VerifiedTrust<T> {
    /// Only the new statements, for the conditional append.
    pub(super) suffix: TrustedSuffix,
    /// Whether the account ended this machine's key.
    pub(super) ended: Option<AccountSignOutCause>,
    /// The final verified statement, including an unchanged retained head.
    pub(super) head: TrustStatementHash,
    /// Active machine and device keys at this head, for the current relay connection.
    pub(super) peers: HashMap<PeerId, Peer>,
    /// Active device links and any warnings at this head.
    pub(super) links: DeviceLinks,
    /// Only active replacements of keys already trusted when this computer was linked.
    pub(super) key_replacements: Vec<MachineKeyReplacement>,
    /// The caller's selection at this same head.
    pub(super) view: T,
}

/// Check the entire history against the pinned issuer, current keys and any
/// addition the sign-in approved. Refuse forks and invalid proof. A verified change
/// that ends this machine's own key belongs in history even as its sign-in ends.
pub(super) async fn verify_trust<T>(
    services: &HostedSignInStart,
    origin: &SiteOrigin,
    user_id: UserId,
    source: TrustSource<'_>,
    project: impl FnOnce(VerifiedChain<'_>, &[TrustStatement], MachineIdentityKey) -> T,
) -> Result<VerifiedTrust<T>, TrustError> {
    let (client, added, link, rejoin) = match source {
        TrustSource::Account { calls, added, .. } => (calls.client.as_ref(), added, None, None),
        TrustSource::Link { calls, claim } => {
            let LinkStatement::Machine(added) = claim.statement else {
                return Err(TrustError::Invalid);
            };
            (
                calls.client.as_ref(),
                Some(added),
                Some(claim),
                claim.rejoin,
            )
        }
        TrustSource::Recovery { calls, rejoin } => {
            (calls.client.as_ref(), None, None, Some(rejoin))
        }
        TrustSource::Retained { client, .. } => (client, None, None, None),
    };
    if client.relay.origin().ascii_serialization() != origin.as_str() {
        return Err(TrustError::Invalid);
    }
    let relying_party = client.relay.host_str().ok_or(TrustError::Invalid)?;
    let origins = [origin.as_str().to_owned()];
    let mut statements = services.machines.read_trust(origin, user_id).await?;
    let retained = statements.len();
    if let Some(candidate) = rejoin {
        let pinned = &candidate.previous;
        if &candidate.origin != origin
            || &pinned.machine_id != services.machines.machine_id()
            || match &pinned.retained {
                Some(_) => {
                    PriorEnrollment::from_history(
                        origin,
                        user_id,
                        &pinned.machine_id,
                        &pinned.keys,
                        &statements,
                    )
                    .as_ref()
                        != Some(pinned)
                }
                None => !statements.is_empty(),
            }
        {
            return Err(TrustError::Invalid);
        }
    }
    let after = statements.last().map(statement_hash);
    let mut caller = None;
    match source {
        TrustSource::Account {
            calls,
            opening: Some(opening),
            ..
        } => {
            if !statements.is_empty() {
                return Err(TrustError::Invalid);
            }
            calls.call::<AccountChainOpen>(opening).await?;
            statements.extend([
                TrustStatement::from(opening.machine_added.clone()),
                opening.passkey_added.clone().into(),
            ]);
        }
        TrustSource::Account {
            calls,
            opening: None,
            ..
        }
        | TrustSource::Link { calls, .. }
        | TrustSource::Recovery { calls, .. } => {
            let newer = calls
                .call::<DeviceStatementList>(&DeviceStatementListRequest {
                    after: after.clone(),
                })
                .await?;
            statements.extend(newer.statements);
        }
        TrustSource::Retained {
            caller: from,
            updates,
            ..
        } => {
            caller = Some(from);
            if statements.is_empty() {
                return Err(TrustError::Invalid);
            }
            // An already received prefix is a no-op only for identical signed statements.
            // Any gap or competing continuation still fails the common chain check.
            let start = updates
                .first()
                .and_then(|first| statements.iter().rposition(|item| item == first))
                .unwrap_or(retained);
            let overlap = (retained - start).min(updates.len());
            if statements[start..start + overlap] != updates[..overlap] {
                return Err(TrustError::Invalid);
            }
            statements.extend(updates.into_iter().skip(overlap));
        }
    }
    let mut verified = BTreeSet::new();
    for signature in passkey_checks(&statements, relying_party, &origins) {
        check_assertion(&signature.check)
            .await
            .map_err(|_refused| TrustError::Invalid)?;
        verified.insert(signature.place);
    }
    let trusted = check_chain(&statements, &verified).map_err(|_broken| TrustError::Invalid)?;
    let machine_id = services.machines.machine_id();
    if let Some(caller) = caller
        && !super::devices::trusted_caller(&caller, machine_id, &statements[..retained])
    {
        return Err(TrustError::Caller);
    }
    let latest = trusted
        .latest_machine_added
        .get(machine_id)
        .ok_or(TrustError::Invalid)?;
    if let Some(added) = added
        && latest.statement != &TrustStatement::from(added.clone())
    {
        return Err(TrustError::Invalid);
    }
    let mut first_proposal = retained;
    let previous = if let Some(candidate) = rejoin {
        let prior = &candidate.previous;
        Some(if let Some(record) = &prior.retained {
            record.addition.clone()
        } else {
            let MachineIdentityKey::Ed25519 { public_key } = &prior.keys.identity_key;
            let ChannelPublicKey::X25519 {
                public_key: channel,
            } = &prior.keys.channel_key;
            let (position, addition) = first_peer(
                &statements,
                machine_id.as_str(),
                public_key.as_bytes(),
                channel.as_bytes(),
            )
            .ok_or(TrustError::Invalid)?;
            first_proposal = position + 1;
            addition
        })
    } else {
        None
    };
    if (link.is_some() || rejoin.is_some())
        && (latest.position < first_proposal
            || !machine_link(&statements, latest.position, previous.as_ref()))
    {
        return Err(TrustError::Invalid);
    }
    if let Some(ClaimedLink {
        statement,
        proposal,
        comparison,
        ..
    }) = link
    {
        // Later changes, including revocation of the signer, must not change which keys
        // and names were shown at the instant of enrollment.
        let before = check_chain(&statements[..latest.position], &verified)
            .map_err(|_broken| TrustError::Invalid)?;
        if proposal.previous_enrollment != rejoin.map(Rejoin::predecessor)
            || !statement.matches_proposal(proposal, &before.head_hash)
            || !matching_machines(&before, comparison.machine_keys.as_slice())
            || !matching_signer(&before, latest.statement, comparison)
        {
            return Err(TrustError::Invalid);
        }
    }
    let installed = services.identity.key().await?;
    let active = trusted
        .machines
        .iter()
        .find(|machine| machine.machine_id == machine_id);
    let keys = match rejoin {
        Some(candidate) if candidate.previous.keys == installed => {
            // Each intervening peer enrollment for the same id must have used
            // a locally proposed pair. Unconfirmed proposals may be skipped.
            let mut proposals = candidate
                .earlier
                .iter()
                .chain(std::iter::once(&candidate.keys));
            let mut selected = None;
            for statement in &statements[first_proposal..=latest.position] {
                if let TrustStatement::MachineAdded {
                    machine_id: id,
                    identity_key,
                    channel_key,
                    ..
                } = statement
                    && id == machine_id
                {
                    selected = Some(
                        proposals
                            .find(|pair| {
                                &pair.identity_key == identity_key
                                    && &pair.channel_key == channel_key
                            })
                            .ok_or(TrustError::Invalid)?,
                    );
                }
            }
            let selected = selected.ok_or(TrustError::Invalid)?;
            if link.is_some() && selected != &candidate.keys {
                return Err(TrustError::Invalid);
            }
            selected.clone()
        }
        Some(_) => return Err(TrustError::Invalid),
        None => installed,
    };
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
    let key_replacements = trusted
        .machines
        .iter()
        .filter_map(|machine| {
            let added = trusted.latest_machine_added.get(machine.machine_id)?;
            (added.replaced_active && added.position > latest.position).then(|| {
                MachineKeyReplacement {
                    machine_id: machine.machine_id.clone(),
                    statement: statement_hash(added.statement),
                }
            })
        })
        .collect();
    let peers = Peer::trusted(&trusted);
    let mut links = device_links(&statements);
    links.retain(|_, link| link.revoked.is_none());
    let head = trusted.head_hash.clone();
    let view = project(trusted, &statements, keys.identity_key);
    Ok(VerifiedTrust {
        suffix: TrustedSuffix {
            after,
            statements: statements.split_off(retained),
        },
        ended,
        head,
        peers,
        links,
        key_replacements,
        view,
    })
}

/// Compare the issuer's entire ordered key list with the locally verified chain.
pub(super) fn matching_machines(chain: &VerifiedChain<'_>, keys: &[TrustedMachineKey]) -> bool {
    chain
        .machines
        .iter()
        .map(|key| (key.machine_id, key.identity_key))
        .eq(keys.iter().map(|key| (&key.machine_id, &key.identity_key)))
}

fn matching_signer(
    chain: &VerifiedChain<'_>,
    added: &TrustStatement,
    comparison: &DeviceLinkRedeemResponse,
) -> bool {
    match sidekicks_contracts::trust::chain::statement_signatures(added) {
        [TrustStatementSignature::Device { device_id, .. }] => chain.devices.iter().any(|device| {
            device.device_id == device_id
                && device.name == &comparison.linking_name
                && device.identity_key == &comparison.linking_key
        }),
        [TrustStatementSignature::Machine { machine_id, .. }] => {
            chain.machines.iter().any(|machine| {
                let MachineIdentityKey::Ed25519 { public_key } = machine.identity_key;
                machine.machine_id == machine_id
                    && machine.name == &comparison.linking_name
                    && matches!(&comparison.linking_key,
                        IdentityPublicKey::Ed25519 { public_key: key } if key == public_key)
            })
        }
        _ => false,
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
