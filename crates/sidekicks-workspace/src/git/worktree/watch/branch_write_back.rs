//! The branch write-back: a branch changed in a working folder outside the app is written to the
//! record of every session standing there whose recorded branch differs.

use std::borrow::Cow;
use std::error::Error;
use std::path::Path;
use std::sync::LazyLock;

use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::{VcsType, WorkspaceState};
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::worktree::events::SessionBranchChangedPayload;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::session::appender::SessionEventLinkage;

use super::tree_state::{checked_tree, read_standing_tree};
use super::{WatchTarget, WatcherShared};
use crate::git::process::GitRunner;
use crate::git::worktree::occupancy::{StandingSession, standing_folder, workspace_tree_id};
use crate::git::worktree::reads::read_current_branch;

// The session may have switched folders between the Git read and the
// event append. Even a personal checkout needs the same workspace and path.
static STILL_WATCHING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM workspaces AS viewer WHERE viewer.id = @workspace
            AND viewer.session_id = @session AND viewer.repo_mount_id = @mount
            AND viewer.state <> '{}' AND {} IS @tree AND {} = @checkout",
        <&'static str>::from(WorkspaceState::Archived),
        workspace_tree_id("viewer"),
        standing_folder("viewer"),
    )
});

/// The branch a folder was last seen on, and the check that writes a new one back.
#[derive(Default)]
pub(super) struct BranchWriteBack {
    // Whether a check has written every standing session back.
    has_seen: bool,
    // The branch that check read, `None` while HEAD was detached.
    last_seen: Option<String>,
}

impl BranchWriteBack {
    /// Reads the folder `key`'s branch and, when it differs from the one last seen, appends
    /// `session.branch.changed` for each session standing there whose recorded branch differs.
    /// The branch counts as seen only once every append succeeded, so the next HEAD change tries a
    /// failed one again; every failure is logged, and the other sessions still get theirs.
    pub(super) async fn check(&mut self, shared: &WatcherShared, key: &Path, target: &WatchTarget) {
        let branch = if target.vcs_type == VcsType::None {
            None
        } else {
            match read_current_branch(&shared.deps.git, target.place.as_ref(), &target.folder).await
            {
                Ok(branch) => branch,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a working folder's branch could not be read, so a branch changed there is \
                         not written back yet"
                    );
                    return;
                }
            }
        };
        if self.has_seen && self.last_seen == branch {
            return;
        }
        let branch_name = match branch.clone().map(GitRefName::new).transpose() {
            Ok(branch_name) => branch_name,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's branch has a name no record holds, so it is not written \
                     back"
                );
                return;
            }
        };
        let occupancy = match shared
            .deps
            .occupancy
            .read(
                &shared.deps.git,
                target.place.as_ref(),
                &target.repo_mount_id,
            )
            .await
        {
            Ok(occupancy) => occupancy,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the sessions standing in a working folder could not be read, so a branch \
                     changed there is not written back yet"
                );
                return;
            }
        };
        let mut has_failed = false;
        for session in occupancy.standing_by_folder.get(key).into_iter().flatten() {
            if session.recorded_branch.as_ref().map(GitRefName::as_str) == branch.as_deref() {
                continue;
            }
            let Some(guards) = standing_guards(shared, &shared.deps.git, target, session).await
            else {
                has_failed = true;
                continue;
            };
            let linkage = SessionEventLinkage {
                transactional_prelude: guards,
                ..SessionEventLinkage::default()
            };
            let payload = SessionBranchChangedPayload {
                session_id: session.session_id,
                repo_mount_id: target.repo_mount_id,
                worktree_id: session.worktree_id,
                branch: branch_name.clone(),
                previous_branch: session.recorded_branch.clone(),
            };
            if let Err(error) = shared
                .deps
                .events
                .emit_branch_changed(payload, linkage)
                .await
            {
                has_failed = true;
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a branch changed in a working folder could not be written to a session's \
                     record; the next change of its HEAD tries again"
                );
            }
        }
        if !has_failed {
            self.has_seen = true;
            self.last_seen = branch;
        }
    }
}

/// Confirm the checkout still stands here and keep the session on it through publication.
pub(super) async fn standing_guards(
    shared: &WatcherShared,
    git: &GitRunner,
    target: &WatchTarget,
    session: &StandingSession,
) -> Option<Vec<WriteStatement>> {
    let id = session.worktree_id.map(|tree| tree.text());
    let mut guards = vec![WriteStatement {
        sql: Cow::Borrowed(STILL_WATCHING.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@workspace", session.workspace_id.text().as_str()),
            text_binding("@session", session.session_id.text().as_str()),
            text_binding("@mount", target.repo_mount_id.text().as_str()),
            nullable_text_binding("@tree", id.as_ref().map(UuidText::as_str)),
            text_binding("@checkout", &target.folder.to_string_lossy()),
        ]),
        expected_row_count: Some(1),
    }];
    if let Some(id) = session.worktree_id {
        let tree = match read_standing_tree(shared, target).await {
            Ok(Some(tree)) if tree.row.id == id => tree,
            Ok(_) => {
                return None;
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the watched session's checkout could not be read"
                );
                return None;
            }
        };
        guards.push(checked_tree(git, &tree.row).await?);
    }
    Some(guards)
}
