//! An explicit preference binds a single managed tree. A confirmed merge can retire it
//! through the normal transaction, but never close its occupants or discard new work.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState,
};
use sidekicks_contracts::git::links::RequestCleanupResult;
use sidekicks_contracts::git::shared::HostHandle;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_platforms::wsl;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::session_directory::session_exists_statement;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{StoredJsonFault, place_column, text_column};
use sidekicks_store::events::session::ownership::writable_statement;

use super::super::{
    RecordRetirementOptions, RetiredSetup, STAMP_CLEANED_SQL, WorktreeService, WorktreeServiceError,
};
use super::{
    Approval, CleanupStep, NO_PENDING_DISCARD, WorktreeCleanupError, changed, clean_selected,
    mark_cleanup_started, select_cleanup,
};
use crate::folder::canonical_path::{live_folder_key, stored_folder_key};
use crate::git::diff::checkout_head;
use crate::git::links::{self, LinkError, PortableLink};
use crate::git::operations::record_busy;
use crate::git::process::GitRunner;
use crate::git::process::hosting::GitHosting;
use crate::git::worktree::creation::disk;
use crate::git::worktree::kept_copy::original::WorktreeSource;
use crate::git::worktree::naming::is_named_worktree_folder;
use crate::git::worktree::occupancy::FolderKeys;
use crate::git::worktree::put_back::placement::CleanupSource;
use crate::git::worktree::reads::read_current_branch;
use crate::git::worktree::removal::{
    FolderAction, FolderProcessOwner, WorktreeRemoval, hold_processes_in_folder,
};
use crate::git::worktree::risks::{has_new_work, setup_digest};
use crate::git::worktree::rows::{
    UNRELEASED_RUN_IN_WORKTREE_SQL, WorktreeRow, standing_worktree_state_predicate,
    transition_statement,
};
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;
use crate::git::worktree::tree_records::try_hold_records_in;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::wsl::{Request, Work, distribution_place, live_entry_kind};

// A queued move still needs its exact tree even before a session starts using that folder.
// Check once before the disk reads, then again in the retirement's transaction.
const PENDING_USE: &str = "SELECT 1 FROM sessions WHERE pending_worktree_id=?1
    UNION ALL SELECT 1 FROM branch_contexts bc JOIN workspaces ws ON ws.id=bc.workspace_id
      WHERE bc.worktree_id=?1 AND ws.session_id<>?2
    UNION ALL SELECT 1 FROM session_request_links
      WHERE json_extract(record, '$.cleanupTree')=?1 AND url<>?3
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
    previous: Option<WorktreeId>,
) -> Result<Option<WorktreeId>, WorktreeServiceError> {
    let Some(request) = ChangeRequestIdentity::from_url(&detail.url) else {
        return Ok(None);
    };
    if request.repository() != detail.head_repository.as_ref().map(NonEmptyText::as_str) {
        return Ok(None);
    }
    let place = place_value(place);
    let branch = detail.head_branch.as_str().to_owned();
    let head = detail.head_commit_id.clone();
    let query = format!(
        "SELECT wt.id FROM worktrees wt JOIN repo_mounts mount ON mount.id=wt.repo_mount_id
         WHERE wt.created_by_session_id=?1 AND wt.branch_name=?2 AND mount.place IS ?3
           AND mount.state=?4 AND wt.git_registration IS NOT NULL AND wt.pending_rebuild IS NULL
           AND ({} OR (wt.id=?5 AND wt.state='{}' AND wt.cleaned_at IS NULL
             AND wt.cleanup_source IS NOT NULL AND wt.pending_link IS NULL
             AND json_extract(wt.retired_setup, '$.merged.request.url')=?6
             AND json_extract(wt.retired_setup, '$.merged.head')=?7))
           AND {NO_PENDING_DISCARD} LIMIT 2",
        standing_worktree_state_predicate("wt"),
        <&'static str>::from(WorktreeState::Retired)
    );
    reads
        .read(ReadLength::Short, move |reader| {
            let mut statement = reader.prepare(&query)?;
            let mut rows = statement.query(rusqlite::params![
                session.text().as_str(),
                branch,
                place,
                <&'static str>::from(RepoMountState::Attached),
                previous.map(|tree| tree.to_string()),
                request.url.0.as_str(),
                head.as_str()
            ])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let tree = text_column(row, 0, |text| WorktreeId::new(&text))?;
            Ok((previous.is_none_or(|id| tree == id) && rows.next()?.is_none()).then_some(tree))
        })
        .await
}

