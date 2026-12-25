//! Resume a checkout's interrupted Git link repair under its original claim.
//! A second move back to the recorded name may have interrupted either link.

use std::error::Error;
use std::path::PathBuf;
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::named_params;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::MovedTreeFollower;
use crate::git::worktree::occupancy::{repository_mounts_of, workspace_tree_id};
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};
use crate::git::worktree::tree_records::publication::{IssuedLink, Publication};
use crate::git::worktree::watch::MovedTree;
use crate::repo::mount::reattach::RESTORE_LINK_ENDPOINTS;
use crate::service::{WorkspaceService, WorkspaceServiceError};
use crate::wsl::{EntryKind, entry_kind};

/// The operation which can resume a previously issued checkout move.
pub enum CheckoutRecovery {
    /// Only the checkout in use or being selected by this workspace.
    Workspace {
        /// Workspace whose selection must survive setup.
        id: WorkspaceId,
        /// Only an agent boundary can take a waiting move.
        take_pending: bool,
    },
    /// An explicit re-attach or project move includes orphaned receipts.
    Mount(RepoMountId),
    /// Detach cannot start a guest.
    NativeDetach(RepoMountId),
}

static INTERRUPTED_MOVES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT tree.id, tree.repo_mount_id, tree.fs_root,
                json_extract(tree.pending_link, '$.checkout_move')
           FROM worktrees AS tree
          WHERE json_extract(tree.pending_link, '$.checkout_move') IS NOT NULL
            AND (tree.repo_mount_id = @mount OR EXISTS (
                 SELECT 1 FROM workspaces
                  WHERE workspaces.id = @workspace AND workspaces.state <> '{archived}'
                    AND workspaces.repo_mount_id IN ({mounts})
                    AND (tree.id = {occupant}
                         OR (@take_pending AND EXISTS (
                                SELECT 1 FROM sessions WHERE sessions.id = workspaces.session_id
                                  AND pending_working_folder_workspace_id = @workspace
                                  AND pending_worktree_id = tree.id)))))
          ORDER BY tree.id",
        mounts = repository_mounts_of("tree.repo_mount_id"),
        occupant = workspace_tree_id("workspaces"),
        archived = <&'static str>::from(WorkspaceState::Archived),
    )
});

impl<W: Watcher + Send + 'static> MovedTreeFollower<W> {
    /// Resume the affected checkouts before taking any preparation holds.
    /// The guarded mount transaction will refuse any outstanding claim.
    /// Fails if the rows or the owning repository cannot be read.
    pub async fn resume_issued(
        &self,
        service: &WorkspaceService,
        scope: CheckoutRecovery,
    ) -> Result<(), WorkspaceServiceError> {
        let (workspace, mount, native, take_pending) = match scope {
            CheckoutRecovery::Workspace { id, take_pending } => {
                (Some(id), None, false, take_pending)
            }
            CheckoutRecovery::Mount(id) => (None, Some(id), false, false),
            CheckoutRecovery::NativeDetach(id) => (None, Some(id), true, false),
        };
        let moves = self
            .reads
            .read(ReadLength::Short, move |connection| {
                let mut query = connection.prepare_cached(&INTERRUPTED_MOVES)?;
                let rows = query.query_map(
                    named_params! {
                        "@take_pending": take_pending,
                        "@workspace": workspace.map(|id| id.text().as_str().to_owned()),
                        "@mount": mount.map(|id| id.text().as_str().to_owned()),
                    },
                    |row| {
                        Ok((
                            text_column(row, 0, |text| WorktreeId::new(&text))?,
                            text_column(row, 1, |text| RepoMountId::new(&text))?,
                            PathBuf::from(row.get::<_, String>(2)?),
                            PathBuf::from(row.get::<_, String>(3)?),
                        ))
                    },
                )?;
                Ok::<_, WorkspaceServiceError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        for (worktree_id, repo_mount_id, old_root, new_root) in moves {
            let mount = service.require_attached_mount(repo_mount_id).await?;
            if native && crate::wsl::distribution_place(mount.place.as_ref()).is_some() {
                continue;
            }
            service
                .refuse_unhealthy_mount(&mount, workspace)
                .await
                .map_err(|mut failure| {
                    if let WorkspaceServiceError::Refused(ref mut refusal) = failure {
                        refusal.message.push(' ');
                        refusal.message.push_str(RESTORE_LINK_ENDPOINTS);
                    }
                    failure
                })?;
            self.follow_once(&MovedTree {
                worktree_id,
                repo_mount_id,
                old_root,
                new_root,
                place: mount.place,
            })
            .await;
        }
        Ok(())
    }

    // Only the original checkout can be restored to the old name. A second
    // occupant, even a dangling link, leaves the entire claim untouched.
    pub(super) async fn repair_move(
        &self,
        moved: &MovedTree,
        owner: &RegisteredWorktree,
    ) -> Option<(TreeRegistration, Option<IssuedLink>)> {
        let mut issued = match self.registration(moved).await {
            Ok(Some((now, issued))) if &now == owner => issued,
            Ok(_) => return None,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree's registration could not be rechecked"
                );
                return None;
            }
        };
        let place = moved.place.as_ref();
        let slots = tokio::try_join!(
            entry_kind(&self.git, place, &moved.old_root),
            entry_kind(&self.git, place, &moved.new_root),
        );
        let returning = match slots {
            Ok((None, Some(EntryKind::Folder))) => false,
            Ok((Some(EntryKind::Folder), None)) if issued.is_some() => true,
            Ok(_) => return None,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree's two names could not be checked"
                );
                return None;
            }
        };
        let (old, new) = if returning {
            (&moved.new_root, &moved.old_root)
        } else {
            (&moved.old_root, &moved.new_root)
        };
        let result = async {
            let held = self
                .folder_watch
                .move_proof(moved, &owner.registration)
                .await?;
            let publication = self.publication(moved, owner, &mut issued);
            let next = owner
                .follow(
                    &self.git,
                    place,
                    old,
                    new,
                    held.as_deref(),
                    Some(publication),
                )
                .await?;
            if returning {
                // All workspace and run rows still name the old root.
                self.publication(moved, owner, &mut issued)
                    .settle(&next, None)
                    .await?;
            }
            Ok::<_, std::io::Error>(next)
        }
        .await;
        match result {
            Ok(next) if !returning => Some((next, issued)),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(
                    worktree_id = %moved.worktree_id,
                    error = &error as &(dyn Error + 'static),
                    "the moved worktree could not be verified or repaired"
                );
                None
            }
        }
    }

    fn publication<'a>(
        &'a self,
        moved: &'a MovedTree,
        owner: &'a RegisteredWorktree,
        prior: &'a mut Option<IssuedLink>,
    ) -> Publication<'a> {
        Publication {
            checkout_move: Some(&moved.new_root),
            writer: &self.writer,
            id: moved.worktree_id,
            mount: moved.repo_mount_id,
            folder: &moved.old_root,
            registration: &owner.registration,
            pending: None,
            prior,
        }
    }
}
