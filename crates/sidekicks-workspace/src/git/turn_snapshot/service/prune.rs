//! The prune of one ended run's snapshot refs from its owner's capture folder, which a run's
//! deletion calls, marking the folder for the next sweep's reclaim of the run's objects.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::stored_column::optional_text_column;

use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture_folder::git_folder_argument;
use crate::git::turn_snapshot::diagnostics::{CaptureDiagnostic, TurnSnapshotRetentionSkipReason};
use crate::git::turn_snapshot::refs::build_run_snapshot_ref_prefix;
use crate::git::turn_snapshot::retention::{
    RunContextKey, RunContextRow, is_path_provably_absent, parse_snapshot_ref_listing,
};
use crate::git::turn_snapshot::service::TurnSnapshotService;

/// The statements the prune's context read prepares on a read connection: the one row read.
pub const TURN_SNAPSHOT_PRUNE_STATEMENT_CAPACITY: usize = 1;

// The run's common folder, its end, and its workspace's mount's lineage, which its capture folder
// is named for, whatever the mount's state.
const SELECT_RUN_CONTEXT_SQL: &str = "SELECT context.git_common_dir, context.released_at,
       mount.lineage_id
  FROM run_execution_contexts AS context
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE context.run_id = @run_id";

/// What one prune of a run's snapshot refs did.
#[derive(Debug)]
pub enum TurnSnapshotPruneOutcome {
    /// Every snapshot ref of the run was deleted, in one transaction; none when it had none.
    Pruned {
        /// The refs deleted.
        deleted_refs: Vec<String>,
    },
    /// Nothing was deleted, and why.
    Skipped {
        /// Why the prune stopped.
        reason: TurnSnapshotRetentionSkipReason,
        /// The failure behind it; `None` for a run not ended, with no context row or with no
        /// capture folder.
        cause: Option<TurnSnapshotPruneFailure>,
    },
}

/// The failure behind a skipped prune.
#[derive(Debug, thiserror::Error)]
pub enum TurnSnapshotPruneFailure {
    /// The run's context row could not be read.
    #[error(transparent)]
    ContextRead(Arc<RunContextReadError>),
    /// Whether the owner's capture folder exists could not be found out.
    #[error("the capture folder could not be reached")]
    CaptureFolder(#[source] std::io::Error),
    /// Listing or deleting the run's refs failed.
    #[error(transparent)]
    Git(GitError),
    /// The capture folder's reclaim mark could not be written.
    #[error("the capture folder's reclaim mark could not be written")]
    ReclaimMark(#[source] std::io::Error),
}

/// Why a run's context row could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RunContextReadError {
    /// SQLite refused the read, or a stored value did not read as its type.
    #[error("the run's context row could not be read")]
    Read(#[from] rusqlite::Error),
    /// No read connection could be had.
    #[error(transparent)]
    ReadPool(#[from] DatabaseReadError),
}

impl RunContextRow {
    /// Reads the common git folder, release instant and mount lineage at consecutive columns of
    /// a query that joins the run context. An absent context on a left join reads as `None`.
    pub fn read(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Option<Self>> {
        // Plain folders have a lineage but no common Git folder.
        let Some(lineage_id) =
            optional_text_column(row, first + 2, |text| RepoMountId::new(&text))?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            git_common_dir: row.get::<_, Option<String>>(first)?.map(PathBuf::from),
            released_at: optional_text_column(row, first + 1, WireInstant::try_from)?,
            lineage_id,
        }))
    }
}

impl TurnSnapshotService {
    /// Prunes the ended run's refs and marks its folder for reclaim after a delete commits.
    /// The caller supplies the context read before that write removed the row. A failed read
    /// or prune is reported as `Skipped`, a second prune as `Pruned` with no refs.
    pub async fn prune_snapshots_for_run(
        &self,
        place: Option<&Place>,
        run_key: RunContextKey,
        owner_folder: &Path,
        row: Result<Option<RunContextRow>, RunContextReadError>,
    ) -> TurnSnapshotPruneOutcome {
        let row = match row {
            Ok(Some(row)) => row,
            // No row means no recorded git folder; a skip, so "found nothing" stays distinct from
            // "could not look".
            Ok(None) => return skipped(TurnSnapshotRetentionSkipReason::RunContextAbsent, None),
            Err(failure) => {
                let failure = Arc::new(failure);
                CaptureDiagnostic::RunContextReadFailed {
                    run_key,
                    detail: Box::new(Arc::clone(&failure)),
                }
                .warn();
                return skipped(
                    TurnSnapshotRetentionSkipReason::RunContextUnreadable,
                    Some(TurnSnapshotPruneFailure::ContextRead(failure)),
                );
            }
        };
        // A run nobody stamps as ended stays unprunable.
        if row.released_at.is_none() {
            return skipped(TurnSnapshotRetentionSkipReason::RunNotEnded, None);
        }
        self.prune_run_refs(
            place,
            run_key,
            owner_folder,
            &row.common_folder(owner_folder),
            row.lineage_id,
        )
        .await
    }

