//! Paths in a reply are candidates. Only the session's file system can confirm them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::repo::git_reads::ReviewCheckout;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;

ts_constants! {
    /// A batch fits one distribution frame even with fully escaped paths in both directions.
    pub const TRANSCRIPT_PATH_BATCH: usize = 128;
}

/// Check a batch against the session's current workspace, without opening any file in an editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptPathResolveRequest {
    /// The session whose workspace the reply describes.
    pub session_id: SessionId,
    /// The names as written, including any line or column suffix.
    pub paths: BoundedVec<FilesystemPath, 1, TRANSCRIPT_PATH_BATCH>,
    /// A tool or artifact names a literal path, even when it ends in a colon and digits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub literal: Option<True>,
    /// An explicit editor action also asks for a path the desktop can grant.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub offer: Option<True>,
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
    /// Only a requested, checked absolute path can back an editor grant.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub open_path: Option<FilesystemPath>,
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
}

/// One answer per candidate, in request order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TranscriptPathResolveResponse {
    /// The workspace and checkout the daemon checked.
    pub checkout: ReviewCheckout,
    /// The names and the files they refer to.
    pub paths: Vec<TranscriptPath>,
}

/// TypeScript declarations for reply file links.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "transcript/path",
    doc: "Workspace files named in conversation.",
    definitions: &[
        Definition::read::<TranscriptPathResolveRequest>(),
        Definition::read::<TranscriptFile>(),
        Definition::read::<TranscriptPath>(),
        Definition::read::<TranscriptPathResolveResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
