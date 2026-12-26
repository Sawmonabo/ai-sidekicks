//! The prune of one ended run's snapshot refs from its owner's capture folder, which a run's
//! deletion calls, marking the folder for the next sweep's reclaim of the run's objects.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::wsl::GuestFolders;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::stored_column::optional_text_column;

use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture_folder::{
    CaptureFolder, OBJECTS_SEGMENT, git_folder_argument, lineage_marker,
};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::diagnostics::{CaptureDiagnostic, TurnSnapshotRetentionSkipReason};
use crate::git::turn_snapshot::refs::build_run_snapshot_ref_prefix;
use crate::git::turn_snapshot::repack::{CapturePacking, OwnerFoldersHold};
use crate::git::turn_snapshot::retention::{
    RunContextKey, RunContextRow, is_path_provably_absent, parse_snapshot_ref_listing,
};
use crate::wsl::distribution_place;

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
    /// The distribution reported a failed step on the disk that owns the checkout.
    #[error("{0}")]
    Guest(String),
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

impl CapturePacking {
    /// Prunes the ended run's refs and marks its folder for reclaim after a delete commits.
    /// The caller supplies the context read before that write removed the row. A failed read
    /// or prune is reported as `Skipped`, a second prune as `Pruned` with no refs.
    pub async fn prune_snapshots_for_run(
        &self,
        place: Option<&Place>,
        run_key: RunContextKey,
        held: &OwnerFoldersHold<'_>,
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
        if !held.owner.is_present() {
            return skipped(TurnSnapshotRetentionSkipReason::GitDirAbsent, None);
        }
        let owner = held.owner.clone();
        if let Err(error) = joined(
            self.folder_work()
                .run_blocking(move || owner.verify())
                .await,
        ) {
            return unusable(error);
        }
        let common = row.common_folder(held.owner.path());
        if let Some(distribution) = distribution_place(place) {
            return self
                .prune_in(
                    distribution,
                    held.owner.clone(),
                    &common,
                    row.lineage_id,
                    run_key,
                )
                .await
                .unwrap_or_else(unusable);
        }
        self.prune_here(held, &common, row.lineage_id, run_key, None)
            .await
    }

