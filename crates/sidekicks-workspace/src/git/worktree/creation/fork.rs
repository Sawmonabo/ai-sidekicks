//! Reserving a checkout before its session exists. The provider needs a real working folder
//! to copy into. The tree stays in creating until the new session and its history commit.

use std::error::Error;
use std::path::Path;

use notify::Watcher;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventDraftError, SessionEventLinkage,
};

use super::{
    CreateWorktreeInput, MadeTree, NameCollision, WorktreeCreationError, WorktreeCreator,
    WorktreeNameRequest, branch_ref_name, event_input, with_undo_failures,
};
use crate::git::worktree::event_emitter::creation_drafts;
use crate::git::worktree::naming::suggest_tail_for;
use crate::git::worktree::rows::{AttachedMountRow, MARK_READY_SQL, transition_statement};

/// A made checkout whose session has yet to be recorded. Append its binding in the session's
/// birth or call [`WorktreeCreator::discard_fork`] when the birth fails.
pub struct ForkWorktree {
    input: CreateWorktreeInput,
    mount: AttachedMountRow,
    tree: MadeTree,
}

impl ForkWorktree {
    /// The id the new session can return to its caller.
    pub fn id(&self) -> WorktreeId {
        self.input.worktree_id
    }

    /// Where to open the provider's conversation and put back the fork's files.
    pub fn folder(&self) -> &Path {
        &self.tree.name.folder_path
    }

    /// Records the tree and transitions it to ready with the session, preserving the sequence
    /// numbers of the log prefix already in `appends`.
    pub fn append_binding(
        &self,
        appends: &mut Vec<(SessionEventDraft, SessionEventLinkage)>,
    ) -> Result<(), SessionEventDraftError> {
        let (created, bound) = creation_drafts(event_input(&self.input, self.id()), None)?;
        appends.push((created, SessionEventLinkage::default()));
        appends.push((
            bound,
            SessionEventLinkage {
                transactional_prelude: vec![transition_statement(
                    MARK_READY_SQL.as_str(),
                    &self.id(),
                    &WireInstant::now(),
                    Some(1),
                )],
                ..SessionEventLinkage::default()
            },
        ));
        Ok(())
    }
}

impl<W: Watcher + Send + 'static> WorktreeCreator<W> {
    /// Suggests a branch from the selected turn's prompt in the parent session's name pattern.
    pub async fn fork_name(
        &self,
        repo_mount_id: &RepoMountId,
        parent_id: &SessionId,
        prompt: &str,
    ) -> Result<GitRefName, WorktreeCreationError> {
        let mut tail = suggest_tail_for(prompt);
        if tail.is_empty() {
            tail.push_str("fork");
        }
        let (plan, ordinal) = self.free_name_plan(repo_mount_id, parent_id, tail).await?;
        Ok(branch_ref_name(&plan.name_at(ordinal)))
    }

    /// Makes a fork's checkout at the source commit. The same name reservation and startup
    /// cleanup apply until the fork's first write binds the tree.
    pub async fn prepare_fork(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        branch_name: GitRefName,
        base_ref: GitRefName,
    ) -> Result<ForkWorktree, WorktreeCreationError> {
        let worktree_id = WorktreeId::try_from(mint_uuid_v7()).expect("a minted tree id");
        let input = CreateWorktreeInput {
            worktree_id,
            session_id,
            repo_mount_id,
            run_id: None,
            name: WorktreeNameRequest::BranchName(branch_name.as_str().to_owned()),
            on_collision: NameCollision::Suffix,
            base_ref: Some(base_ref),
            carry_uncommitted_from: None,
            actor: None,
            correlation_id: None,
        };
        let mount = self
            .deps
            .worktrees
            .require_attached_mount(&repo_mount_id)
            .await
            .map_err(WorktreeCreationError::Mount)?;
        let base_ref = self
            .resolve_base_ref(&mount, input.base_ref.as_ref())
            .await?;
        let tree = self.begin_tree(&input, &mount, &base_ref, None).await?;
        if let Err(failure) = self.stamp_git_id(&mount, &tree, &worktree_id).await {
            self.deps.setup.forget(&worktree_id);
            return Err(failure);
        }
        let pending = ForkWorktree { input, mount, tree };
        if let Err(error) = self
            .setup_tree(&pending.input, &pending.mount, &pending.tree)
            .await
        {
            return Err(with_undo_failures(
                error.into(),
                self.discard_fork(pending).await,
            ));
        }
        Ok(pending)
    }

    /// Releases the name and branch when a fork fails before its first write.
    pub async fn discard_fork(&self, pending: ForkWorktree) -> Vec<Box<dyn Error + Send + Sync>> {
        self.deps.setup.forget(&pending.id());
        self.record_create_failure(
            &pending.mount,
            pending.folder(),
            &pending.tree.name.branch_name,
            &pending.id(),
        )
        .await
    }
}
