//! Canonical inputs shared by both ends of a pairing. The secret and comparison
//! stay with the two clients. The issuer only relays the proposal and its MAC.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;
use x25519_dalek::{PublicKey, StaticSecret};

use super::{DeviceLinkRedeemRequest, LinkHost, LinkPredecessor, LinkRecipient, TrustedMachineKey};
use crate::account::oauth::OAuth32ByteValue;
use crate::canonical_json::{CanonicalBytes, canonicalize_json};
use crate::trust::canonical::statement_hash;
use crate::trust::chain::{device_key_bytes, machine_key_bytes};
use crate::trust_statement::{
    ChannelPublicKey, IdentityPublicKey, MachineIdentityKey, TrustStatement, TrustStatementHash,
    TrustStatementSignature,
};

/// The proposed host must use the matching enrollment and usable, distinct keys.
pub fn valid_proposal(request: &DeviceLinkRedeemRequest) -> bool {
    (request.kind == LinkHost::Desktop)
        == matches!(request.recipient, LinkRecipient::Machine { .. })
        && (request.previous_enrollment.is_none() || request.kind == LinkHost::Desktop)
        && valid_keys(
            &request.recipient,
            &request.identity_key,
            &request.channel_key,
        )
}

/// Only the first addition of this id can explain a claimant with no retained history.
/// An account opening, passkey grant or later replacement is ineligible.
pub fn first_peer(
    history: &[TrustStatement],
    id: &str,
    identity: &[u8],
    channel: &[u8],
) -> Option<(usize, TrustStatementHash)> {
    for (index, statement) in history.iter().enumerate() {
        if let TrustStatement::MachineAdded {
            machine_id,
            identity_key: MachineIdentityKey::Ed25519 { public_key },
            channel_key:
                ChannelPublicKey::X25519 {
                    public_key: transport,
                },
            signatures,
            ..
        } = statement
            && machine_id.as_str() == id
        {
            return (index > 0
                && peer_signed(signatures.as_slice())
                && public_key.as_bytes().as_slice() == identity
                && transport.as_bytes().as_slice() == channel)
                .then(|| (index, statement_hash(statement)));
        }
    }
    None
}

impl LinkPredecessor {
    /// Resolve the proposed predecessor inside this account's verified history.
    pub fn resolve(&self, history: &[TrustStatement], id: &str) -> Option<TrustStatementHash> {
        match self {
            Self::Retained { addition } => Some(addition.clone()),
            Self::Unclaimed {
                identity_key: MachineIdentityKey::Ed25519 { public_key },
                channel_key:
                    ChannelPublicKey::X25519 {
                        public_key: transport,
                    },
            } => first_peer(history, id, public_key.as_bytes(), transport.as_bytes())
                .map(|(_, hash)| hash),
        }
    }
}

/// A predecessor that fails to resolve never becomes an ordinary first link.
pub fn admits_proposal(
    history: &[TrustStatement],
    id: &str,
    proposal: &DeviceLinkRedeemRequest,
) -> bool {
    match &proposal.previous_enrollment {
        Some(prior) => prior
            .resolve(history, id)
            .is_some_and(|hash| admits_machine(history, id, Some(&hash))),
        None => admits_machine(history, id, None),
    }
}

/// At a verified head, a link may introduce a new id or follow a removed addition.
/// Each intervening enrollment must itself be a peer link followed by a removal.
pub fn admits_machine(
    history: &[TrustStatement],
    id: &str,
    previous: Option<&TrustStatementHash>,
) -> bool {
    let mut removed = false;
    for statement in history.iter().rev() {
        match statement {
            TrustStatement::MachineRemoved { machine_id, .. } if machine_id.as_str() == id => {
                removed = true;
            }
            TrustStatement::MachineAdded {
                machine_id,
                signatures,
                ..
            } if machine_id.as_str() == id => {
                if !removed || previous.is_none() {
                    return false;
                }
                if previous == Some(&statement_hash(statement)) {
                    return true;
                }
                if !peer_signed(signatures.as_slice()) {
                    return false;
                }
                removed = false;
            }
            TrustStatement::DeviceLinked { .. }
            | TrustStatement::DeviceRenamed { .. }
            | TrustStatement::DeviceRevoked { .. }
            | TrustStatement::AccountPasskeyAdded { .. }
            | TrustStatement::AccountPasskeyRemoved { .. }
            | TrustStatement::MachineAdded { .. }
            | TrustStatement::MachineRenamed { .. }
            | TrustStatement::MachineRemoved { .. } => {}
        }
    }
    !removed && previous.is_none()
}

