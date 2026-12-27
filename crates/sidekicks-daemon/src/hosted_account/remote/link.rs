//! A link lives only on its initiating grant. Keep the secret until the proof checks,
//! then retain just the checked proposal the person can confirm.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use hkdf::Hkdf;
use hkdf::hmac::{Hmac, KeyInit as _, Mac as _};
use secrecy::{ExposeSecret as _, SecretBox};
use sha2::Sha256;
use sidekicks_contracts::account::oauth::OAuth32ByteValue;
use sidekicks_contracts::device::link::proof::{
    admits_machine, comparison_info, mac_input, valid_proposal,
};
use sidekicks_contracts::device::{
    ConfirmLink, DeviceLinkPending, DeviceLinkRead, DeviceLinkReadRequest, DeviceLinkRedeemRequest,
    DeviceLinkStart, LINK_LIFETIME_SECONDS, LinkAddress, LinkComparison, LinkDigits, LinkRecipient,
    PairingId, StartedLink, TrustedMachineKey,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{
    IdentityPublicKey, MachineIdentityKey, TrustStatementHash,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle};

use super::call::{Call, refused};
use crate::hosted_account::oauth_client::RelayOAuthError;
use crate::hosted_account::profile::call_failure;
use crate::hosted_account::statements::matching_machines;

#[derive(Clone, Default)]
pub(super) struct Links(Arc<Mutex<HashMap<PairingId, Pairing>>>);

struct Pairing {
    expires: SystemTime,
    timer: ScheduledJobHandle,
    phase: Phase,
}

enum Phase {
    Waiting(SecretBox<[u8; 32]>),
    Ready(Arc<Proposal>),
}

pub(super) struct Proposal {
    pub(super) request: Box<DeviceLinkRedeemRequest>,
    pub(super) head: TrustStatementHash,
    digits: LinkDigits,
}

impl Links {
    pub(super) fn clear(&self) {
        lock(&self.0).clear();
    }

    pub(super) fn cancel(&self, id: &PairingId) -> Result<(), HandlerError> {
        lock(&self.0).remove(id).map(|_| ()).ok_or_else(expired)
    }

    fn with<T>(
        &self,
        id: &PairingId,
        now: SystemTime,
        read: impl FnOnce(&mut Phase) -> Result<T, HandlerError>,
    ) -> Result<T, HandlerError> {
        let mut links = lock(&self.0);
        let entry = links
            .get_mut(id)
            .filter(|item| now < item.expires)
            .ok_or_else(expired)?;
        read(&mut entry.phase)
    }

    pub(super) fn proposal(
        &self,
        choice: &ConfirmLink,
        now: SystemTime,
    ) -> Result<Arc<Proposal>, HandlerError> {
        self.with(&choice.pairing_id, now, |phase| match phase {
            Phase::Ready(checked) if checked.digits == choice.digits => Ok(Arc::clone(checked)),
            Phase::Waiting(_) | Phase::Ready(_) => Err(refused()),
        })
    }

    // A cancel, deadline or another confirmation wins if it arrives before submission.
    pub(super) fn consume(
        &self,
        proposal: &Arc<Proposal>,
        now: SystemTime,
    ) -> Result<(), HandlerError> {
        let mut links = lock(&self.0);
        let Entry::Occupied(slot) = links.entry(proposal.request.pairing_id.clone()) else {
            return Err(expired());
        };
        if now >= slot.get().expires
            || !matches!(&slot.get().phase,
           Phase::Ready(checked) if Arc::ptr_eq(checked, proposal))
        {
            return Err(expired());
        }
        slot.remove();
        Ok(())
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.timer.cancel();
    }
}

impl Proposal {
    fn display(&self) -> LinkComparison {
        LinkComparison::Ready {
            name: self.request.name.clone(),
            platform: self.request.platform.clone(),
            digits: self.digits.clone(),
        }
    }
}

impl Call<'_> {
    pub(super) async fn start(&self, input: EmptyPayload) -> Result<StartedLink, HandlerError> {
        let services = &self.service.services;
        let limit = services.clock.now() + Duration::from_secs(LINK_LIFETIME_SECONDS);
        let started = self.send::<DeviceLinkStart>(&input).await?;
        let remote_expiry = SystemTime::from(started.expires_at.timestamp().ok_or_else(expired)?);
        let remaining = remote_expiry
            .duration_since(self.calls.client.issued_at())
            .map_err(|_elapsed| expired())?;
        let now = services.clock.now();
        let expires = limit.min(now + remaining.min(Duration::from_secs(LINK_LIFETIME_SECONDS)));
        if now >= expires {
            return Err(expired());
        }
        let expires_at = jiff::Timestamp::try_from(expires)
            .ok()
            .and_then(WireInstant::from_timestamp)
            .ok_or_else(expired)?;
        let mut bytes = Box::new([0; 32]);
        getrandom::fill(bytes.as_mut()).map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let secret = SecretBox::new(bytes);
        let encoded = OAuth32ByteValue::encode(secret.expose_secret())
            .expect("32 bytes encode to 43 characters");
        let pairing_id = started.pairing_id;
        let url = LinkAddress::new(format!(
            "{}/#/link/{}/{}",
            self.grant.identity.account.expected_relay_origin.as_str(),
            pairing_id.as_str(),
            encoded.as_str()
        ))
        .ok_or_else(refused)?;
        let entries = Arc::downgrade(&self.grant.links.0);
        let id = pairing_id.clone();
        let mut links = lock(&self.grant.links.0);
        self.check()?;
        let Entry::Vacant(slot) = links.entry(pairing_id.clone()) else {
            return Err(refused());
        };
        let expire = move || {
            if let Some(entries) = entries.upgrade()
                && let Entry::Occupied(slot) = lock(&entries).entry(id.clone())
                && slot.get().expires == expires
            {
                slot.remove();
            }
        };
        let on_refusal = expire.clone();
        let mut timer = services
            .scheduler
            .schedule_at(
                "device link expiry",
                JobCondition::Always,
                expires,
                move |_| {
                    expire();
                    async { Ok(()) }.boxed()
                },
            )
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let refusal = timer.refusal();
        slot.insert(Pairing {
            expires,
            timer,
            phase: Phase::Waiting(secret),
        });
        self.service.finishing.spawn(async move {
            // If the wall-clock timer cannot be armed, discard this link immediately.
            if refusal.await.is_some() {
                on_refusal();
            }
        });
        Ok(StartedLink {
            pairing_id,
            expires_at,
            url,
        })
    }

    pub(super) async fn comparison(
        &self,
        input: DeviceLinkReadRequest,
    ) -> Result<LinkComparison, HandlerError> {
        let links = &self.grant.links;
        let now = || self.service.services.clock.now();
        let current = || {
            links.with(&input.pairing_id, now(), |phase| {
                Ok(match phase {
                    Phase::Waiting(_) => LinkComparison::Waiting {},
                    Phase::Ready(checked) => checked.display(),
                })
            })
        };
        if let ready @ LinkComparison::Ready { .. } = current()? {
            return Ok(ready);
        }
        let reply = self
            .cancel
            .run_until_cancelled(self.send::<DeviceLinkRead>(&input))
            .await
            .ok_or(HandlerError::Canceled)??;
        let DeviceLinkPending::Redeemed {
            proposal,
            proof_key_thumbprint,
            machine_keys,
            statement_head,
        } = reply
        else {
            return current();
        };
        if proposal.pairing_id != input.pairing_id || !valid_proposal(&proposal) {
            return Err(refused());
        }

        // A snapshot and the relay's proposed list have no independent authority.
        if !self
            .service
            .confirm_head(&self.grant, statement_head.clone())
            .await
        {
            return Err(refused());
        }
        let (session, trust) = self
            .service
            .device_trust(
                self.origin.clone(),
                Vec::new(),
                &self.cancel,
                |chain, history| {
                    if let LinkRecipient::Machine { machine_id } = &proposal.recipient
                        && !admits_machine(
                            history,
                            machine_id.as_str(),
                            proposal.previous_enrollment.as_ref(),
                        )
                    {
                        return None;
                    }
                    if !matching_machines(&chain, machine_keys.as_slice()) {
                        return None;
                    }
                    chain
                        .machines
                        .iter()
                        .find(|entry| entry.machine_id == &self.grant.identity.machine_id)
                        .map(|entry| entry.identity_key.clone())
                },
            )
            .await?;
        self.grant.check(&session)?;
        if trust.ended.is_some() || trust.head != statement_head {
            return Err(refused());
        }
        let MachineIdentityKey::Ed25519 { public_key } = trust.view.ok_or_else(refused)?;
        links.with(&input.pairing_id, now(), |phase| {
            let secret = match phase {
                Phase::Waiting(secret) => secret,
                Phase::Ready(checked) => return Ok(checked.display()),
            };
            proposal_proof(secret, &proposal, &proof_key_thumbprint)
                .verify_slice(proposal.mac.as_bytes())
                .map_err(|_invalid| refused())?;
            let digits = comparison_digits(
                secret,
                &IdentityPublicKey::Ed25519 { public_key },
                &proposal.identity_key,
                machine_keys.as_slice(),
            );
            let checked = Proposal {
                request: proposal,
                head: statement_head,
                digits,
            };
            let display = checked.display();
            *phase = Phase::Ready(Arc::new(checked));
            Ok(display)
        })
    }
}

