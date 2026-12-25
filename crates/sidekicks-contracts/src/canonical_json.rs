//! RFC 8785 canonical bytes (the JSON Canonicalization Scheme): the one place a JSON value becomes
//! the bytes a hash or a signature is taken over, and the SHA-256 of those bytes, so every crate
//! and the control plane hash one value the same way.

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::release_manifest::Sha256Hex;

/// The deepest container nesting [`canonicalize_json`] serializes, `{}` being depth 1. The
/// serializer recurses, so a deeper value is refused before it reaches the stack.
const CANONICAL_JSON_MAX_DEPTH: usize = 64;

/// The UTF-8 bytes of an RFC 8785 canonicalization; only this module makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalBytes(Vec<u8>);

impl CanonicalBytes {
    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The lower-case hex SHA-256 of the bytes.
    pub fn digest(&self) -> Sha256Hex {
        let digest = base16ct::lower::encode_string(&Sha256::digest(&self.0));
        Sha256Hex::new(digest).expect("a SHA-256 in lower-case hex matches its pattern")
    }
}

/// Why a value has no canonical bytes. Each guard refuses on its own variant, and none quotes the
/// value, which may carry a person's words.
#[derive(Debug, thiserror::Error)]
pub enum CanonicalizationRefusal {
    /// The value nests containers deeper than `CANONICAL_JSON_MAX_DEPTH`.
    #[error("the value nests containers deeper than {CANONICAL_JSON_MAX_DEPTH} levels")]
    TooDeep,
    /// The serializer refused the value.
    #[error("the RFC 8785 serializer refused the value")]
    Serializer(#[from] serde_json::Error),
}

/// `value`'s RFC 8785 bytes. Refuses a value nesting containers deeper than
/// `CANONICAL_JSON_MAX_DEPTH`, and one the serializer refuses.
pub fn canonicalize_json(value: &Value) -> Result<CanonicalBytes, CanonicalizationRefusal> {
    check_json_depth(value)?;
    Ok(CanonicalBytes(serde_json_canonicalizer::to_vec(value)?))
}

/// The lower-case hex SHA-256 of `value`'s RFC 8785 bytes: key order does not change it, array
/// order does. Refuses what [`canonicalize_json`] refuses.
pub fn digest_canonical_json(value: &Value) -> Result<Sha256Hex, CanonicalizationRefusal> {
    Ok(canonicalize_json(value)?.digest())
}

/// Checks the container nesting limit of [`canonicalize_json`] without serializing the value.
/// The iterative walk returns [`CanonicalizationRefusal::TooDeep`] on excessive nesting.
pub fn check_json_depth(value: &Value) -> Result<(), CanonicalizationRefusal> {
    let is_container = |node: &&Value| node.is_array() || node.is_object();
    let mut pending = vec![(value, 1)];
    while let Some((node, depth)) = pending.pop() {
        match node {
            Value::Array(_) | Value::Object(_) if depth > CANONICAL_JSON_MAX_DEPTH => {
                return Err(CanonicalizationRefusal::TooDeep);
            }
            Value::Array(items) => {
                pending.extend(
                    items
                        .iter()
                        .filter(is_container)
                        .map(|item| (item, depth + 1)),
                );
            }
            Value::Object(members) => {
                pending.extend(
                    members
                        .values()
                        .filter(is_container)
                        .map(|member| (member, depth + 1)),
                );
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::digest_canonical_json;

    // A digest is taken over the canonical bytes: an object's key order does not change it, and
    // an array's order does. Killed by hashing the value's serde bytes, which keep key order, and
    // by sorting arrays before hashing.
    #[test]
    fn a_digest_follows_array_order_and_not_key_order() {
        let digest = |value: Value| digest_canonical_json(&value).expect("the value is canonical");

        assert_eq!(
            digest(json!({"b": 1, "a": 2})),
            digest(json!({"a": 2, "b": 1}))
        );
        assert_ne!(digest(json!([1, 2])), digest(json!([2, 1])));
    }
}
