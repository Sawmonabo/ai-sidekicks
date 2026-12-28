//! Carry only verified service-owned checkouts with a repository. An
//! interrupted rebuild keeps both its previous registration and its pending
//! proof until a workspace adopts it. A personal checkout is never repaired.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::{Connection, named_params};
use serde_json::{Value, json};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use super::{RepoMountReattachError, RepoMountReattachService};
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
use crate::git::worktree::tree_records::publication::{IssuedLink, Publication};
use crate::repo::mount::service::detach::MOUNT_CAN_TRANSFER;
use crate::service::AttachedMount;
use crate::trust_envelope::same_location;
use crate::wsl::entry_kind;

static SELECT_LIVE_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, fs_root, git_registration, pending_rebuild, pending_link, {transferable}
           FROM worktrees
          WHERE repo_mount_id = @repo_mount_id AND {}
            AND (@all OR (pending_link IS NOT NULL AND (@tree IS NULL OR id = @tree)
                     AND (@tree IS NOT NULL OR json_extract(pending_link, '$.checkout_move') IS NULL)))
          UNION ALL SELECT NULL, NULL, NULL, NULL, NULL, 0 WHERE @all AND NOT ({settled})",
        *LIVE_WORKTREE_STATE_PREDICATE,
        transferable = transferable_tree(),
        settled = MOUNT_CAN_TRANSFER.as_str(),
    )
});

/// Which rows must be identified before this operation.
#[derive(Clone, Copy)]
pub(super) enum TreeSet {
    /// A mount transfer compares its entire original set at commit.
    All,
    /// A return to the original repository settles issued links. Run
    /// admission selects just the relevant checkout by id.
    Issued(Option<WorktreeId>),
}

/// The repository currently holding the registered records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    /// Adopt the same location after the project's identity changed.
    SameLocation,
    /// The person moved the repository to a new folder.
    Moved,
    /// The original repository returned before the mount write.
    Return,
}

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
    issued: Option<IssuedLink>,
}