fn expired() -> HandlerError {
    call_failure(RelayOAuthError::Procedure(RefusalCode::DeviceLinkExpired))
}

/// Bind the exact proposal to the key used to redeem and claim the link.
pub(in crate::hosted_account) fn proposal_proof(
    secret: &SecretBox<[u8; 32]>,
    proposal: &DeviceLinkRedeemRequest,
    proof_key_thumbprint: &OAuth32ByteValue,
) -> Hmac<Sha256> {
    let message = mac_input(proposal, proof_key_thumbprint);
    let mut proof = Hmac::<Sha256>::new_from_slice(secret.expose_secret())
        .expect("HMAC accepts the pairing key");
    proof.update(message.as_bytes());
    proof
}

/// Both participants display the same six digits, including leading zeros.
pub(in crate::hosted_account) fn comparison_digits(
    secret: &SecretBox<[u8; 32]>,
    linking_key: &IdentityPublicKey,
    new_key: &IdentityPublicKey,
    machines: &[TrustedMachineKey],
) -> LinkDigits {
    let info = comparison_info(linking_key, new_key, machines);
    let mut bytes = [0; 4];
    Hkdf::<Sha256>::new(None, secret.expose_secret())
        .expand(info.as_bytes(), &mut bytes)
        .expect("four bytes fit the HKDF output");
    LinkDigits::new(format!("{:06}", u32::from_be_bytes(bytes) % 1_000_000))
        .expect("the comparison is six digits")
}
