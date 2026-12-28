//! An explicit preference binds a single managed tree. A confirmed merge can retire it
//! through the normal transaction, but never close its occupants or discard new work.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState,
};
use sidekicks_contracts::git::links::RequestCleanup;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::session_directory::session_exists_statement;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, place_value};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::ownership::writable_statement;

use super::super::{RecordRetirementOptions, RetiredSetup, WorktreeService, WorktreeServiceError};
use super::{NO_PENDING_DISCARD, WorktreeCleanupError};
use crate::folder::canonical_path::live_folder_key;
use crate::git::diff::checkout_head;
use crate::git::links::{self, LinkError, PortableLink};
use crate::git::operations::{MERGE_HEAD, REBASE_FOLDER_NAMES};
use crate::git::process::GitRunner;
use crate::git::process::hosting::GitHosting;
use crate::git::worktree::creation::disk;
use crate::git::worktree::kept_copy::original::WorktreeSource;
use crate::git::worktree::naming::is_named_worktree_folder;
use crate::git::worktree::occupancy::FolderKeys;
use crate::git::worktree::reads::read_current_branch;
use crate::git::worktree::removal::{
    FolderAction, FolderProcessOwner, WorktreeRemoval, hold_processes_in_folder,
};
use crate::git::worktree::risks::{has_new_work, setup_digest};
use crate::git::worktree::rows::{WorktreeRow, is_standing, standing_worktree_state_predicate};
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;
use crate::wsl::{join, live_entry_kind};

// A queued move still needs its exact tree even before a session starts using that folder.
// Check once before the disk reads, then again in the retirement's transaction.
const PENDING_USE: &str = "SELECT 1 FROM sessions WHERE pending_worktree_id=?1
    UNION ALL SELECT 1 FROM branch_contexts bc JOIN workspaces ws ON ws.id=bc.workspace_id
      WHERE bc.worktree_id=?1 AND ws.session_id<>?2
    UNION ALL SELECT 1 FROM session_transfers
      WHERE (session_id=?2 OR destination_session_id=?2)
        AND (phase NOT IN ('complete','canceled','failed') OR discard_pending=1)
    LIMIT 1";

/// Resolve a unique, registered tree made by this session on this machine when the person
/// chooses removal. A fork or a missing source repository cannot select a local branch.
pub async fn cleanup_tree(
    reads: &DatabaseReadPool,
    session: SessionId,
    place: Option<&Place>,
    detail: &ChangeRequestDetail,
) -> Result<Option<WorktreeId>, WorktreeServiceError> {
    let Some(request) = ChangeRequestIdentity::from_url(&detail.url) else {
        return Ok(None);
    };
    if request.repository() != detail.head_repository.as_ref().map(NonEmptyText::as_str) {
        return Ok(None);
    }
    let place = place_value(place);
    let branch = detail.head_branch.as_str().to_owned();
    let query = format!(
        "SELECT wt.id FROM worktrees wt JOIN repo_mounts mount ON mount.id=wt.repo_mount_id
         WHERE wt.created_by_session_id=?1 AND wt.branch_name=?2 AND mount.place IS ?3
           AND mount.state=?4 AND wt.git_registration IS NOT NULL AND wt.pending_rebuild IS NULL
           AND {} AND {NO_PENDING_DISCARD} LIMIT 2",
        standing_worktree_state_predicate("wt")
    );
    reads
        .read(ReadLength::Short, move |reader| {
            let mut statement = reader.prepare(&query)?;
            let mut rows = statement.query(rusqlite::params![
                session.text().as_str(),
                branch,
                place,
                <&'static str>::from(RepoMountState::Attached)
            ])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let tree = text_column(row, 0, |text| WorktreeId::new(&text))?;
            Ok(rows.next()?.is_none().then_some(tree))
        })
        .await
}

fn outcome(session: SessionId, record: &PortableLink, result: &str) -> Vec<WriteStatement> {
    let mut updated = record.clone();
    updated.link.cleanup_result = NonEmptyText::new(result.to_owned());
    vec![
        session_exists_statement(&session),
        writable_statement(session),
        links::replace(session, record, &updated),
    ]
}

