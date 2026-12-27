//! Command approvals the app can request on this machine.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

/// Shared terminal access. Both enabled modes require the person to confirm one action on one
/// terminal at every permission level. Sandboxed runs stay inside their own sandbox.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SharedShellMode {
    /// At YOLO, add the selected removal and unknown-command warnings to the request.
    ByLevel,
    /// Ask without the optional YOLO warnings.
    Ask,
    /// Prevent agents from accessing shared terminals.
    Disabled,
}

/// Git operations that require one-time approval when the provider asks.
/// Turning a switch off lets the normal rules apply without granting permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each Git operation has an independent switch in the settings file"
)]
pub struct GitApprovalSettings {
    /// Forced pushes, including `--force-with-lease`, and remote deletions.
    pub push: bool,
    /// Forced branch deletion.
    pub branch: bool,
    /// `reset --hard`.
    pub reset: bool,
    /// Forced checkout or checkout of paths.
    pub checkout: bool,
    /// `switch --force`.
    pub switch: bool,
    /// Restore files in the worktree.
    pub restore: bool,
    /// Forced removal of untracked files.
    pub clean: bool,
    /// `stash drop` and `stash clear`.
    pub stash: bool,
    /// Forced worktree removal.
    pub worktree: bool,
    /// Reflog deletion and expiration.
    pub reflog: bool,
    /// `gc --prune=now`.
    pub gc: bool,
    /// `prune`.
    pub prune: bool,
    /// `update-ref -d`.
    pub update_ref: bool,
    /// `rebase`.
    pub rebase: bool,
    /// `commit --amend`.
    pub amend: bool,
}

impl Default for GitApprovalSettings {
    fn default() -> Self {
        Self {
            push: true,
            branch: true,
            reset: true,
            checkout: true,
            switch: true,
            restore: true,
            clean: true,
            stash: true,
            worktree: true,
            reflog: true,
            gc: true,
            prune: true,
            update_ref: true,
            rebase: false,
            amend: false,
        }
    }
}

/// When the app asks about commands. Provider and organization policies still apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandApprovalSettings {
    /// Which Git operations a standing allow cannot answer. These also identify risky Git
    /// operations on shared terminal requests in both enabled modes.
    pub git: GitApprovalSettings,
    /// Whether agents may request shared terminal access and which warnings apply.
    pub shared_shell: SharedShellMode,
    /// Warn about file removal on a YOLO terminal request in `byLevel` mode.
    pub yolo_confirm_removals: bool,
    /// Warn about unidentified commands on a YOLO terminal request in `byLevel` mode.
    pub yolo_confirm_unknown: bool,
    /// Require one-time approval for selected Git operations in workflows at YOLO.
    pub yolo_confirm_git: bool,
}

impl Default for CommandApprovalSettings {
    fn default() -> Self {
        Self {
            git: GitApprovalSettings::default(),
            shared_shell: SharedShellMode::ByLevel,
            yolo_confirm_removals: true,
            yolo_confirm_unknown: true,
            yolo_confirm_git: false,
        }
    }
}
