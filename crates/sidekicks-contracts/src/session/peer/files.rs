//! Attachment transport between registered machines. Neither side supplies a path to the other.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::send::PeerRoute;
use crate::artifacts::ingest::ArtifactIngestWriteRequest;
use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::text::{BoundedText, NonEmptyText};

/// The same immutable file description belongs to the upload and the final message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerFile {
    /// Unique even for two files with identical names or content.
    pub key: ClientUuid,
    /// Normalized last component only.
    pub file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// Bytes staged when the sender accepted the message.
    pub size: SafeInt<0>,
    /// The artifact pipeline's SHA-256 over those bytes.
    pub content_hash: NonEmptyText,
}

/// Omit the part to open or resume this exact file. The receiver supplies the stream
/// id and saved byte count. Each subsequent part uses that id and the artifact chunk bound.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PeerFileWrite {
    /// Bound by the owner to the authenticated sending computer and its key.
    pub route: PeerRoute,
    /// Unchanged across reconnects.
    pub file: PeerFile,
    /// Bytes for this position in the selected upload.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ArtifactIngestWriteRequest")]
    pub part: Option<ArtifactIngestWriteRequest>,
}
