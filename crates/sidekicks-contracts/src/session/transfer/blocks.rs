//! Bounded inventory pages and binary repairs for one authorized session transfer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::SessionTransferId;
use crate::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::release_manifest::Sha256Hex;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::attachment::Bytes;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;

/// One receipt uses the nonnegative bits of a SQLite integer.
pub const TRANSFER_PAGE_SIZE: usize = i64::BITS as usize - 1;

/// A file position, including a single entry for an empty file.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTransferBlock {
    /// Portable staging key from the operation's fixed set of payload names.
    pub payload: FreeFormText<96>,
    /// Whole file length.
    pub size: SafeInt<0>,
    /// Zero-based chunk number within this file.
    pub index: SafeInt<0>,
    /// SHA-256 over exactly this chunk.
    pub digest: Sha256Hex,
    /// SHA-256 over the entire payload, present on its last entry only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub whole: Option<Sha256Hex>,
}

/// The final page's digest commits to all earlier pages. Present pages last to first.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferInventoryRequest {
    /// Original reservation.
    pub transfer_id: SessionTransferId,
    /// Zero-based page number.
    pub number: SafeInt<0>,
    /// Total bytes before this page.
    pub preceding_bytes: SafeInt<0>,
    /// Canonical digest of the preceding page, absent only on page zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Sha256Hex")]
    pub previous: Option<Sha256Hex>,
    /// Consecutive positions in payload and chunk order.
    pub blocks: BoundedVec<SessionTransferBlock, 1, TRANSFER_PAGE_SIZE>,
}

/// Reconcile only a page admitted under this operation's authenticated inventory.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferPage {
    /// Original reservation.
    pub transfer_id: SessionTransferId,
    /// Zero-based page number.
    pub number: SafeInt<0>,
    /// Canonical inventory page digest.
    pub digest: Sha256Hex,
}

/// One contiguous run of positions within a single page.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionTransferRange {
    /// First position, inclusive.
    pub start: BoundedInt<0, { count_bound(TRANSFER_PAGE_SIZE) - 1 }>,
    /// First position past this run.
    pub end: BoundedInt<1, { count_bound(TRANSFER_PAGE_SIZE) }>,
}

/// Only missing or damaged positions, in order.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferGapsResponse {
    /// Empty for an intact page.
    pub missing: BoundedVec<SessionTransferRange, 0, TRANSFER_PAGE_SIZE>,
}

/// Fill one part of a missing run. Small payloads may share one attachment.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTransferSendRequest {
    /// Approved inventory page.
    pub page: SessionTransferPage,
    /// Positions whose exact lengths partition the attachment.
    pub range: SessionTransferRange,
    /// Captured bytes in order.
    pub bytes: Bytes<1, ARTIFACT_CHUNK_MAX_BYTES>,
}

methods! {
    /// Restricted to the linked machine that reserved this incoming transfer.
    pub const SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS = [
        /// Admit a page bound to the prepared inventory.
        SessionTransferInventory = mutation "session.transfer.inventory" {
            mutating: true, params: SessionTransferInventoryRequest, result: EmptyPayload,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Recheck the staged bytes and replace the page receipt.
        SessionTransferGaps = mutation "session.transfer.gaps" {
            mutating: true, params: SessionTransferPage, result: SessionTransferGapsResponse,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
        /// Record checked positions after the write is durable.
        SessionTransferSend = mutation "session.transfer.send" {
            mutating: true, params: SessionTransferSendRequest, result: EmptyPayload,
            refusals: [MachinePermissionDenied, SessionChangeRefused],
        },
    ];
}

/// Machine-to-machine inventory and repair methods.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/transfer/blocks",
    doc: "Recover missing bytes of an approved session transfer.",
    definitions: &[
        Definition::read::<SessionTransferBlock>(),
        Definition::read::<SessionTransferInventoryRequest>(),
        Definition::read::<SessionTransferPage>(),
        Definition::read::<SessionTransferRange>(),
        Definition::read::<SessionTransferGapsResponse>(),
        Definition::read::<SessionTransferSendRequest>(),
    ],
    constants: &[],
    method_tables: &[&SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS],
};