impl WorktreeService {
    /// Save either a reason for keeping the worktree, or its retirement and the decision
    /// together. Returns whether a physical cleanup pass should be scheduled.
    pub async fn cleanup_merged(
        &self,
        session: SessionId,
        record: &PortableLink,
        detail: &ChangeRequestDetail,
        checkout_lock: &KeyedLock<PathBuf>,
        removal: &WorktreeRemoval,
        owners: &[Arc<dyn FolderProcessOwner>],
    ) -> Result<bool, WorktreeServiceError> {
        if !record.linked
            || !record.link.merged
            || record.link.cleanup != RequestCleanup::Remove
            || record.link.cleanup_result.is_some()
        {
            return Ok(false);
        }
        let reason = match self
            .try_retire_merged(session, record, detail, checkout_lock, removal, owners)
            .await
        {
            Ok(None) => return Ok(true),
            Ok(Some(reason)) => reason,
            Err(error) => {
                tracing::warn!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "could not verify removal of a merged worktree"
                );
                "Worktree kept · Couldn't verify safe removal"
            }
        };
        self.deps
            .writer
            .write(outcome(session, record, reason))
            .await?;
        Ok(false)
    }

    async fn try_retire_merged(
        &self,
        session: SessionId,
        record: &PortableLink,
        detail: &ChangeRequestDetail,
        checkout_lock: &KeyedLock<PathBuf>,
        removal: &WorktreeRemoval,
        owners: &[Arc<dyn FolderProcessOwner>],
    ) -> Result<Option<&'static str>, Box<dyn Error + Send + Sync>> {
        let request = &record.link.request;
        if detail.state != ChangeRequestState::Merged
            || record.merged_head.as_ref() != Some(&detail.head_commit_id)
            || record.viewer.as_ref() != Some(&detail.review_context.viewer_id)
            || ChangeRequestIdentity::from_url(&detail.url).as_ref() != Some(request)
        {
            return Ok(Some("Worktree kept · Request changed"));
        }
        let Some(tree) = record.cleanup_tree else {
            return Ok(Some("Worktree kept · No matching managed worktree"));
        };
        let Some(_retirement) = removal.try_hold_retirement(tree) else {
            return Ok(Some("Worktree kept · Removal already in progress"));
        };
        let row = self.require_worktree(&tree).await?;
        let place = row.place.as_ref();
        let folder = Path::new(row.fs_root.as_str());
        let git = self.deps.git.clone().running_guests_only();
        let Some(key) = live_folder_key(&git, place, folder).await? else {
            return Ok(Some("Worktree kept · Folder unavailable"));
        };
        if !is_standing(row.state)
            || row.created_by_session_id != session
            || row.branch_name.as_str() != detail.head_branch.as_str()
            || cleanup_tree(&self.deps.reads, session, place, detail).await? != Some(tree)
            || !is_named_worktree_folder(
                &disk::root(&git, place, &self.deps.worktrees_folder).await?,
                folder,
            )
        {
            return Ok(Some("Worktree kept · Worktree changed"));
        }
        let mount = self.require_attached_mount(&row.repo_mount_id).await?;
        let (Some(registration), Some(common)) = (row.registration.clone(), mount.common) else {
            return Ok(Some("Worktree kept · Couldn't verify the checkout"));
        };
        let Ok(_checkout) = checkout_lock.try_acquire(key.clone()) else {
            return Ok(Some("Worktree kept · Git is busy"));
        };
        let source = WorktreeSource::identify(
            &git,
            place,
            folder,
            RegisteredWorktree {
                common,
                registration,
            },
        )
        .await?;
        let host = GitHosting::open(&git, place, folder, &self.deps.reads).await?;
        if host.unambiguous_request(request.number).await? != *request
            || host.viewer().await? != detail.review_context.viewer_id
        {
            return Ok(Some("Worktree kept · Repository or account changed"));
        }
        let requests = host.summaries(row.branch_name.as_str()).await?;
        if requests
            .iter()
            .any(|other| other.state == ChangeRequestState::Open)
        {
            return Ok(Some("Worktree kept · Another request uses this branch"));
        }
        if !requests.iter().any(|other| {
            other.state == ChangeRequestState::Merged
                && other.number == request.number
                && other
                    .url
                    .as_ref()
                    .and_then(ChangeRequestIdentity::from_url)
                    .as_ref()
                    == Some(request)
        }) {
            return Ok(Some("Worktree kept · Couldn't confirm the merge"));
        }
        let Some(_deletion) = self.deps.occupancy.hold_for_deletion(&key) else {
            return Ok(Some("Worktree kept · Folder in use"));
        };
        if self
            .is_folder_in_use(place, &row, &key, &mut FolderKeys::default())
            .await?
        {
            return Ok(Some("Worktree kept · Folder in use"));
        }
        let request = request.clone();
        let shared = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                let linked = links::sessions(reader, &request)?
                    .into_iter()
                    .any(|id| id != session);
                let pending = reader.prepare(PENDING_USE)?.exists(rusqlite::params![
                    tree.text().as_str(),
                    session.text().as_str()
                ])?;
                Ok::<_, LinkError>(linked || pending)
            })
            .await?;
        if shared {
            return Ok(Some(
                "Worktree kept · Another session or transfer may need it",
            ));
        }
        let _holds = match hold_processes_in_folder(owners, &key, FolderAction::RequireIdle).await {
            Ok(holds) => holds,
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn Error + 'static),
                    "worktree may have live processes"
                );
                return Ok(Some("Worktree kept · A terminal or setup may be running"));
            }
        };
        if checkout_head(&git, place, folder).await?.as_ref() != Some(&detail.head_commit_id) {
            return Ok(Some(
                "Worktree kept · Checkout differs from the merged commit",
            ));
        }
        if !still_clean(&git, &row, &source).await? {
            return Ok(Some(
                "Worktree kept · Local work or unfinished Git operation",
            ));
        }
        let Some(digest) = setup_digest(&git, place, folder).await? else {
            return Ok(Some("Worktree kept · Local submodule data"));
        };
        if !still_clean(&git, &row, &source).await?
            || checkout_head(&git, place, folder).await?.as_ref() != Some(&detail.head_commit_id)
            || setup_digest(&git, place, folder).await?.as_ref() != Some(&digest)
        {
            return Ok(Some(
                "Worktree kept · Local work or unfinished Git operation",
            ));
        }
        let mut transactional_prelude = outcome(session, record, "Worktree retired · Branch kept");
        transactional_prelude.push(WriteStatement {
            sql: PENDING_USE.into(),
            bindings: StatementBindings::Positional(vec![
                tree.to_string().into(),
                session.to_string().into(),
            ]),
            expected_row_count: Some(0),
        });
        self.record_retirement(
            &row,
            RecordRetirementOptions {
                retired_setup: Some(RetiredSetup::Merged(digest)),
                transactional_prelude,
                ..RecordRetirementOptions::default()
            },
        )
        .await?;
        Ok(None)
    }
}

// Check the same markers again when the physical sweep runs, including after a restart.
pub(super) async fn still_clean(
    git: &GitRunner,
    row: &WorktreeRow,
    source: &WorktreeSource,
) -> Result<bool, WorktreeCleanupError> {
    let place = row.place.as_ref();
    let folder = Path::new(row.fs_root.as_str());
    if read_current_branch(git, place, folder)
        .await
        .map_err(|error| WorktreeCleanupError::Record(std::io::Error::other(error)))?
        .as_deref()
        != Some(row.branch_name.as_str())
        || has_new_work(git, place, folder).await?
    {
        return Ok(false);
    }
    for marker in [
        MERGE_HEAD,
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
        "BISECT_LOG",
        "BISECT_START",
        "index.lock",
        "HEAD.lock",
        "locked",
    ]
    .into_iter()
    .chain(REBASE_FOLDER_NAMES)
    {
        if live_entry_kind(git, place, &join(place, &source.record, marker))
            .await
            .map_err(WorktreeCleanupError::Record)?
            .is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}
