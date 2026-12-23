//! Command approvals the app can request on this machine.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

/// How agents may send commands to a shared terminal. A sandboxed run stays inside its sandbox.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SharedShellMode {
    /// Follow the run's permission level, including the extra prompts selected for YOLO.
    ByLevel,
    /// Ask before every command outside a sandbox, even at YOLO.
    Ask,
    /// Prevent agents from running commands in shared terminals.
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
    /// Which Git operations require one-time approval instead of a remembered allow.
    pub git: GitApprovalSettings,
    /// Access to shared terminals for agent commands.
    pub shared_shell: SharedShellMode,
    /// Ask before removal commands in a shared terminal at YOLO.
    pub yolo_confirm_removals: bool,
    /// Ask about commands the app cannot classify in a shared terminal at YOLO.
    pub yolo_confirm_unknown: bool,
    /// Ask about the selected Git operations in shared terminals and workflows at YOLO.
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