// A retirement can outlive the link. Keep the original checkout even if
// another request takes over the URL.
struct Reservation {
    tree: WorktreeId,
    head: GitObjectId,
    viewer: HostHandle,
    folder: String,
    place: Option<Place>,
}

impl Reservation {
    async fn read(
        reads: &DatabaseReadPool,
        session: SessionId,
        record: &PortableLink,
    ) -> Result<Option<Self>, WorktreeServiceError> {
        let Some(identity) = record.request_id.clone() else {
            return Ok(None);
        };
        let request = record.link.request.clone();
        let selected = record.cleanup_tree;
        let confirmed = record.merged_head.clone();
        reads
            .read(ReadLength::Short, move |reader| {
                let mut query = reader.prepare(
                    "SELECT wt.id, wt.fs_root, mount.place, wt.retired_setup FROM worktrees wt
                     JOIN repo_mounts mount ON mount.id=wt.repo_mount_id
                     WHERE wt.created_by_session_id=?1 AND wt.cleaned_at IS NULL
                       AND wt.cleanup_started_at IS NOT NULL
                       AND json_extract(wt.retired_setup, '$.merged.request.url')=?2
                       AND json_extract(wt.retired_setup, '$.merged.identity')=?3 LIMIT 2",
                )?;
                let mut rows = query.query(rusqlite::params![
                    session.text().as_str(),
                    request.url.0.as_str(),
                    identity.as_str()
                ])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let setup: RetiredSetup = text_column(row, 3, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                let RetiredSetup::Merged {
                    head,
                    viewer,
                    request: original,
                    ..
                } = setup
                else {
                    return Err(WorktreeServiceError::Folder(io::Error::other(
                        "the worktree retirement does not identify a merge",
                    )));
                };
                let selection = Self {
                    tree: text_column(row, 0, |text| WorktreeId::new(&text))?,
                    folder: row.get(1)?,
                    place: place_column(row, 2)?,
                    head,
                    viewer,
                };
                if original != request
                    || selected.is_some_and(|tree| tree != selection.tree)
                    || confirmed.is_some_and(|head| head != selection.head)
                    || rows.next()?.is_some()
                {
                    return Err(WorktreeServiceError::Folder(io::Error::other(
                        "the original worktree retirement is ambiguous",
                    )));
                }
                Ok(Some(selection))
            })
            .await
    }

    fn check_writes(&self, git: &GitRunner) -> io::Result<()> {
        if distribution_place(self.place.as_ref()).is_some() {
            let owner = stored_folder_key(self.place.as_ref(), Path::new(&self.folder));
            wsl::check_writes(git.spawner(), Some(&owner))?;
        }
        Ok(())
    }

    fn incomplete(&self) -> RequestCleanupResult {
        RequestCleanupResult::Incomplete {
            reason: NonEmptyText::new(format!(
                "Removal incomplete · Some files may be gone. Check {} and save your changes. \
                 If retrying fails, finish removing the worktree in Git, then retry to confirm.",
                self.folder
            ))
            .expect("a nonempty reason"),
        }
    }
}

/// Recover the original checkout and account after revocation or relinking.
/// This only restores facts for an explicit retry. It grants no permission.
/// Fails if the local retirement cannot be uniquely identified.
pub async fn recover_retirement(
    git: &GitRunner,
    reads: &DatabaseReadPool,
    session: SessionId,
    record: &mut PortableLink,
) -> Result<(), WorktreeServiceError> {
    if let Some(reserved) = Reservation::read(reads, session, record).await? {
        record.stop_watching();
        record.link.cleanup_result = Some(if reserved.check_writes(git).is_ok() {
            reserved.incomplete()
        } else {
            // Revocation is local even when the guest still owns a write.
            RequestCleanupResult::Incomplete {
                reason: NonEmptyText::new(format!(
                    "Removal unconfirmed · WSL may still be working in {}. Retry when it finishes.",
                    reserved.folder
                ))
                .expect("a nonempty reason"),
            }
        });
        record.cleanup_tree = Some(reserved.tree);
        record.viewer = Some(reserved.viewer);
        record.merged_head = Some(reserved.head);
        record.link.merged = true;
    }
    Ok(())
}

/// Never describe a started deletion as an intact worktree, even when hosting
/// access was lost on restart. Fail if the reservation cannot be read.
pub async fn held_result(
    git: &GitRunner,
    reads: &DatabaseReadPool,
    session: SessionId,
    record: &PortableLink,
    reason: &'static str,
) -> Result<RequestCleanupResult, WorktreeServiceError> {
    if let Some(reserved) = Reservation::read(reads, session, record).await? {
        // Keep demand pending for the worker until the guest settles.
        reserved
            .check_writes(git)
            .map_err(WorktreeServiceError::Folder)?;
        return Ok(reserved.incomplete());
    }
    Ok(RequestCleanupResult::Kept {
        reason: NonEmptyText::new(reason.into()).expect("a nonempty reason"),
    })
}

impl WorktreeService {
    /// The request worker owns pending removal across restarts. Publish success
    /// only after the disk confirms removal. Fail if the outcome cannot be saved.
    pub async fn cleanup_merged(
        &self,
        session: SessionId,
        record: &PortableLink,
        detail: &ChangeRequestDetail,
        checkout_lock: &KeyedLock<PathBuf>,
        removal: &WorktreeRemoval,
        owners: &[Arc<dyn FolderProcessOwner>],
    ) -> Result<(), WorktreeServiceError> {
        if !record.linked || !record.link.merged || !record.cleanup_pending() {
            return Ok(());
        }
        let reason = match self
            .try_retire_merged(session, record, detail, checkout_lock, removal, owners)
            .await
        {
            Ok(reason) => reason,
            Err(error) => {
                tracing::warn!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "could not verify removal of a merged worktree"
                );
                Some("Worktree kept · Couldn't verify safe removal")
            }
        };
        let mut statements = vec![
            session_exists_statement(&session),
            writable_statement(session),
        ];
        let mut updated = record.clone();
        if let Some(reason) = reason {
            updated.link.cleanup_result =
                Some(held_result(&self.deps.git, &self.deps.reads, session, record, reason).await?);
            statements.push(links::replace(session, record, &updated));
            self.deps.writer.write(statements).await?;
        } else {
            let tree = record
                .cleanup_tree
                .expect("removal verified a bound worktree");
            let row = self.require_worktree(&tree).await?;
            updated.link.cleanup_result = Some(RequestCleanupResult::Removed {});
            let now = WireInstant::now();
            statements.push(transition_statement(
                STAMP_CLEANED_SQL,
                &tree,
                &now,
                Some(1),
            ));
            statements.push(links::replace(session, record, &updated));
            self.emit_retirement(
                &row,
                true,
                now,
                RecordRetirementOptions {
                    transactional_prelude: statements,
                    ..RecordRetirementOptions::default()
                },
            )
            .await?;
        }
        Ok(())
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
            || !record.matches_request(detail)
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
        if row.created_by_session_id != session
            || row.branch_name.as_str() != detail.head_branch.as_str()
            || cleanup_tree(&self.deps.reads, session, place, detail, Some(tree)).await?
                != Some(tree)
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
        let registered = RegisteredWorktree {
            common,
            registration,
        };
        let host_records = if distribution_place(place).is_some() {
            let owner = stored_folder_key(place, folder);
            wsl::check_writes(git.spawner(), Some(&owner))?;
            // Creation on Windows and cleanup inside the guest use distinct
            // reservation tables. Protect both until the guest settles.
            Some(
                try_hold_records_in(&git, place, &registered.common)
                    .await?
                    .ok_or_else(changed)?,
            )
        } else {
            None
        };
        let prior = if row.state == WorktreeState::Retired {
            let (setup, saved) = self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, WorktreeServiceError>(reader.query_row(
                        "SELECT retired_setup, cleanup_source FROM worktrees
                     WHERE id=?1 AND cleaned_at IS NULL",
                        [tree.to_string()],
                        |row| {
                            Ok((
                                text_column(row, 0, |text| {
                                    serde_json::from_str::<RetiredSetup>(&text)
                                        .map_err(StoredJsonFault::from)
                                })?,
                                text_column(row, 1, |text| {
                                    serde_json::from_str::<CleanupSource>(&text)
                                        .map_err(StoredJsonFault::from)
                                })?,
                            ))
                        },
                    )?)
                })
                .await?;
            let RetiredSetup::Merged {
                digest,
                request: original,
                identity,
                viewer,
                head,
            } = setup
            else {
                return Ok(Some("Worktree kept · Different removal in progress"));
            };
            if original != *request
                || identity != detail.review_context.request_id
                || viewer != detail.review_context.viewer_id
                || head != detail.head_commit_id
                || saved.source.registered != registered
            {
                return Ok(Some("Worktree kept · Original checkout changed"));
            }
            if live_entry_kind(&git, place, folder).await?.is_none() {
                return Ok(live_entry_kind(&git, place, &saved.source.record)
                    .await?
                    .is_some()
                    .then_some("Worktree kept · Git record still present"));
            }
            Some((digest, saved))
        } else {
            None
        };
        let Some(deletion) = self.deps.occupancy.hold_for_deletion(&key) else {
            return Ok(Some("Worktree kept · Folder in use"));
        };
        if self
            .is_folder_in_use(&git, place, &row, &key, &mut FolderKeys::default())
            .await?
        {
            return Ok(Some("Worktree kept · Folder in use"));
        }
        let other = request.clone();
        let shared = self
            .deps
            .reads
            .read(ReadLength::Short, move |reader| {
                let linked = links::shared(reader, session, &other)?;
                let pending = reader.prepare(PENDING_USE)?.exists(rusqlite::params![
                    tree.text().as_str(),
                    session.text().as_str(),
                    other.url.0.as_str()
                ])?;
                Ok::<_, LinkError>(linked || pending)
            })
            .await?;
        if shared {
            return Ok(Some(
                "Worktree kept · Another session or transfer may need it",
            ));
        }
        let require_idle = || async {
            hold_processes_in_folder(owners, &key, FolderAction::RequireIdle)
                .await
                .map_err(|error| {
                    tracing::debug!(
                        error = &error as &(dyn Error + 'static),
                        "worktree may have live processes"
                    );
                    "Worktree kept · A terminal or setup may be running"
                })
        };
        let mut holds = match require_idle().await {
            Ok(holds) => holds,
            Err(reason) => return Ok(Some(reason)),
        };
        holds.push(Box::new(deletion));
        if let Some(records) = host_records {
            holds.push(Box::new(records));
        }
        let finishing = if let Some((_, saved)) = &prior {
            let head = crate::wsl::join(place, &saved.source.record, "HEAD");
            live_entry_kind(&git, place, &head).await?.is_none()
        } else {
            false
        };
        let (cleanup, step) = if finishing {
            let (_, saved) = prior.expect("only a recorded removal can be finishing");
            (saved, CleanupStep::Finish)
        } else {
            let source = WorktreeSource::identify(&git, place, folder, registered).await?;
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
            let (digest, cleanup) = if let Some((digest, saved)) = prior {
                if saved.source != source {
                    return Ok(Some("Worktree kept · Original checkout changed"));
                }
                (digest, saved)
            } else {
                let Some(digest) = setup_digest(&git, place, folder).await? else {
                    return Ok(Some("Worktree kept · Local submodule data"));
                };
                (digest, select_cleanup(&git, place, source, folder).await?)
            };
            (cleanup, CleanupStep::Remove(Some(digest)))
        };

        // A restart after HEAD was removed can only finish the recorded links.
        // Resolve hosting from the attached repository in that case.
        let root = if finishing {
            Path::new(mount.canonical_root.as_str())
        } else {
            folder
        };
        let host = GitHosting::open(&git, place, root, &self.deps.reads).await?;
        if host.unambiguous_request(request.number).await? != *request {
            return Ok(Some("Worktree kept · Repository changed"));
        }
        let mut guard = retirement_checks(&row, record, &cleanup.source.registered);
        let retirement = if row.state == WorktreeState::Retired {
            guard.push(WriteStatement {
                sql: UNRELEASED_RUN_IN_WORKTREE_SQL.as_str().into(),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@worktree_id",
                    &tree.to_string(),
                )]),
                expected_row_count: Some(0),
            });
            None
        } else {
            let CleanupStep::Remove(Some(digest)) = &step else {
                return Err(changed().into());
            };
            guard.push(mark_cleanup_started(&row, &cleanup)?);
            Some(RetiredSetup::Merged {
                digest: digest.clone(),
                request: request.clone(),
                identity: detail.review_context.request_id.clone(),
                viewer: detail.review_context.viewer_id.clone(),
                head: detail.head_commit_id.clone(),
            })
        };
        // Recheck the host after Git stops its file watch. Then the disk checks
        // the checkout again before the final process scan and reservation.
        let commit = async {
            if self
                .is_folder_in_use(&git, place, &row, &key, &mut FolderKeys::default())
                .await?
            {
                return Err(WorktreeCleanupError::Kept("Worktree kept · Folder in use"));
            }
            if !finishing
                && checkout_head(&git, place, folder)
                    .await
                    .map_err(|error| WorktreeCleanupError::Record(io::Error::other(error)))?
                    .as_ref()
                    != Some(&detail.head_commit_id)
            {
                return Err(changed());
            }
            // The original holds prevent new opens, but an existing terminal
            // or descendant outside the worktree may have changed directory.
            require_idle().await.map_err(WorktreeCleanupError::Kept)?;
            let statements = if let Some(setup) = retirement {
                Self::prepare_retirement(
                    &row,
                    &WireInstant::now(),
                    RecordRetirementOptions {
                        retired_setup: Some(setup),
                        transactional_prelude: guard,
                        ..RecordRetirementOptions::default()
                    },
                )
                .transactional_prelude
            } else {
                guard
            };
            self.deps
                .writer
                .write(statements)
                .await
                .map_err(WorktreeServiceError::from)?;
            // The writer itself may have queued. Keep the original holds in
            // place and scan once more before releasing the disk to unlink.
            require_idle().await.map_err(WorktreeCleanupError::Kept)?;
            Ok(())
        };
        let directory = cleanup.source.record.clone();
        match clean_selected(
            &git,
            place,
            cleanup,
            folder,
            step,
            holds,
            Some(Approval::Host {
                review: Box::pin(confirm_merge(&host, request, detail)),
                commit: Box::pin(commit),
            }),
        )
        .await
        {
            Ok(_) => Ok(None),
            Err(WorktreeCleanupError::Kept(reason)) => Ok(Some(reason)),
            Err(error) => {
                // The guest can lose its reply after removing the last folder.
                // Only a committed retirement and both absent names prove completion.
                if self.require_worktree(&tree).await?.state == WorktreeState::Retired
                    && live_entry_kind(&git, place, folder).await?.is_none()
                    && live_entry_kind(&git, place, &directory).await?.is_none()
                {
                    return Ok(None);
                }
                Err(error.into())
            }
        }
    }
}

