//! Carry only verified service-owned checkouts with a repository. An
//! interrupted rebuild keeps both its previous registration and its pending
//! proof until a workspace adopts it. A personal checkout is never repaired.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::{Connection, named_params};
use serde_json::{Value, json};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use super::{ReattachTarget, RepoMountReattachError, RepoMountReattachService};
use crate::folder::canonical_path::folder_key;
use crate::git::process::read_git_common_folder;
use crate::git::worktree::creation::disk;
use crate::git::worktree::creation::rebuild::{PendingRebuild, RebuildClaim, find_listed_tree};
use crate::git::worktree::reads::read_listed_worktrees;
use crate::git::worktree::rows::{LIVE_WORKTREE_STATE_PREDICATE, made_worktree_state_predicate};
use crate::git::worktree::tree_records::hold_records_in;
use crate::git::worktree::tree_records::links::{Transfer, locked_pair};
use crate::git::worktree::tree_records::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, read_registration,
};
use crate::git::worktree::tree_records::publication::{IssuedPointer, Publication};
use crate::repo::mount::service::detach::MOUNT_CAN_TRANSFER;
use crate::service::AttachedMount;
use crate::trust_envelope::same_location;
use crate::wsl::entry_kind;

static SELECT_LIVE_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, fs_root, git_registration, pending_rebuild, pending_link, {transferable}
           FROM worktrees
          WHERE repo_mount_id = @repo_mount_id AND {}
          UNION ALL SELECT NULL, NULL, NULL, NULL, NULL, 0 WHERE NOT ({settled})",
        *LIVE_WORKTREE_STATE_PREDICATE,
        transferable = transferable_tree(),
        settled = MOUNT_CAN_TRANSFER.as_str(),
    )
});

/// A live row that can move between mounts. An add in progress cannot move.
pub(super) fn transferable_tree() -> String {
    format!(
        "{} AND git_registration IS NOT NULL",
        made_worktree_state_predicate("worktrees"),
    )
}

/// A snapshot for the guarded write and verification on disk.
pub(super) struct LiveTree {
    id: WorktreeId,
    root: PathBuf,
    registration: TreeRegistration,
    pending: Option<PendingRebuild>,
    issued: Option<IssuedPointer>,
}

impl LiveTree {
    /// The exact row that must still exist at publication.
    pub(super) fn original(&self) -> Value {
        json!({
            "id": self.id.text().as_str(),
            "root": self.root,
            "registration": self.registration.text(),
            "issued": self.issued.as_ref().map(IssuedPointer::text),
            "pending": self.pending.as_ref().map(PendingRebuild::text),
        })
    }

    fn transferred(&self, owner: &TreeRegistration, pending: Option<&PendingRebuild>) -> Value {
        json!({
            "id": self.id.text().as_str(),
            "root": self.root,
            "before": self.registration.text(),
            "after": owner.text(),
            "pending": pending.map(PendingRebuild::text),
        })
    }
}