/// Check the link at the verified addition, including after a lost claim.
/// A passkey addition or replacement cannot stand in for this peer's confirmation.
pub fn machine_link(
    history: &[TrustStatement],
    position: usize,
    previous: Option<&TrustStatementHash>,
) -> bool {
    let Some(TrustStatement::MachineAdded {
        machine_id,
        signatures,
        ..
    }) = history.get(position)
    else {
        return false;
    };
    peer_signed(signatures.as_slice())
        && admits_machine(&history[..position], machine_id.as_str(), previous)
}

fn peer_signed(signatures: &[TrustStatementSignature]) -> bool {
    matches!(
        signatures,
        [TrustStatementSignature::Machine { .. } | TrustStatementSignature::Device { .. }]
    )
}

/// Refuse an identity that cannot verify statements or a channel key that cannot
/// contribute to a handshake. Computers enroll only their Ed25519 identity.
pub fn valid_keys(
    recipient: &LinkRecipient,
    identity: &IdentityPublicKey,
    channel: &ChannelPublicKey,
) -> bool {
    let valid = match identity {
        IdentityPublicKey::Ed25519 { public_key } => {
            ed25519_dalek::VerifyingKey::from_bytes(public_key.as_bytes())
                .is_ok_and(|key| !key.is_weak())
        }
        IdentityPublicKey::P256 { public_key } => {
            matches!(recipient, LinkRecipient::Device { .. })
                && p256::ecdsa::VerifyingKey::from_sec1_bytes(public_key.as_bytes()).is_ok()
        }
    };
    let ChannelPublicKey::X25519 { public_key } = channel;
    // The contributory check needs no private material. Use a public, fixed
    // input to the library's clamped multiplication and discard the result.
    valid
        && device_key_bytes(identity) != public_key.as_bytes()
        && StaticSecret::from([0; 32])
            .diffie_hellman(&PublicKey::from(*public_key.as_bytes()))
            .was_contributory()
}

/// HMAC input covering every proposed field except the MAC itself, together
/// with the thumbprint of the actual proof key that will take the grant.
pub fn mac_input(
    proposal: &DeviceLinkRedeemRequest,
    proof_key_thumbprint: &OAuth32ByteValue,
) -> CanonicalBytes {
    let mut proposal = json!(proposal);
    proposal
        .as_object_mut()
        .expect("a proposal is an object")
        .remove("mac");
    canonicalize_json(&json!({"proposal": proposal, "proofKeyThumbprint": proof_key_thumbprint}))
        .expect("a typed proposal canonicalizes")
}

/// HKDF info for the six digits. Sort raw Ed25519 keys before encoding them,
/// independent of the server's card order or the order of their base64 strings.
pub fn comparison_info(
    linking_key: &IdentityPublicKey,
    new_key: &IdentityPublicKey,
    machines: &[TrustedMachineKey],
) -> CanonicalBytes {
    let mut keys: Vec<_> = machines
        .iter()
        .map(|entry| machine_key_bytes(&entry.identity_key))
        .collect();
    keys.sort_unstable();
    let machine_keys: Vec<_> = keys
        .into_iter()
        .map(|key| URL_SAFE_NO_PAD.encode(key))
        .collect();
    canonicalize_json(&json!({
        "linkingKey": URL_SAFE_NO_PAD.encode(device_key_bytes(linking_key)),
        "newKey": URL_SAFE_NO_PAD.encode(device_key_bytes(new_key)),
        "machineKeys": machine_keys,
    }))
    .expect("the comparison keys canonicalize")
}