// The transaction sees both new users and changes to the request or worktree
// that arrived while process, Git or hosting checks were in flight.
fn retirement_checks(
    row: &WorktreeRow,
    record: &PortableLink,
    registered: &RegisteredWorktree,
) -> Vec<WriteStatement> {
    let tree = row.id;
    let session = row.created_by_session_id;
    let request = &record.link.request;
    let mut guard = vec![
        session_exists_statement(&session),
        writable_statement(session),
        links::replace(session, record, record),
        links::require_only_session(session, request),
        WriteStatement {
            sql: PENDING_USE.into(),
            bindings: StatementBindings::Positional(vec![
                tree.to_string().into(),
                session.to_string().into(),
                request.url.0.as_str().to_owned().into(),
            ]),
            expected_row_count: Some(0),
        },
    ];
    guard.push(WriteStatement {
        sql: format!(
            "SELECT 1 FROM worktrees wt JOIN repo_mounts mount ON wt.repo_mount_id=mount.id
                   JOIN sessions owner ON owner.id=wt.created_by_session_id
                 WHERE wt.id=?1 AND wt.state='{}' AND owner.state='{}' AND mount.state='{}'
                   AND wt.fs_root=?2 AND wt.branch_name=?3 AND wt.git_registration=?4
                   AND json_extract(mount.metadata, '{COMMON_DIR_METADATA_PATH}')=?5
                   AND mount.place IS ?6 AND wt.cleaned_at IS NULL AND wt.pending_link IS NULL
                   AND wt.pending_rebuild IS NULL AND {NO_PENDING_DISCARD}
                   AND NOT EXISTS (SELECT 1 FROM worktrees other JOIN repo_mounts other_mount
                     ON other.repo_mount_id=other_mount.id
                     WHERE other_mount.place IS mount.place AND other.fs_root=wt.fs_root
                       AND {})",
            <&'static str>::from(WorktreeState::Retired),
            <&'static str>::from(SessionState::Active),
            <&'static str>::from(RepoMountState::Attached),
            super::live_worktree_state_predicate("other"),
        )
        .into(),
        bindings: StatementBindings::Positional(vec![
            tree.to_string().into(),
            row.fs_root.as_str().to_owned().into(),
            row.branch_name.as_str().to_owned().into(),
            registered.registration.text().into(),
            registered.common.to_string_lossy().into_owned().into(),
            place_value(row.place.as_ref()),
        ]),
        expected_row_count: Some(1),
    });
    guard
}