/// Checks the entire set, including removals already under way on retired trees.
/// Fails on incomplete claims or an unreadable registration.
pub(super) fn read_live_worktrees(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Vec<LiveTree>, RepoMountReattachError> {
    connection
        .prepare_cached(&SELECT_LIVE_WORKTREES_SQL)?
        .query_map(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| {
                if !row.get::<_, bool>(5)? {
                    return Ok(None);
                }
                Ok(Some(LiveTree {
                    id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                    root: PathBuf::from(row.get::<_, String>(1)?),
                    registration: text_column(row, 2, TreeRegistration::parse)?,
                    pending: optional_text_column(row, 3, PendingRebuild::parse)?,
                    issued: optional_text_column(row, 4, IssuedPointer::parse)?,
                }))
            },
        )?
        .collect::<rusqlite::Result<Option<Vec<_>>>>()?
        .ok_or_else(|| {
            RepoMountReattachError::Folder(io::Error::other(
                "a worktree is still being prepared or removed",
            ))
        })
}

fn unresolved() -> RepoMountReattachError {
    RepoMountReattachError::Folder(io::Error::other(
        "The worktree could not be verified. Restore the original repository and checkout, \
         then retry.",
    ))
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// A stopped move can leave only its staged receipt before the person
    /// returns the repository to the healthy original mount. Settle only
    /// unchanged, reciprocal registrations. Fail closed on a different owner.
    pub(super) async fn cancel_unpublished_links(
        &self,
        mount: &AttachedMount,
    ) -> Result<(), RepoMountReattachError> {
        let id = mount.id;
        let pending = self
            .reads
            .read(ReadLength::Short, move |connection| {
                let found: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM worktrees
                  WHERE repo_mount_id = ? AND pending_link IS NOT NULL)",
                    [id.text().as_str()],
                    |row| row.get(0),
                )?;
                if found {
                    read_live_worktrees(connection, id)
                } else {
                    Ok(Vec::new())
                }
            })
            .await?;
        if pending.is_empty() {
            return Ok(());
        }
        let git = &self.resolver.git;
        let place = mount.place.as_ref();
        let common = mount
            .common_folder_anchor
            .as_deref()
            .ok_or_else(unresolved)?;
        let _hold = hold_records_in(git, place, common)
            .await
            .map_err(RepoMountReattachError::Folder)?;
        for mut tree in pending {
            let Some(issued) = &tree.issued else { continue };
            let path = issued.tree();
            if path != tree.root && tree.pending.as_ref().is_none_or(|step| path != step.beside) {
                return Err(unresolved());
            }
            let lock = match tree.pending.as_ref().map(|step| &step.claim) {
                Some(RebuildClaim::Adding { reason, .. }) => Some(reason.clone()),
                _ => None,
            };
            issued
                .restore_backlink(git, place, common, lock)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            let current = read_registration(git, place, path, RegistrationRead::Check)
                .await
                .map_err(|error| RepoMountReattachError::Folder(io::Error::other(error)))?
                .ok_or_else(unresolved)?;
            disk::check_repository(git, place, common, &current)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            Publication {
                writer: &self.writer,
                mount: id,
                id: tree.id,
                folder: &tree.root,
                registration: &tree.registration,
                pending: tree.pending.as_ref(),
                prior: &mut tree.issued,
            }
            .cancel(&current)
            .await
            .map_err(RepoMountReattachError::Folder)?;
        }
        Ok(())
    }

    /// Relinks only registered pairs under the Git record hold. Fails if a pending
    /// rebuild cannot follow the same repository or a link cannot be checked.
    pub(super) async fn read_listed_worktrees(
        &self,
        mount: &AttachedMount,
        target: &ReattachTarget,
        moved: bool,
        live: &mut [LiveTree],
    ) -> Result<Vec<Value>, RepoMountReattachError> {
        let git = &self.resolver.git;
        let place = mount.place.as_ref();
        // Even if the old record was pruned, the new mount must hold the
        // exact same repository before a pending rebuild can follow it.
        for tree in live
            .iter()
            .filter(|tree| tree.pending.is_some() || tree.issued.is_some())
        {
            let common = target.common_folder.as_deref().ok_or_else(unresolved)?;
            let owner = tree
                .pending
                .as_ref()
                .map(PendingRebuild::repository_owner)
                .unwrap_or(&tree.registration);
            disk::check_repository(git, place, common, owner)
                .await
                .map_err(RepoMountReattachError::Folder)?;
        }
        let Some(common) = target.common_folder.as_deref() else {
            return Ok(Vec::new());
        };
        let mut listed = HashSet::new();
        for path in self
            .resolver
            .list_working_trees(place, &target.canonical_root)
            .await?
        {
            listed.insert(
                folder_key(git, place, &path)
                    .await
                    .map_err(RepoMountReattachError::Folder)?,
            );
        }
        let mut matches = Vec::new();
        for tree in live {
            let key = folder_key(git, place, &tree.root)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            let mut lock = None;
            let added;
            let (owner, prior, path) = match &tree.pending {
                Some(step) => {
                    let beside = &step.beside;
                    let staged = entry_kind(git, place, beside)
                        .await
                        .map_err(RepoMountReattachError::Folder)?
                        .is_some();
                    let placed = entry_kind(git, place, &tree.root)
                        .await
                        .map_err(RepoMountReattachError::Folder)?
                        .is_some();
                    if !staged && !placed {
                        if tree.issued.is_some() {
                            return Err(unresolved());
                        }
                        matches.push(tree.transferred(&tree.registration, Some(step)));
                        continue;
                    }
                    let registration = match &step.claim {
                        RebuildClaim::Registered { registration, .. } => registration,
                        RebuildClaim::Adding { reason, .. } => {
                            if !staged || placed {
                                return Err(unresolved());
                            }
                            let entries =
                                read_listed_worktrees(git, place, &target.canonical_root, None)
                                    .await
                                    .map_err(|error| {
                                        RepoMountReattachError::Folder(io::Error::other(error))
                                    })?;
                            if entries.iter().filter(|item| step.owns_add(item)).count() != 1 {
                                return Err(unresolved());
                            }
                            let old = mount
                                .common_folder_anchor
                                .as_deref()
                                .ok_or_else(unresolved)?;
                            added = locked_pair(git, place, beside, old, common, reason)
                                .await
                                .map_err(RepoMountReattachError::Folder)?;
                            lock = Some(reason.clone());
                            &added
                        }
                    };
                    // A stop can land between the exclusive sibling rename and
                    // the backlink repair. Both names remain reserved throughout.
                    let path = if staged { beside } else { &tree.root };
                    let old = if !staged && listed.contains(&key) {
                        path
                    } else {
                        beside
                    };
                    (registration, old, path)
                }
                None if tree.issued.is_some() => (&tree.registration, &tree.root, &tree.root),
                None if !moved && !listed.contains(&key) => continue,
                None if moved
                    && entry_kind(git, place, &tree.root)
                        .await
                        .map_err(RepoMountReattachError::Folder)?
                        .is_none() =>
                {
                    continue;
                }
                None => (&tree.registration, &tree.root, &tree.root),
            };
            let repair = moved || prior != path || tree.issued.is_some() || lock.is_some();
            let rewritten = if repair {
                let original = RegisteredWorktree {
                    common: mount.common_folder_anchor.clone().ok_or_else(unresolved)?,
                    registration: owner.clone(),
                };
                let transfer = Transfer {
                    old: prior.clone(),
                    tree: path.clone(),
                    common: common.to_owned(),
                    owner: original,
                    lock,
                };
                let row = Publication {
                    writer: &self.writer,
                    mount: mount.id,
                    id: tree.id,
                    folder: &tree.root,
                    registration: &tree.registration,
                    pending: tree.pending.as_ref(),
                    prior: &mut tree.issued,
                };
                transfer
                    .relink(git, place, row)
                    .await
                    .map_err(RepoMountReattachError::Folder)?
            } else {
                None
            };
            // A relative backlink can resolve to a different folder until
            // the repository is reconnected. Only trust the corrected listing.
            if repair {
                let listed = find_listed_tree(git, place, &target.canonical_root, path)
                    .await
                    .map_err(|error| RepoMountReattachError::Folder(io::Error::other(error)))?;
                let Some(entry) = listed else {
                    if tree.pending.is_some() || tree.issued.is_some() {
                        return Err(unresolved());
                    }
                    continue;
                };
                if let Some(step) = &tree.pending
                    && step.owner().is_none()
                    && !step.owns_add(&entry)
                {
                    return Err(unresolved());
                }
            }
            let purpose = if repair {
                RegistrationRead::Register
            } else {
                RegistrationRead::Check
            };
            let current = read_registration(git, place, path, purpose)
                .await
                .map_err(|error| RepoMountReattachError::Folder(io::Error::other(error)))?;
            let Some(current) = current else {
                if tree.pending.is_some() || tree.issued.is_some() {
                    return Err(unresolved());
                }
                continue;
            };
            if !owner.matches_after_repair(&current, rewritten.as_ref()) {
                if tree.pending.is_some()
                    || tree.issued.is_some()
                    || owner.same_moved_tree(&current)
                {
                    return Err(unresolved());
                }
                continue;
            }
            let actual = read_git_common_folder(git, place, path, None)
                .await
                .map_err(|error| RepoMountReattachError::Folder(io::Error::other(error)))?;
            let actual = crate::wsl::real_path(git, place, &actual)
                .await
                .map_err(RepoMountReattachError::Folder)?;
            if !same_location(place, common, &actual) {
                return Err(unresolved());
            }
            if let Some(mut step) = tree.pending.clone() {
                let (reason, head) = match step.claim {
                    RebuildClaim::Adding { reason, head, .. }
                    | RebuildClaim::Registered { reason, head, .. } => (reason, head),
                };
                step.claim = RebuildClaim::Registered {
                    registration: current,
                    reason,
                    head,
                };
                matches.push(tree.transferred(&tree.registration, Some(&step)));
            } else {
                matches.push(tree.transferred(&current, None));
            }
        }
        Ok(matches)
    }
}
