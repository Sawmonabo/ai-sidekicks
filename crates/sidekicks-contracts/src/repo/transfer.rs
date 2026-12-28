//! The file choices a person approves before moving or copying a session.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::release_manifest::Sha256Hex;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;

/// A name relative to the checkout. A file edited after staging has both change flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent Git status flags"
)]
pub struct WorkspaceTransferFile {
    /// The exact relative name, with slashes even when the source uses drive letters.
    pub path: FilesystemPath,
    /// The index differs from the current commit.
    pub staged: bool,
    /// The working version differs from the index.
    pub unstaged: bool,
    /// A new file requiring selection, or a plain folder's file.
    pub untracked: bool,
    /// Excluded by the source. Never eligible for transfer.
    pub ignored: bool,
    /// Absent in the index or the working tree.
    pub deleted: bool,
}

/// What can move with the session, including ignored names for disclosure alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkspaceTransferPreview {
    /// A Git checkout carries its commit and index alongside the selected files.
    pub git: bool,
    /// Commits reachable from HEAD but from no local remote-tracking ref.
    pub local_commits: SafeInt<0>,
    /// Staged, unstaged, selectable and excluded entries.
    pub files: Vec<WorkspaceTransferFile>,
    /// The source selection the service must check again at capture.
    pub revision: Sha256Hex,
}

/// The approved preview and explicit additions. Git always includes tracked changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct WorkspaceTransferSelection {
    /// The exact source preview.
    pub revision: Sha256Hex,
    /// Selected new files only. A plain folder has no implicit selections.
    pub files: Vec<FilesystemPath>,
}

/// The file choices shared with the desktop.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "repo/transfer",
    doc: "Workspace changes and file selection for a session move or copy.",
    definitions: &[
        Definition::read::<WorkspaceTransferFile>(),
        Definition::read::<WorkspaceTransferPreview>(),
        Definition::read::<WorkspaceTransferSelection>(),
    ],
    constants: &[],
    method_tables: &[],
};
