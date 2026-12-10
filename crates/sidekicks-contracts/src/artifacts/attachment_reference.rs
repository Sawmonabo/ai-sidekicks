//! The attachments a message carries: artifact ids in the order they were staged, and each one as a
//! reader draws it, the staged file's summary or the marker in the place of a file whose stored
//! copy no longer reads.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifacts::id::ArtifactId;
use crate::session::draft::SessionAttachmentSummary;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::Never;

/// A message's attachments: artifact ids, kept in the order the sender staged them. How many a
/// message carries is what the daemon and the provider accept, never a count of the app's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct AttachmentReferenceList(pub Vec<ArtifactId>);

/// Why an attachment could not be bound to its stored copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum UnresolvedAttachmentCause {
    /// The session holds no stored copy of it.
    Deleted,
    /// Its stored record is damaged and does not read, so its copy cannot be found.
    Unreadable,
}

/// The marker in the place of an attachment the daemon could not bind to its stored copy, so a
/// list keeps its length and order and its reader reads why the file is missing. It carries none
/// of a stored file's members, so a reader tells the two apart by `fileName`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UnresolvedAttachmentMarker {
    /// The attachment's artifact.
    pub artifact_id: ArtifactId,
    /// Why it could not be bound.
    pub cause: UnresolvedAttachmentCause,
    /// Never present: a missing file has no stored name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub file_name: Option<Never>,
    /// Never present: a missing file has no media type read from its bytes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub mime_type: Option<Never>,
    /// Never present: a missing file has no measured size.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub size_bytes: Option<Never>,
}

/// One of a message's files as a reader draws it: the staged file's summary, or the marker in its
/// place where its stored copy no longer reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum MessageAttachmentSummary {
    /// The file as the daemon holds it.
    Stored(SessionAttachmentSummary),
    /// The marker in the place of a file whose stored copy no longer reads.
    Unresolved(UnresolvedAttachmentMarker),
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "artifacts/attachment-reference",
    doc: "The attachments a message carries: artifact ids in the order they were staged, and each \
          one as a reader draws it, the staged file's summary or the marker in the place of a \
          file whose stored copy no longer reads.",
    definitions: &[
        Definition::read::<AttachmentReferenceList>(),
        Definition::read::<UnresolvedAttachmentCause>(),
        Definition::read::<UnresolvedAttachmentMarker>(),
        Definition::read::<MessageAttachmentSummary>(),
    ],
    constants: &[],
    method_tables: &[],
};
