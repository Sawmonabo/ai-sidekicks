//! The content hashes a workflow run records and the editor compares with its draft.

use serde_json::Value;

use super::document::WorkflowContentHash;
use crate::canonical_json::{CanonicalBytes, CanonicalizationRefusal, canonicalize_json};
use crate::wire::text::NonEmptyText;

impl WorkflowContentHash {
    /// Hashes the canonical bytes a version stores, including the algorithm in the wire value.
    pub fn from_canonical(bytes: &CanonicalBytes) -> Self {
        let hash = format!("b3:{}", blake3::hash(bytes.as_bytes()).to_hex());
        Self(NonEmptyText::new(hash).expect("a content hash starts with its prefix"))
    }
}

/// Hashes a value independent of key order. Refuses values the canonicalizer cannot encode.
pub fn hash_canonical_json(value: &Value) -> Result<WorkflowContentHash, CanonicalizationRefusal> {
    Ok(WorkflowContentHash::from_canonical(&canonicalize_json(
        value,
    )?))
}
