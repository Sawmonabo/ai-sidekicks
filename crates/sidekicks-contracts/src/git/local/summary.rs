//! Working change counts and the Inspector's paths, without full patches.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::repo::git_reads::ReviewCheckout;
use crate::session::id::SessionId;
use crate::wire::integer::SafeInt;

/// Selects whether the checkout's totals should carry a line for each changed file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitDiffSummaryRequest {
    /// The session whose working folder to compare.
    pub session_id: SessionId,
    /// Include changed paths for the Inspector.
    pub include_paths: bool,
}

/// One path in the working comparison, without the patch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitDiffPath {
    /// The destination of a rename, or the deleted path.
    pub path: FilesystemPath,
    /// Lines added.
    pub additions: SafeInt<0>,
    /// Lines deleted.
    pub deletions: SafeInt<0>,
}

/// Working changes. A file can change without any text edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitDiffSummaryResponse {
    /// Lines added.
    pub additions: SafeInt<0>,
    /// Lines deleted.
    pub deletions: SafeInt<0>,
    /// Changed files, including binary and unreadable files.
    pub files: SafeInt<0>,
    /// The checkout to require when selecting one of the requested paths.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ReviewCheckout")]
    pub checkout: Option<ReviewCheckout>,
    /// The changed paths when requested.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<GitDiffPath>")]
    pub paths: Option<Vec<GitDiffPath>>,
}
