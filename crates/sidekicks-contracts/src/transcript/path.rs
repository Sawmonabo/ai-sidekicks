//! Paths in a reply are candidates. Only the session's file system can confirm them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifacts::id::ArtifactId;
use crate::free_form_string::FilesystemPath;
use crate::release_manifest::Sha256Hex;
use crate::repo::git_reads::{ReviewCheckout, ReviewFileOffer};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;

ts_constants! {
    /// A batch fits one distribution frame even with fully escaped paths in both directions.
    pub const TRANSCRIPT_PATH_BATCH: usize = 128;
}

/// Resolve names from a reply or check one open saved version against its original workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum TranscriptPathResolveRequest {
    /// Reply links and tool paths never grant editor access.
    Paths {
        /// The session whose workspace the reply describes.
        session_id: SessionId,
        /// The names as written, including any line or column suffix.
        paths: BoundedVec<FilesystemPath, 1, TRANSCRIPT_PATH_BATCH>,
        /// A tool names a literal path, even when it ends in a colon and digits.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        literal: Option<True>,
    },
    /// An open saved version can offer an editor action only for its own mount and literal path.
    Artifact {
        /// The session showing the version.
        session_id: SessionId,
        /// The displayed manifest.
        artifact_id: ArtifactId,
        /// Its literal workspace path.
        path: FilesystemPath,
        /// Whether the open view needs an offer or only a fresh presence check.
        action: SavedPathAction,
    },
}

/// Why a saved version is checking its original path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SavedPathAction {
    /// Opening a saved version can offer a file on an available disk.
    Offer,
    /// Only a person's retry may start a stopped distribution.
    Retry,
    /// A watch refresh never asks for an editor grant.
    Presence,
}

/// Only a verified absence on the owning disk may mark a saved path deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SavedPathPresence {
    /// Nothing remains at the saved path.
    Deleted,
    /// Check a retained grant against this entry without issuing another.
    Present {
        /// The same file identity that an active read binds to its offer.
        entry: Sha256Hex,
    },
}

impl TranscriptPathResolveRequest {
    /// The session whose live working folder must be checked.
    pub fn session_id(&self) -> SessionId {
        match self {
            Self::Paths { session_id, .. } | Self::Artifact { session_id, .. } => *session_id,
        }
    }
}

/// A regular file in this workspace, with one-based coordinates when the reply supplied them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptFile {
    /// The path relative to the checkout, as the diff and artifact list spell it.
    pub path: FilesystemPath,
    /// The first line to reveal.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub line: Option<SafeInt<1>>,
    /// The column on that line.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub column: Option<SafeInt<1>>,
    /// Only a requested, checked file can back an editor grant.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ReviewFileOffer")]
    pub open_file: Option<ReviewFileOffer>,
}

/// A candidate and its target. A missing or outside name never carries a checked file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptPath {
    /// The candidate, unchanged.
    pub path: FilesystemPath,
    /// The checked file, or null.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<TranscriptFile>")]
    pub file: Option<TranscriptFile>,
    /// A literal name, when missing or different from the checked file, in checkout coordinates
    /// for matching an existing change such as a deletion or symlink. Grants no file access.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub change_candidate: Option<FilesystemPath>,
    /// A verified deletion or a passive recheck of a saved file. Never grants access.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SavedPathPresence")]
    pub presence: Option<SavedPathPresence>,
}

/// One answer per candidate, in request order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptPathResolveResponse {
    /// The workspace and checkout the daemon checked.
    pub checkout: ReviewCheckout,
    /// Only an open saved version reports the count from its own mount and path.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub version_count: Option<SafeInt<1>>,
    /// The names and the files they refer to.
    pub paths: Vec<TranscriptPath>,
}

/// TypeScript declarations for reply file links.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "transcript/path",
    doc: "Workspace files named in conversation.",
    definitions: &[
        Definition::read::<SavedPathAction>(),
        Definition::read::<SavedPathPresence>(),
        Definition::read::<TranscriptPathResolveRequest>(),
        Definition::read::<TranscriptFile>(),
        Definition::read::<TranscriptPath>(),
        Definition::read::<TranscriptPathResolveResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