    /// Run the whole prune under the owning disk's packing locks. List, mark
    /// and delete from one selection, never resolving a moved name a second time.
    /// The delete is one transaction, so a refusal leaves all the listed refs.
    pub(in crate::git::turn_snapshot) async fn prune_here(
        &self,
        held: &OwnerFoldersHold<'_>,
        common: &Path,
        lineage: RepoMountId,
        run_key: RunContextKey,
        guest: Option<GuestFolders>,
    ) -> TurnSnapshotPruneOutcome {
        let opening = CaptureFolder::open_existing(self, held.owner.path(), common, lineage);
        let capture_folder = match opening.await {
            Ok(Some(capture_folder)) => capture_folder,
            Ok(None) => return skipped(TurnSnapshotRetentionSkipReason::GitDirAbsent, None),
            Err(failure) => return unusable(failure),
        };
        let folder = capture_folder.folder().to_owned();
        if !held.holds.iter().any(|hold| hold.key() == &folder) {
            return unusable(io::Error::other(
                "the capture folder was not held for pruning",
            ));
        }
        let owner = held.owner.clone();
        let selected = joined(
            self.folder_work()
                .run_blocking(move || {
                    PruneTarget::select(owner.descendant(&folder)?, lineage, guest)
                })
                .await,
        );
        let target = match selected {
            Ok(target) => Arc::new(target),
            Err(error) => return unusable(error),
        };
        let ref_prefix = build_run_snapshot_ref_prefix(run_key);
        let folder = target.capture.path();
        let git_dir_argument = git_folder_argument(folder);

        let listing_call = GitCall::read([
            git_dir_argument.clone(),
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            ref_prefix.as_str().into(),
        ])
        .with_environment("GIT_COMMON_DIR", folder);
        let listing = match self.git().run(None, listing_call).await {
            Ok(listing) => listing,
            // A folder removed since it was opened fails the same way as a fault (no permission, no
            // git); one stat on this failure path decides, never git's message.
            Err(failure) => {
                let reason = if is_path_provably_absent(self.git(), None, folder).await {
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
        // `--no-deref` deletes a symref planted under the prefix itself, never the branch it
        // names: the listing names the symref and its target's id, and without the flag the delete
        // would reach `refs/heads/<branch>` and report a clean prune (git 2.50.1).
        let mut parents = BTreeSet::new();
        let mut deletions = String::new();
        for entry in &entries {
            if let Some(parent) = Path::new(&entry.snapshot_ref).parent() {
                parents.insert(parent.to_owned());
            }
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
        .with_environment("GIT_COMMON_DIR", folder)
        .with_input(deletions.into_bytes());

        // The sweep waits while any refs for the marked run remain. A failed
        // transaction therefore keeps the mark safe for the next attempt.
        let before = Arc::clone(&target);
        if let Err(error) = joined(
            self.folder_work()
                .run_blocking(move || before.verify())
                .await,
        ) {
            return unusable(error);
        }
        let mark = match self.mark_reclaim_due(&target.capture, run_key).await {
            Ok(mark) => Arc::new(mark),
            Err(failure) => {
                return skipped(
                    TurnSnapshotRetentionSkipReason::ReclaimMarkFailed,
                    Some(TurnSnapshotPruneFailure::ReclaimMark(failure)),
                );
            }
        };
        let check = Arc::clone(&target);
        let marker = Arc::clone(&mark);
        let ready = joined(
            self.folder_work()
                .run_blocking(move || {
                    for parent in parents {
                        check
                            .capture
                            .descendant(&check.capture.path().join(&parent))?;
                        check
                            .capture
                            .descendant(&check.capture.path().join("logs").join(&parent))?;
                    }
                    check.verify()?;
                    marker.verify(&check.capture, run_key)
                })
                .await,
        );
        if let Err(error) = ready {
            return unusable(error);
        }
        match self.git().run(None, delete_call).await {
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

/// Keep the owner, lineage and private ref roots pinned through prune or reclaim.
pub(in crate::git::turn_snapshot) struct PruneTarget {
    /// The original selected capture folder.
    pub(in crate::git::turn_snapshot) capture: StoredTree,
    roots: Vec<StoredTree>,
    guest: Option<GuestFolders>,
}

impl PruneTarget {
    /// Require the original capture's private objects and lineage. Keep even
    /// absent ref roots so that a later substitution fails verification.
    pub(in crate::git::turn_snapshot) fn select(
        capture: StoredTree,
        lineage: RepoMountId,
        guest: Option<GuestFolders>,
    ) -> io::Result<Self> {
        let folder = capture.path();
        let mut roots = Vec::new();
        for name in [lineage_marker(lineage), OBJECTS_SEGMENT.to_owned()] {
            let required = capture.descendant(&folder.join(name))?;
            required.held()?;
            roots.push(required);
        }
        for name in ["refs", "logs", "reftable"] {
            roots.push(capture.descendant(&folder.join(name))?);
        }
        let target = Self {
            capture,
            roots,
            guest,
        };
        target.verify()?;
        Ok(target)
    }

    /// Reject changes to the mounted store, the capture and its private roots.
    pub(in crate::git::turn_snapshot) fn verify(&self) -> io::Result<()> {
        if let Some(guest) = &self.guest {
            guest.verify()?;
        }
        for root in &self.roots {
            root.verify()?;
        }
        let folder = self.capture.held()?;
        drop(folder.open_isolated_file(self.capture.path(), Path::new("packed-refs"))?);
        Ok(())
    }
}

fn unusable(error: io::Error) -> TurnSnapshotPruneOutcome {
    skipped(
        TurnSnapshotRetentionSkipReason::GitDirUnusable,
        Some(TurnSnapshotPruneFailure::CaptureFolder(error)),
    )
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
