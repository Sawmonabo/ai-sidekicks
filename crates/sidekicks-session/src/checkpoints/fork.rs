//! A fork owns the versions of the turns it inherits. Prepare the private
//! copies before publishing any checkpoint. A later restore or fork never
//! needs the parent's session, volume registrations or snapshot namespace.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_value};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::git::turn_snapshot::refs::RunSnapshotPoint;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::fork::ForkWorktree;
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::copies::{COPIES_LOCK, PendingCopy};
use super::put_back::{CheckpointFiles, PutBackError};
use super::shadows::recorded_path;
use super::store::Checkpoint;
use super::sweep::forks::PendingFolder;
use crate::run::checkout::RunCheckout;

pub(super) mod originals;
mod rows;

/// One checkpoint that survived both the parent's cuts and the selected prefix.
pub(crate) struct ForkPoint {
    /// Kept point in the readable parent prefix.
    pub(crate) original: Checkpoint,
    /// The same turn in the new session and run.
    pub(crate) copy: Checkpoint,
}

/// A private new capture folder. Keep both the purge and orphan sweep out
/// until the transaction names the copies or the failed copy is discarded.
pub(crate) struct ForkStorage {
    session: SessionId,
    writer: Arc<DatabaseWriter>,
    selected: StoredTree,
    owed: PendingFolder,
    pending: PendingCopy,
    _hold: Arc<CaptureHold>,
}

impl ForkStorage {
    /// Recheck the original folder immediately before publishing its rows.
    pub(crate) fn verify(&self) -> Result<(), PutBackError> {
        Ok(self.selected.verify()?)
    }

    /// The birth transaction now owns the private files.
    pub(crate) fn recorded(self) {
        self.pending.finish();
    }

    /// Remove only the folder held from its exclusive creation.
    pub(crate) async fn discard(self, files: &CheckpointFiles) -> Result<(), PutBackError> {
        let packing = files.turn_capture.snapshots().packing();
        sidekicks_platforms::wsl::confirm_writes(
            packing.spawner(),
            Some(&session_storage_folder(Path::new(""), &self.session)),
        )
        .await?;
        self.owed
            .remove(self.selected, &files.reads, &self.writer, packing)
            .await
    }
}

impl CheckpointFiles {
    /// The new session has no row until the fork's one append commits.
    pub(crate) async fn fork_storage(
        &self,
        session: SessionId,
        writer: Arc<DatabaseWriter>,
    ) -> Result<ForkStorage, PutBackError> {
        let data = self.windows.storage();
        let hold = CaptureHold::session_owner(data.path(), session)?;
        let pending = PendingCopy::start(session).await;
        let captures = session_storage_folder(data.path(), &session).join(CAPTURES_SEGMENT);
        let selected = data.create_run(captures).await?;
        let owed = match PendingFolder::record(
            session,
            selected.clone(),
            &self.folder_work,
            &writer,
        )
        .await
        {
            Ok(owed) => owed,
            Err(error) => {
                if let Err((_, cleanup)) = selected.remove_run().await {
                    tracing::warn!(%session, %cleanup, "the fork's empty capture folder could not be removed");
                }
                return Err(error);
            }
        };
        Ok(ForkStorage {
            session,
            writer,
            selected,
            owed,
            pending,
            _hold: hold,
        })
    }

    /// Prepare the fork's checkpoint rows and their backing files under the
    /// same original checkout admission as the selected turn.
    pub(crate) async fn inherit(
        &self,
        parent: SessionId,
        selected: &SessionWorkingFolder,
        original: &CheckoutSource,
        tree: &ForkWorktree,
        kept: &ForkStorage,
        points: Vec<ForkPoint>,
    ) -> Result<Vec<WriteStatement>, PutBackError> {
        let data = self.windows.storage();
        let fork = kept.session;
        let _hold = CaptureHold::session(&self.reads, data.path(), parent).await?;
        let _copies = COPIES_LOCK.read(parent).await;
        let repo = selected
            .repository
            .as_ref()
            .ok_or(PutBackError::NoCheckout)?;
        let snapshots = self.turn_capture.snapshots();
        let git = snapshots.packing().git();
        original.verify_bound(git, selected.place.as_ref()).await?;
        let destination = tree
            .capture_source(git, selected.place.as_ref(), repo.repo_mount_id)
            .await?;
        if destination.common() != original.common() {
            return Err(PutBackError::NoCheckout);
        }
        let checkout = |source| RunCheckout {
            source,
            place: selected.place.clone(),
            repo_mount_id: repo.repo_mount_id,
            lineage_id: repo.lineage_id,
        };
        let source = checkout(original.clone());
        let target = checkout(destination);
        let original = capture(data.path(), parent, &source);
        let copied = capture(data.path(), fork, &target);
        let working = selected.clone();
        let mut saved = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if read_working_folder(&snapshot, &parent)? != working {
                    return Err(PutBackError::NoCheckout);
                }
                rows::read(&snapshot, &working, &source, &target, parent, points)
            })
            .await?;
        kept.verify()?;
        for batch in saved.captures {
            let turns = snapshots
                .copy_captures(selected.place.as_ref(), &original, &copied, batch)
                .await?;
            if !turns.is_empty() {
                saved
                    .statements
                    .push(copied_turns(fork, &copied.source, turns)?);
            }
        }
        saved
            .originals
            .keep(
                self,
                parent,
                kept,
                &copied.source,
                selected.place.as_ref(),
                &mut saved.statements,
            )
            .await?;
        original
            .source
            .verify_bound(git, selected.place.as_ref())
            .await?;
        copied
            .source
            .verify_bound(git, selected.place.as_ref())
            .await?;
        saved.statements.push(kept.owed.release());
        Ok(saved.statements)
    }
}

fn capture(
    data: &Path,
    session: SessionId,
    checkout: &RunCheckout,
) -> sidekicks_workspace::git::turn_snapshot::capture::CheckoutCaptureInput {
    checkout.capture(
        session_storage_folder(data, &session),
        jiff::Timestamp::now(),
    )
}

// A fork has no execution contexts for the runs it inherited. Keep the verified
// openings in its birth transaction. A nested fork must prove its own copies.
fn copied_turns(
    session: SessionId,
    source: &CheckoutSource,
    turns: Vec<RunSnapshotPoint>,
) -> Result<WriteStatement, PutBackError> {
    let root = recorded_path(&source.checkout_root)?;
    let mut openings = Vec::with_capacity(turns.len());
    for point in turns {
        let RunSnapshotPoint::Turn {
            run_id,
            epoch,
            ordinal,
        } = point
        else {
            return Err(PutBackError::MissingAnchor);
        };
        openings.push((run_id, epoch, ordinal));
    }
    Ok(WriteStatement {
        sql: "UPDATE session_checkpoints SET fork_snapshot_root=?
               WHERE session_id=? AND (run_id,epoch,position) IN
                 (SELECT value ->> '$[0]', value ->> '$[1]', value ->> '$[2]' FROM json_each(?))"
            .into(),
        bindings: StatementBindings::Positional(vec![
            root.as_str().to_owned().into(),
            session.to_string().into(),
            json_list_value(&openings),
        ]),
        expected_row_count: Some(openings.len()),
    })
}