impl LiveTree {
    /// The exact row that must still exist at publication.
    pub(super) fn original(&self) -> Value {
        json!({
            "id": self.id.text().as_str(),
            "root": self.root,
            "registration": self.registration.text(),
            "issued": self.issued.as_ref().map(IssuedLink::text),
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
    selection: TreeSet,
) -> Result<Vec<LiveTree>, RepoMountReattachError> {
    let (all, id) = match selection {
        TreeSet::All => (true, None),
        TreeSet::Issued(id) => (false, id.map(|id| id.text().as_str().to_owned())),
    };
    connection
        .prepare_cached(&SELECT_LIVE_WORKTREES_SQL)?
        .query_map(
            named_params! {
                "@repo_mount_id": repo_mount_id.text().as_str(), "@all": all, "@tree": id,
            },
            |row| {
                if !row.get::<_, bool>(5)? {
                    return Ok(None);
                }
                let issued = optional_text_column(row, 4, IssuedLink::parse)?;
                if issued
                    .as_ref()
                    .is_some_and(|link| link.checkout_move.is_some())
                {
                    return Ok(None);
                }
                Ok(Some(LiveTree {
                    id: text_column(row, 0, |text| WorktreeId::new(&text))?,
                    root: PathBuf::from(row.get::<_, String>(1)?),
                    registration: text_column(row, 2, TreeRegistration::parse)?,
                    pending: optional_text_column(row, 3, PendingRebuild::parse)?,
                    issued,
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
    RepoMountReattachError::Folder(io::Error::other(super::RESTORE_LINK_ENDPOINTS))
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// Once the original repository is healthy again, resume just the selected
    /// interrupted links in its direction. No other workspace needs to recover
    /// for an active run to bind. Fails if either endpoint no longer belongs
    /// to the checked transfer, or if the guarded row write fails.
    pub(super) async fn restore_original_links(
        &self,
        mount: &AttachedMount,
        tree_id: Option<WorktreeId>,
    ) -> Result<(), RepoMountReattachError> {
        let Some(common) = mount.common_folder_anchor.as_deref() else {
            return if tree_id.is_some() {
                Err(unresolved())
            } else {
                Ok(())
            };
        };
        let _hold = hold_records_in(&self.resolver.git, mount.place.as_ref(), common)
            .await
            .map_err(RepoMountReattachError::Folder)?;
        let id = mount.id;
        let mut pending = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_live_worktrees(connection, id, TreeSet::Issued(tree_id))
            })
            .await?;
        if pending.is_empty() {
            return Ok(());
        }
        self.reconnect(
            mount,
            &mount.canonical_root,
            Some(common),
            Direction::Return,
            &mut pending,
        )
        .await?;
        Ok(())
    }

    /// Relinks only registered pairs under the Git record hold. Fails if a pending
    /// rebuild cannot follow the same repository or a link cannot be checked.
    pub(super) async fn reconnect(
        &self,
        mount: &AttachedMount,
        repository: &Path,
        common: Option<&Path>,
        direction: Direction,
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
            let common = common.ok_or_else(unresolved)?;
            let owner = match (&tree.pending, &tree.issued) {
                (Some(step), Some(receipt)) if step.owner().is_none() => &receipt.owner,
                (Some(step), _) => step.repository_owner(),
                (None, _) => &tree.registration,
            };
            disk::check_repository(git, place, common, owner)
                .await
                .map_err(RepoMountReattachError::Folder)?;
        }
        let Some(common) = common else {
            return Ok(Vec::new());
        };
        let moved = direction != Direction::SameLocation;
        let mut listed = HashSet::new();
        if direction != Direction::Return {
            for path in self.resolver.list_working_trees(place, repository).await? {
                listed.insert(
                    folder_key(git, place, &path)
                        .await
                        .map_err(RepoMountReattachError::Folder)?,
                );
            }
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
                            let entries = read_listed_worktrees(git, place, repository, None)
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
                            added = if let Some(issued) = &tree.issued {
                                issued.owner.clone()
                            } else {
                                locked_pair(git, place, beside, old, common, reason)
                                    .await
                                    .map_err(RepoMountReattachError::Folder)?
                            };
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
            if let Some(issued) = &tree.issued
                && !issued.belongs_to(owner, prior, path, lock.as_deref())
            {
                return Err(unresolved());
            }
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
                    checkout_move: None,
                    writer: &self.writer,
                    mount: mount.id,
                    id: tree.id,
                    folder: &tree.root,
                    registration: &tree.registration,
                    pending: tree.pending.as_ref(),
                    prior: &mut tree.issued,
                };
                transfer
                    .relink(git, place, Some(row))
                    .await
                    .map_err(RepoMountReattachError::Folder)?
            } else {
                None
            };
            // A relative backlink can resolve to a different folder until
            // the repository is reconnected. Only trust the corrected listing.
            if repair {
                let listed = find_listed_tree(git, place, repository, path)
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
            let (next, pending) = if let Some(mut step) = tree.pending.clone() {
                let (reason, head) = match step.claim {
                    RebuildClaim::Adding { reason, head, .. }
                    | RebuildClaim::Registered { reason, head, .. } => (reason, head),
                };
                step.claim = RebuildClaim::Registered {
                    registration: current,
                    reason,
                    head,
                };
                (&tree.registration, Some(step))
            } else {
                (&current, None)
            };
            if direction == Direction::Return {
                Publication {
                    checkout_move: None,
                    writer: &self.writer,
                    mount: mount.id,
                    id: tree.id,
                    folder: &tree.root,
                    registration: &tree.registration,
                    pending: tree.pending.as_ref(),
                    prior: &mut tree.issued,
                }
                .settle(next, pending.as_ref())
                .await
                .map_err(RepoMountReattachError::Folder)?;
            } else {
                matches.push(tree.transferred(next, pending.as_ref()));
            }
        }
        Ok(matches)
    }
}
