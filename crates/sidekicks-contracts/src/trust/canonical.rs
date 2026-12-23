//! A statement's canonical bytes (RFC 8785), the hash the chain names it by, and the challenge a
//! passkey signs it through, so every machine and the control plane read one statement the same
//! way.

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::canonical_json::{CanonicalBytes, canonicalize_json};
use crate::trust_statement::{ChainStatement, TrustStatementHash};
use crate::webauthn::ceremony::WebAuthnChallenge;

/// The member every signature leaves out, since it holds the signatures themselves.
const SIGNATURES_MEMBER: &str = "signatures";

/// The bytes every signature of `statement` is over: its RFC 8785 canonical JSON without its
/// `signatures` member.
pub fn canonical_bytes<S: ChainStatement>(statement: &S) -> CanonicalBytes {
    canonicalize_json(&unsigned_members(statement))
        .expect("a statement nests a few levels and canonicalizes")
}

/// The SHA-256 of `statement`'s canonical bytes, the hash the next statement names it by.
pub fn statement_hash<S: ChainStatement>(statement: &S) -> TrustStatementHash {
    hash_canonical_bytes(&canonical_bytes(statement))
}

/// The statement hash of `bytes`, a statement's canonical bytes already made, so a check that
/// holds them hashes without canonicalizing the statement again.
pub fn hash_canonical_bytes(bytes: &CanonicalBytes) -> TrustStatementHash {
    TrustStatementHash::new(bytes.digest().as_str().to_owned())
        .expect("a SHA-256 in lowercase hex is a statement hash")
}

/// The challenge a passkey signs a statement through: SHA-256 of the `nonce` (32 bytes) and the
/// 32 bytes of `statement_hash`, so the assertion binds that statement and no other.
pub fn passkey_challenge(nonce: &[u8], statement_hash: &TrustStatementHash) -> WebAuthnChallenge {
    let hash = base16ct::lower::decode_vec(statement_hash.as_str())
        .expect("a statement hash is 64 lowercase hex digits");
    bound_challenge(nonce, &hash)
}

/// A passkey challenge bound to a 32-byte nonce and a statement hash or decoded PKCE challenge.
pub fn bound_challenge(nonce: &[u8], hash: &[u8]) -> WebAuthnChallenge {
    let challenge = Sha256::new()
        .chain_update(nonce)
        .chain_update(hash)
        .finalize();
    WebAuthnChallenge::encode(&challenge).expect("32 bytes are 43 base64url characters")
}

// The statement's JSON object without its `signatures` member.
fn unsigned_members<S: ChainStatement>(statement: &S) -> Value {
    let mut members = serde_json::to_value(statement).expect("a statement writes as JSON");
    members
        .as_object_mut()
        .expect("a statement writes as a JSON object")
        .remove(SIGNATURES_MEMBER);
    members
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{canonical_bytes, statement_hash};
    use crate::trust_statement::TrustStatement;

    fn read(statement: Value) -> TrustStatement {
        serde_json::from_value(statement).expect("the statement reads")
    }

    /// Mutations: hashing `serde_json::to_vec`, which keeps the struct's member order, or keeping
    /// `signatures`.
    #[test]
    fn canonical_bytes_leave_out_signatures_and_ignore_member_order() {
        let previous_hash = "0".repeat(64);
        let statement = read(json!({
            "kind": "machine.renamed",
            "previousHash": previous_hash,
            "issuedAt": "2026-01-01T00:00:00.000Z",
            "signatures": [{ "signer": "machine", "machineId": "machine-1", "signature": "AAAA" }],
            "machineId": "machine-1",
            "name": "Studio",
        }));
        let resigned = read(json!({
            "kind": "machine.renamed",
            "previousHash": previous_hash,
            "issuedAt": "2026-01-01T00:00:00.000Z",
            "signatures": [{ "signer": "machine", "machineId": "machine-1", "signature": "BBBB" }],
            "machineId": "machine-1",
            "name": "Studio",
        }));
        let renamed = read(json!({
            "kind": "machine.renamed",
            "previousHash": previous_hash,
            "issuedAt": "2026-01-01T00:00:00.000Z",
            "signatures": [{ "signer": "machine", "machineId": "machine-1", "signature": "AAAA" }],
            "machineId": "machine-1",
            "name": "Kitchen",
        }));

        // Pinned bytes in sorted member order, which `serde_json::to_vec`'s struct order misses.
        let expected = format!(
            "{{\"issuedAt\":\"2026-01-01T00:00:00.000Z\",\"kind\":\"machine.renamed\",\
             \"machineId\":\"machine-1\",\"name\":\"Studio\",\"previousHash\":\"{previous_hash}\"}}"
        );
        assert_eq!(
            String::from_utf8(canonical_bytes(&statement).as_bytes().to_vec())
                .expect("canonical JSON is UTF-8"),
            expected
        );
        assert_eq!(statement_hash(&statement), statement_hash(&resigned));
        assert_ne!(statement_hash(&statement), statement_hash(&renamed));
    }
}
