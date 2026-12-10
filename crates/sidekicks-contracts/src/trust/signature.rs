//! The signature checks every machine and the control plane run on a statement: a machine's or a
//! device's Ed25519 key and a device's P-256 key, each over the statement's canonical bytes. A
//! passkey's assertion goes through the passkey engine instead.

use ed25519_dalek::ed25519::signature;
use ed25519_dalek::{Signature, VerifyingKey};
use p256::ecdsa::signature::Verifier as _;

use crate::trust_statement::{IdentityPublicKey, MachineIdentityKey, TrustStatementSignature};

/// Why a signature was refused. It names no key and no signature bytes. Both curves' crates report
/// through the one `signature` crate's error.
#[derive(Debug, thiserror::Error)]
pub enum SignatureRefusal {
    /// The public key is no point on its curve.
    #[error("the public key is not a point on its curve")]
    PublicKey(#[source] signature::Error),
    /// The signature does not verify under the key, or the key or the signature's point is of small
    /// order.
    #[error("the signature does not verify under the key")]
    Signature(#[source] signature::Error),
    /// The signature is a passkey's, or another kind of signer's than the key given.
    #[error("the signature is not one this key's signer makes")]
    Signer,
}

/// The key a device or a machine signs a statement with, as the chain names it.
#[derive(Clone, Copy, Debug)]
pub enum StatementSignerKey<'a> {
    /// A device's identity key, Ed25519 or P-256.
    Device(&'a IdentityPublicKey),
    /// A machine's identity key.
    Machine(&'a MachineIdentityKey),
}

/// Checks a device's or a machine's `signature` over a statement's `canonical_bytes` under the
/// signer's `key`. Fails with [`SignatureRefusal`] when the signature does not verify, or when it
/// is a passkey's or another kind of signer's than `key`, so no arm passes unchecked.
pub fn verify_statement_signature(
    canonical_bytes: &[u8],
    signature: &TrustStatementSignature,
    key: StatementSignerKey<'_>,
) -> Result<(), SignatureRefusal> {
    let (signature, key) = match (signature, key) {
        (
            TrustStatementSignature::Device { signature, .. },
            StatementSignerKey::Device(IdentityPublicKey::Ed25519 { public_key }),
        )
        | (
            TrustStatementSignature::Machine { signature, .. },
            StatementSignerKey::Machine(MachineIdentityKey::Ed25519 { public_key }),
        ) => (signature, PublicKeyBytes::Ed25519(public_key.as_bytes())),
        (
            TrustStatementSignature::Device { signature, .. },
            StatementSignerKey::Device(IdentityPublicKey::P256 { public_key }),
        ) => (signature, PublicKeyBytes::P256(public_key.as_bytes())),
        (TrustStatementSignature::Device { .. }, StatementSignerKey::Machine(_))
        | (TrustStatementSignature::Machine { .. }, StatementSignerKey::Device(_))
        | (
            TrustStatementSignature::Passkey { .. },
            StatementSignerKey::Device(_) | StatementSignerKey::Machine(_),
        ) => return Err(SignatureRefusal::Signer),
    };
    let signature = signature.decode();
    match key {
        PublicKeyBytes::Ed25519(public_key) => {
            let signature =
                Signature::from_slice(&signature).map_err(SignatureRefusal::Signature)?;
            verify_ed25519(public_key, canonical_bytes, &signature.to_bytes())
        }
        PublicKeyBytes::P256(public_key) => verify_p256(public_key, canonical_bytes, &signature),
    }
}

/// Checks `signature` over `message` under the Ed25519 `public_key` with the strict check, which
/// refuses a key or a signature point of small order. Fails with [`SignatureRefusal`] when the key
/// is no curve point or the signature does not verify.
pub fn verify_ed25519(
    public_key: &[u8; 32],
    message: &[u8],
    signature: &[u8; 64],
) -> Result<(), SignatureRefusal> {
    let key = VerifyingKey::from_bytes(public_key).map_err(SignatureRefusal::PublicKey)?;
    key.verify_strict(message, &Signature::from_bytes(signature))
        .map_err(SignatureRefusal::Signature)
}

/// Checks the ECDSA `signature`, `r ‖ s` as `WebCrypto` writes it, over `message` with SHA-256
/// under the P-256 `public_key`, its 65-byte uncompressed point. Fails with [`SignatureRefusal`]
/// when the key is no curve point or the signature does not read or verify.
fn verify_p256(
    public_key: &[u8; 65],
    message: &[u8],
    signature: &[u8],
) -> Result<(), SignatureRefusal> {
    let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(public_key)
        .map_err(SignatureRefusal::PublicKey)?;
    let signature =
        p256::ecdsa::Signature::from_slice(signature).map_err(SignatureRefusal::Signature)?;
    key.verify(message, &signature)
        .map_err(SignatureRefusal::Signature)
}

// The public key a signature is checked under, by its algorithm.
enum PublicKeyBytes<'a> {
    Ed25519(&'a [u8; 32]),
    P256(&'a [u8; 65]),
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    // One `Signer` trait signs with both keys: `ed25519-dalek` and `p256` share `signature` 3.
    use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
    use serde_json::{Value, json};

    use super::{SignatureRefusal, StatementSignerKey, verify_ed25519, verify_statement_signature};
    use crate::trust::canonical::canonical_bytes;
    use crate::trust_statement::{
        IdentityPublicKey, MachineIdentityKey, TrustStatement, TrustStatementSignature,
    };
    use crate::wire::base64::{Base64Array, STANDARD_BASE64};

    /// The small-order forgery: the identity point as the key and as the signature's `R`, with
    /// `S = 0`, so the lax check's `[S]B - [k]A` is the identity, whose encoding is `R`.
    fn forgery() -> ([u8; 32], [u8; 64]) {
        let mut public_key = [0_u8; 32];
        public_key[0] = 1;
        let mut signature = [0_u8; 64];
        signature[0] = 1;
        (public_key, signature)
    }

    /// The lax check takes the forgery and `verify_ed25519` refuses it, while a minted key's own
    /// signature verifies. Mutation: `verify_strict` swapped for `verify`, which takes the forgery.
    #[test]
    fn the_check_refuses_a_small_order_forgery_and_takes_a_real_signature() {
        let message = b"any statement";
        let (public_key, signature) = forgery();
        let lax_key = VerifyingKey::from_bytes(&public_key).expect("the identity point decodes");
        assert!(
            lax_key
                .verify(message, &Signature::from_bytes(&signature))
                .is_ok()
        );
        assert!(matches!(
            verify_ed25519(&public_key, message, &signature),
            Err(SignatureRefusal::Signature(_))
        ));

        let signing_key = SigningKey::from_bytes(&[7; 32]);
        let signed = signing_key.sign(message).to_bytes();
        let minted_key = signing_key.verifying_key().to_bytes();
        assert!(verify_ed25519(&minted_key, message, &signed).is_ok());
        assert!(matches!(
            verify_ed25519(&minted_key, b"another statement", &signed),
            Err(SignatureRefusal::Signature(_))
        ));
    }

    /// A `machine.renamed` statement naming the machine `name`.
    fn renamed_statement(name: &str) -> TrustStatement {
        serde_json::from_value(json!({
            "kind": "machine.renamed",
            "previousHash": "0".repeat(64),
            "issuedAt": "2026-01-01T00:00:00.000Z",
            "signatures": [{ "signer": "machine", "machineId": "machine-1", "signature": "AAAA" }],
            "machineId": "machine-1",
            "name": name,
        }))
        .expect("the statement reads")
    }

    fn read_signature(signature: Value) -> TrustStatementSignature {
        serde_json::from_value(signature).expect("the signature reads")
    }

    /// Mutations: either key's check answering `Ok` without verifying.
    #[test]
    fn each_signer_check_refuses_a_statement_changed_after_signing() {
        let signed_bytes = canonical_bytes(&renamed_statement("Studio"))
            .as_bytes()
            .to_vec();
        let changed_bytes = canonical_bytes(&renamed_statement("Kitchen"))
            .as_bytes()
            .to_vec();

        let machine_signing_key = SigningKey::from_bytes(&[7; 32]);
        let machine_key = MachineIdentityKey::Ed25519 {
            public_key: Base64Array::new(machine_signing_key.verifying_key().to_bytes()),
        };
        let machine_signature = read_signature(json!({
            "signer": "machine",
            "machineId": "machine-1",
            "signature": STANDARD_BASE64.encode(machine_signing_key.sign(&signed_bytes).to_bytes()),
        }));

        let device_signing_key =
            p256::ecdsa::SigningKey::from_slice(&[7; 32]).expect("seven is a P-256 scalar");
        let point = device_signing_key.verifying_key().to_sec1_point(false);
        let device_key = IdentityPublicKey::P256 {
            public_key: Base64Array::new(
                <[u8; 65]>::try_from(point.as_bytes()).expect("an uncompressed point is 65 bytes"),
            ),
        };
        let device_signed: p256::ecdsa::Signature = device_signing_key.sign(&signed_bytes);
        let device_signature = read_signature(json!({
            "signer": "device",
            "deviceId": "phone-1",
            "signature": STANDARD_BASE64.encode(device_signed.to_bytes()),
        }));

        for (signature, key) in [
            (
                &machine_signature,
                StatementSignerKey::Machine(&machine_key),
            ),
            (&device_signature, StatementSignerKey::Device(&device_key)),
        ] {
            assert!(verify_statement_signature(&signed_bytes, signature, key).is_ok());
            assert!(matches!(
                verify_statement_signature(&changed_bytes, signature, key),
                Err(SignatureRefusal::Signature(_))
            ));
        }
    }
}
