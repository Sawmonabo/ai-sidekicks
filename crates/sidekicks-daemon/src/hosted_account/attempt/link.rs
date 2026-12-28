//! Join as this installation. Only the initiating device can sign the enrollment.
//! Its link secret is discarded as soon as the comparison is ready.

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hkdf::hmac::Mac as _;
use secrecy::SecretBox;
use sidekicks_contracts::account::oauth::OAuth32ByteValue;
use sidekicks_contracts::account::sign_in::{
    AccountLinkProgress, AccountSignInAttemptId, AccountSignInFailureReason as Failure,
    AccountSignInLastAttempt as Outcome, AccountSignInLinkRequest, AccountSignInState,
};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::device::link::proof::valid_proposal;
use sidekicks_contracts::device::{
    DeviceLinkClaim, DeviceLinkClaimRequest, DeviceLinkClaimResponse, DeviceLinkRedeem,
    DeviceLinkRedeemRequest, DeviceLinkRedeemResponse, LINK_LIFETIME_SECONDS, LinkAddress,
    LinkDigits, LinkHost, LinkRecipient, PairingId,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::trust_statement::{IdentityPublicKey, MachineIdentityKey};
use sidekicks_contracts::webauthn::ceremony::ACCESS_TOKEN_LIFETIME_SECONDS;
use sidekicks_contracts::wire::base64::Base64Array;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_mcp::oauth::dpop_proof::send_signed;
use sidekicks_mcp::oauth::redirect_receiver::REDEMPTION_BOUND;
use sidekicks_store::machine::identity_key::{IdentityKeyError, Rejoin, RejoinRequest};
use subtle::ConstantTimeEq as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{Attempt, Grant, check_origin, generated_text, invalid_origin, parse_origin};
use crate::hosted_account::oauth_client::{CALL_TIMEOUT, RelayOAuthError, read_procedure_reply};
use crate::hosted_account::remote::{comparison_digits, proposal_proof};
use crate::hosted_account::statements::{ClaimedLink, verify_link};
use crate::hosted_account::{HostedSignIn, HostedSignInStart};

struct Invitation {
    pairing_id: PairingId,
    secret: SecretBox<[u8; 32]>,
}

struct Comparison {
    proposal: DeviceLinkRedeemRequest,
    reply: DeviceLinkRedeemResponse,
    digits: LinkDigits,
}

impl HostedSignIn {
    /// Replaces a pending sign-in only for a valid link at the selected issuer.
    /// Refuses a signed-in computer or a canceled call before starting.
    pub(crate) async fn link_machine(
        self: &Arc<Self>,
        request: AccountSignInLinkRequest,
        cancel: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let (origin, invitation) = parse_link(&request.link)?;
        // Only the decoded secret is needed across the first wait.
        drop(request);
        let mut session = self.begin(cancel).await?;
        let origin = check_origin(&session, origin)?;
        if cancel.is_cancelled() || self.services.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let _replaced = self.replace_attempt(&mut session);
        let mut grant = self.grant(&session, origin);
        let id = AccountSignInAttemptId::try_from(mint_uuid_v7())
            .expect("a minted UUID is an attempt id");
        session.attempt = Some(Attempt {
            id,
            receiver: None,
            secret: None,
            _cancel: grant.cancel.clone().drop_guard(),
        });
        let deadline = self.services.clock.now() + Duration::from_secs(LINK_LIFETIME_SECONDS);
        self.schedule(&mut session, Some(deadline));
        self.state
            .send_replace(session.published(AccountSignInState::Linking {
                relay_origin: Some(grant.origin.clone()),
                attempt_id: id,
                progress: AccountLinkProgress::Redeeming {},
            }));
        let service = Arc::clone(self);
        self.finishing.spawn(async move {
            if let Err(outcome) = service.receive(id, &mut grant, invitation, deadline).await {
                let mut session = service.session.lock().await;
                if session.is_current(id) {
                    service.end_attempt(&mut session, Some(outcome));
                }
            }
        });
        Ok(())
    }

    async fn receive(
        self: &Arc<Self>,
        id: AccountSignInAttemptId,
        grant: &mut Grant,
        invitation: Invitation,
        deadline: SystemTime,
    ) -> Result<(), Outcome> {
        let Some(result) = grant
            .cancel
            .clone()
            .run_until_cancelled(self.propose(id, grant, invitation))
            .await
        else {
            return Ok(());
        };
        let Comparison {
            proposal,
            reply,
            digits,
        } = result?;
        self.link_progress(
            id,
            AccountLinkProgress::Confirm {
                linking_name: reply.linking_name.clone(),
                digits,
            },
        );
        let request = DeviceLinkClaimRequest {
            pairing_id: proposal.pairing_id.clone(),
        };
        // A recovered claim uses the first issuance time, rounded down to whole seconds.
        let started = self.services.clock.now();
        let lifetime = Duration::from_secs(u64::from(ACCESS_TOKEN_LIFETIME_SECONDS) - 1);
        while !grant.cancel.is_cancelled() {
            if self.services.clock.now() >= deadline {
                return Err(Outcome::LinkExpired {});
            }
            // Drain even a canceled claim. If it succeeded, accept() revokes its family.
            let DeviceLinkClaimResponse::Linked {
                statement,
                grant: pair,
            } = grant
                .pairing_call::<DeviceLinkClaim>(&request)
                .await
                .map_err(PairingFailure::outcome)?
            else {
                continue;
            };
            self.link_progress(id, AccountLinkProgress::Finishing {});
            let credentials =
                grant.credentials(pair.access_token, pair.refresh_token, started + lifetime);
            let calls = credentials.calls.clone();
            let verification = verify_link(
                &self.services,
                &calls,
                &grant.origin,
                pair.user_id,
                ClaimedLink {
                    statement: &statement,
                    proposal: &proposal,
                    comparison: &reply,
                    rejoin: grant.rejoin.as_ref(),
                },
            );
            return self
                .accept(
                    id,
                    grant,
                    credentials,
                    Instant::now() + REDEMPTION_BOUND,
                    verification,
                )
                .await
                .map_err(failed);
        }
        Ok(())
    }

    fn link_progress(&self, id: AccountSignInAttemptId, step: AccountLinkProgress) {
        self.state.send_if_modified(|state| {
            if let AccountSignInState::Linking {
                attempt_id,
                progress,
                ..
            } = &mut state.account
                && *attempt_id == id
            {
                *progress = step;
                true
            } else {
                false
            }
        });
    }

    async fn propose(
        &self,
        id: AccountSignInAttemptId,
        grant: &mut Grant,
        invitation: Invitation,
    ) -> Result<Comparison, Outcome> {
        // Only passkey sign-in can replace missing or changed keys.
        let installed = self.services.identity.key().await.map_err(|error| {
            failed(match error {
                IdentityKeyError::Lost | IdentityKeyError::Changed => Failure::MachineKeyChanged,
                IdentityKeyError::Store(_)
                | IdentityKeyError::StoredPin
                | IdentityKeyError::Read(_)
                | IdentityKeyError::Query(_)
                | IdentityKeyError::Write(_)
                | IdentityKeyError::Random(_) => Failure::CredentialStoreUnavailable,
            })
        })?;
        let session = self.session.lock().await;
        if !session.is_current(id) || grant.cancel.is_cancelled() {
            return Err(failed(Failure::Refused));
        }
        let keys = grant
            .enrollment(
                &self.services,
                installed.clone(),
                RejoinRequest::Link(&invitation.pairing_id),
            )
            .await
            .map_err(failed)?;
        drop(session);
        let MachineIdentityKey::Ed25519 { public_key } = keys.identity_key;
        let mut proposal = DeviceLinkRedeemRequest {
            pairing_id: invitation.pairing_id,
            previous_enrollment: grant.rejoin.as_ref().map(Rejoin::predecessor),
            recipient: LinkRecipient::Machine {
                machine_id: self.services.machines.machine_id().clone(),
            },
            kind: LinkHost::Desktop,
            identity_key: IdentityPublicKey::Ed25519 { public_key },
            channel_key: keys.channel_key,
            name: self.machine_name().await.map_err(failed)?,
            platform: HostedSignInStart::platform(),
            app_version: self.services.app_version(),
            mac: Base64Array::new([0; 32]),
        };
        if !self.revocations.send_pending().await {
            return Err(failed(Failure::CredentialStoreUnavailable));
        }
        let thumbprint = generated_text(grant.key.thumbprint());
        let comparison = loop {
            if !valid_proposal(&proposal) {
                return Err(failed(Failure::MachineKeyChanged));
            }
            let proof = proposal_proof(&invitation.secret, &proposal, &thumbprint);
            proposal.mac = Base64Array::new(proof.finalize().into_bytes().into());
            match grant.pairing_call::<DeviceLinkRedeem>(&proposal).await {
                Ok(comparison) => break comparison,
                Err(PairingFailure::Retired)
                    if grant
                        .rejoin
                        .as_ref()
                        .is_none_or(|current| current.pairing != proposal.pairing_id) =>
                {
                    let session = self.session.lock().await;
                    if !session.is_current(id)
                        || grant.cancel.is_cancelled()
                        || session
                            .due
                            .is_none_or(|until| self.services.clock.now() >= until)
                    {
                        return Err(failed(Failure::Refused));
                    }
                    if let Some(current) = &grant.rejoin {
                        grant.rejoin = Some(
                            self.services
                                .identity
                                .next_rejoin(current, &proposal.pairing_id)
                                .await
                                .map_err(|error| {
                                    // Only the key error's fixed message is safe here.
                                    let cause: Box<dyn Error> = error.to_string().into();
                                    tracing::warn!(
                                        error = cause.as_ref(),
                                        "could not prepare the next machine enrollment"
                                    );
                                    failed(Failure::CredentialStoreUnavailable)
                                })?,
                        );
                    } else {
                        grant
                            .enrollment(
                                &self.services,
                                installed.clone(),
                                RejoinRequest::FirstRetired(&proposal.pairing_id),
                            )
                            .await
                            .map_err(failed)?;
                    }
                    let next = grant
                        .rejoin
                        .as_ref()
                        .ok_or_else(|| failed(Failure::Refused))?;
                    let MachineIdentityKey::Ed25519 { public_key } = &next.keys.identity_key;
                    proposal.identity_key = IdentityPublicKey::Ed25519 {
                        public_key: public_key.clone(),
                    };
                    proposal.channel_key = next.keys.channel_key.clone();
                    proposal.previous_enrollment = Some(next.predecessor());
                }
                Err(error) => return Err(error.outcome()),
            }
        };
        if comparison
            .machine_keys
            .as_slice()
            .iter()
            .any(|machine| &machine.machine_id == self.services.machines.machine_id())
        {
            return Err(failed(Failure::Refused));
        }
        let digits = comparison_digits(
            &invitation.secret,
            &comparison.linking_key,
            &proposal.identity_key,
            comparison.machine_keys.as_slice(),
        );
        Ok(Comparison {
            proposal,
            reply: comparison,
            digits,
        })
    }
}

impl Grant {
    // Both pairing routes admit an identical retry with the original key and a fresh proof.
    async fn pairing_call<M: Method>(
        &self,
        request: &M::Params,
    ) -> Result<M::Result, PairingFailure> {
        match self.send_pairing::<M>(request).await {
            Err(RelayOAuthError::ConnectionFailed(_)) if !self.cancel.is_cancelled() => {
                // A retry can recover only the original response, never start a new proposal.
                self.send_pairing::<M>(request)
                    .await
                    .map_err(PairingFailure::Request)
            }
            Err(RelayOAuthError::Procedure(RefusalCode::MachineKeyChanged)) => {
                Err(PairingFailure::Retired)
            }
            result => result.map_err(PairingFailure::Request),
        }
    }

    async fn send_pairing<M: Method>(
        &self,
        request: &M::Params,
    ) -> Result<M::Result, RelayOAuthError> {
        let reply = send_signed(
            &self.client.http()?,
            &self.key,
            None,
            reqwest::Method::POST,
            &self.client.endpoint(M::DESCRIPTOR.method),
            self.client.issued_at(),
            |builder| builder.timeout(CALL_TIMEOUT).json(request),
        )
        .await?;
        self.client.learn_relay_clock(&reply.headers);
        read_procedure_reply::<M>(&reply)
    }
}

fn parse_link(link: &LinkAddress) -> Result<(SiteOrigin, Invitation), DomainError> {
    // Split before URL parsing so even a parse error cannot include the secret.
    let (issuer, fragment) = link
        .as_str()
        .split_once("/#/link/")
        .ok_or_else(invalid_origin)?;
    let origin = parse_origin(issuer)?;
    if origin.as_str() != issuer {
        return Err(invalid_origin());
    }
    let (id, encoded) = fragment.split_once('/').ok_or_else(invalid_origin)?;
    let pairing_id = PairingId::new(id.to_owned()).map_err(|_error| invalid_origin())?;
    let secret: OAuth32ByteValue =
        serde_json::from_value(serde_json::Value::String(encoded.to_owned()))
            .map_err(|_error| invalid_origin())?;
    let bytes: Box<[u8; 32]> = secret
        .decode()
        .into_boxed_slice()
        .try_into()
        .map_err(|_bytes| invalid_origin())?;
    let canonical = OAuth32ByteValue::encode(&bytes[..]).ok_or_else(invalid_origin)?;
    if !bool::from(canonical.as_str().as_bytes().ct_eq(encoded.as_bytes())) {
        return Err(invalid_origin());
    }
    Ok((
        origin,
        Invitation {
            pairing_id,
            secret: SecretBox::new(bytes),
        },
    ))
}

fn failed(reason: Failure) -> Outcome {
    Outcome::LinkFailed { reason }
}

enum PairingFailure {
    Retired,
    Request(RelayOAuthError),
}

impl PairingFailure {
    fn outcome(self) -> Outcome {
        match self {
            Self::Retired => failed(Failure::MachineKeyChanged),
            Self::Request(RelayOAuthError::Procedure(RefusalCode::DeviceLinkExpired)) => {
                Outcome::LinkExpired {}
            }
            Self::Request(error) => failed(error.reason()),
        }
    }
}