async fn confirm_merge(
    host: &GitHosting<'_>,
    request: &ChangeRequestIdentity,
    detail: &ChangeRequestDetail,
) -> Result<(), WorktreeCleanupError> {
    let check = |error| WorktreeCleanupError::Record(io::Error::other(error));
    let requests = host
        .summaries(detail.head_branch.as_str())
        .await
        .map_err(check)?;
    if requests
        .iter()
        .any(|other| other.state == ChangeRequestState::Open)
    {
        return Err(WorktreeCleanupError::Kept(
            "Worktree kept · Another request uses this branch",
        ));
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
        return Err(WorktreeCleanupError::Kept(
            "Worktree kept · Couldn't confirm the merge",
        ));
    }
    let (head, context) = host.reviewed_head(request.number).await.map_err(check)?;
    if head != detail.head_commit_id
        || context.request_id != detail.review_context.request_id
        || context.viewer_id != detail.review_context.viewer_id
        || host
            .unambiguous_request(request.number)
            .await
            .map_err(check)?
            != *request
    {
        return Err(WorktreeCleanupError::Kept(
            "Worktree kept · Request or account changed",
        ));
    }
    Ok(())
}

// Check the same markers again on a retry before selecting any files.
async fn still_clean(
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
    let busy = if let Some(guest) = distribution_place(place) {
        git.guest_read::<bool>(guest, &Request(Work::RecordBusy(source.record.clone())))
            .await
    } else {
        record_busy(&source.record).await
    }
    .map_err(WorktreeCleanupError::Record)?;
    Ok(!busy)
}