    /// Deletes the snapshot refs of the run `run_key` from the capture folder of the owner whose
    /// folder is `owner_folder` for the repository whose common git folder is `git_common_dir`, of
    /// the run's workspace's mount lineage `lineage_id`, running git for the project at `place`;
    /// the repository itself is never written. Once a ref is listed, the folder is marked for the
    /// next sweep's reclaim before any is deleted, so no ref goes unmarked. The refs listed under
    /// the run's prefix go in one `update-ref --no-deref --stdin` transaction, all or none, so a
    /// refusal deletes none and the prune is retried. A dangling symref under the prefix, which the
    /// daemon never writes, is not listed and so not deleted. Never fails; answers `Skipped` with
    /// `GitDirAbsent`, `GitDirUnusable`, `ReclaimMarkFailed` or `RefDeleteFailed`.
    async fn prune_run_refs(
        &self,
        place: Option<&Place>,
        run_key: RunContextKey,
        owner_folder: &Path,
        git_common_dir: &Path,
        lineage_id: RepoMountId,
    ) -> TurnSnapshotPruneOutcome {
        // Opened, never made: a folder no capture made holds no ref.
        let opening =
            self.recorder
                .packing
                .existing(place, owner_folder, git_common_dir, lineage_id);
        let capture_folder = match opening.await {
            Ok(Some(capture_folder)) => capture_folder,
            Ok(None) => return skipped(TurnSnapshotRetentionSkipReason::GitDirAbsent, None),
            Err(failure) => {
                return skipped(
                    TurnSnapshotRetentionSkipReason::GitDirUnusable,
                    Some(TurnSnapshotPruneFailure::CaptureFolder(failure)),
                );
            }
        };
        let ref_prefix = build_run_snapshot_ref_prefix(run_key);
        let git_dir_argument = git_folder_argument(capture_folder.folder());

        let listing_call = GitCall::read([
            git_dir_argument.clone(),
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            ref_prefix.as_str().into(),
        ]);
        let listing = match self.recorder.git.run(place, listing_call).await {
            Ok(listing) => listing,
            // A folder removed since it was opened fails the same way as a fault (no permission, no
            // git); one stat on this failure path decides, never git's message.
            Err(failure) => {
                let reason =
                    if is_path_provably_absent(&self.recorder.git, place, capture_folder.folder())
                        .await
                    {
                        TurnSnapshotRetentionSkipReason::GitDirAbsent
                    } else {
                        TurnSnapshotRetentionSkipReason::GitDirUnusable
                    };
                return skipped(reason, Some(TurnSnapshotPruneFailure::Git(failure)));
            }
        };
        let entries = parse_snapshot_ref_listing(&listing.stdout, &ref_prefix);
        if entries.is_empty() {
            return TurnSnapshotPruneOutcome::Pruned {
                deleted_refs: Vec::new(),
            };
        }
        // Before the delete, so a stop between the two leaves a mark whose run still has refs,
        // which the sweep holds until they go, never refs deleted with no mark.
        if let Err(failure) = self
            .recorder
            .packing
            .mark_run(place, owner_folder, git_common_dir, lineage_id, run_key)
            .await
        {
            return skipped(
                TurnSnapshotRetentionSkipReason::ReclaimMarkFailed,
                Some(TurnSnapshotPruneFailure::ReclaimMark(failure)),
            );
        }

        // `--no-deref` deletes a symref planted under the prefix itself, never the branch it
        // names: the listing names the symref and its target's id, and without the flag the delete
        // would reach `refs/heads/<branch>` and report a clean prune (git 2.50.1).
        let mut deletions = String::new();
        for entry in &entries {
            writeln!(
                deletions,
                "delete {} {}",
                entry.snapshot_ref,
                entry.object_id.as_str()
            )
            .expect("writing to a string cannot fail");
        }
        let delete_call = GitCall::private_ref_write([
            git_dir_argument,
            "update-ref".into(),
            "--no-deref".into(),
            "--stdin".into(),
        ])
        .with_input(deletions.into_bytes());
        match self.recorder.git.run(place, delete_call).await {
            Ok(_) => TurnSnapshotPruneOutcome::Pruned {
                deleted_refs: entries
                    .into_iter()
                    .map(|entry| entry.snapshot_ref)
                    .collect(),
            },
            Err(failure) => skipped(
                TurnSnapshotRetentionSkipReason::RefDeleteFailed,
                Some(TurnSnapshotPruneFailure::Git(failure)),
            ),
        }
    }
}

// One run's context row, `None` when it has none.
pub(super) fn read_run_context(
    reader: &Connection,
    run_key: RunContextKey,
) -> Result<Option<RunContextRow>, RunContextReadError> {
    Ok(reader
        .prepare_cached(SELECT_RUN_CONTEXT_SQL)?
        .query_row(named_params! { "@run_id": run_key.to_string() }, |row| {
            RunContextRow::read(row, 0)
        })
        .optional()?
        .flatten())
}

fn skipped(
    reason: TurnSnapshotRetentionSkipReason,
    cause: Option<TurnSnapshotPruneFailure>,
) -> TurnSnapshotPruneOutcome {
    TurnSnapshotPruneOutcome::Skipped { reason, cause }
}
