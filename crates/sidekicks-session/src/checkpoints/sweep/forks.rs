//! A stopped fork may have written private copies before the new session
//! exists. Record the empty tree before first use. Only its birth transaction
//! or removal of that exact tree can discharge the obligation.

use std::borrow::Cow;
use std::io;
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;
use sidekicks_workspace::git::turn_snapshot::folder_work::{CaptureHold, OwnerFolderWork};
use sidekicks_workspace::git::turn_snapshot::repack::CapturePacking;
use tokio_util::sync::CancellationToken;

use super::{CheckpointSweep, CheckpointSweepCounts, CheckpointSweepError};
use crate::checkpoints::put_back::PutBackError;
use crate::checkpoints::store::shadows::UNOWNED;
use crate::create::transfer::transcript;

static RECORD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO checkpoint_owed_folders (session_id, folder_id, capture_identity)
         SELECT ?1, ?2, ?3 FROM (SELECT ?1 AS session_id) AS owed WHERE {UNOWNED}"
    )
});

static NEXT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT session_id, folder_id, capture_identity
         FROM checkpoint_owed_folders AS owed
         WHERE capture_identity IS NOT NULL AND session_id > ?1 AND {UNOWNED}
         ORDER BY session_id LIMIT 1"
    )
});

/// The exact pending capture. A later occupant of the same name has no claim
/// on this proof, even if a sweep was interrupted halfway through removal.
pub(in crate::checkpoints) struct PendingFolder {
    session: SessionId,
    id: String,
    identity: String,
}

impl PendingFolder {
    /// Reserve the new folder before a writer can publish a capture.
    /// Fail if its generation is ambiguous or another owner is present.
    pub(in crate::checkpoints) async fn record(
        session: SessionId,
        selected: StoredTree,
        work: &OwnerFolderWork,
        writer: &DatabaseWriter,
    ) -> Result<Self, PutBackError> {
        let original = work.run_blocking(move || selected.run_identity()).await??;
        let owed = Self {
            session,
            id: mint_uuid_v7().to_string(),
            identity: serde_json::to_string(&original)?,
        };
        writer
            .write(vec![owed.statement(&RECORD)])
            .await
            .map_err(io::Error::other)?;
        Ok(owed)
    }

    fn statement(&self, sql: &'static str) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Positional(vec![
                self.session.text().as_str().to_owned().into(),
                self.id.clone().into(),
                self.identity.clone().into(),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Require the original reservation when publishing a fork or finishing removal.
    pub(in crate::checkpoints) fn release(&self) -> WriteStatement {
        self.statement(
            "DELETE FROM checkpoint_owed_folders
            WHERE session_id = ?1 AND folder_id = ?2 AND capture_identity = ?3",
        )
    }

    /// Recheck ownership under the copies lock. Refuse stale proof, including
    /// an append whose reply was lost after the new session took ownership.
    pub(in crate::checkpoints) async fn remove(
        self,
        selected: StoredTree,
        reads: &DatabaseReadPool,
        writer: &DatabaseWriter,
        packing: &CapturePacking,
    ) -> Result<(), PutBackError> {
        let owed = reads
            .read(ReadLength::Short, move |reader| {
                let pending = reader
                    .prepare(&format!(
                        "SELECT 1 FROM checkpoint_owed_folders AS owed
                         WHERE session_id = ?1 AND folder_id = ?2
                           AND capture_identity = ?3 AND {UNOWNED}"
                    ))?
                    .exists((self.session.text().as_str(), &self.id, &self.identity))?;
                Ok::<_, PutBackError>(pending.then_some(self))
            })
            .await?
            .ok_or_else(|| io::Error::other("the fork's folder ownership changed"))?;
        let owner = selected
            .path()
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
            .to_owned();
        selected
            .remove_recorded_run(serde_json::from_str(&owed.identity)?)
            .await
            .map_err(|(_, error)| error)?;
        packing.forget_owner(&owner).await;
        writer
            .write(vec![owed.release()])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }
}

impl CheckpointSweep {
    /// Reclaim interrupted forks. Active writers and changed trees stay
    /// untouched. A failed removal remains due without blocking other owners.
    pub(super) async fn remove_forks(
        &self,
        stop: &CancellationToken,
        counts: &mut CheckpointSweepCounts,
    ) -> Result<(), CheckpointSweepError> {
        // At most one pending capture per session. Read one proof at a time
        // and never retain a database reader while touching the filesystem.
        let mut after = String::new();
        while !stop.is_cancelled() {
            let next = self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    reader
                        .query_row(&NEXT, [after], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                            ))
                        })
                        .optional()
                        .map_err(CheckpointSweepError::from)
                })
                .await?;
            let Some((owner, id, identity)) = next else {
                break;
            };
            after = owner;
            counts.owed_folders_examined = counts.owed_folders_examined.saturating_add(1);
            let session = match SessionId::new(&after) {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(%error, "the owner of a fork's private copies could not be read");
                    continue;
                }
            };
            let folder = PendingFolder {
                session,
                id,
                identity,
            };
            let data = self.deps.data_folder.clone();
            let Ok(admission) = CaptureHold::session_owner(data.path(), session) else {
                continue;
            };
            let Some(exclusive) = self.hold_for_removal(session).await else {
                continue;
            };
            let reads = Arc::clone(&self.deps.reads);
            let writer = Arc::clone(&self.deps.writer);
            let packing = Arc::clone(&self.deps.packing);
            let result = self
                .deps
                .packing
                .folder_work()
                .finish_removal(async move {
                    let _holds = (admission, exclusive);
                    let selected = packing
                        .folder_work()
                        .run_blocking(move || {
                            let owner = session_storage_folder(data.path(), &session);
                            data.select(&owner.join(CAPTURES_SEGMENT))
                        })
                        .await??;
                    folder.remove(selected, &reads, &writer, &packing).await
                })
                .await;
            if let Err(error) = result.map_err(PutBackError::from).flatten() {
                tracing::warn!(%session, %error, "the fork's private copies still await removal");
            }
        }
        // The same pass covers chat forks without capture folders and canceled
        // transfers whose operation staging has already disappeared.
        let mut after = String::new();
        while !stop.is_cancelled() {
            let next = self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    reader
                        .query_row(
                            &format!(
                                "SELECT session_id,ticket FROM session_pending_transcripts p
                        WHERE ticket>?1 AND retired_by IS NOT ?2 AND (stage_only=1 OR {})
                        ORDER BY ticket LIMIT 1",
                                transcript::ABANDONED
                            ),
                            (after, transcript::PROCESS.as_str()),
                            |row| {
                                Ok((
                                    text_column(row, 0, |text| SessionId::new(&text))?,
                                    text_column::<ClientUuid, _>(row, 1, closed_word)?,
                                ))
                            },
                        )
                        .optional()
                        .map_err(CheckpointSweepError::from)
                })
                .await?;
            let Some((session, ticket)) = next else {
                break;
            };
            after = ticket.as_str().to_owned();
            counts.entries_examined = counts.entries_examined.saturating_add(1);
            match transcript::retire(
                &self.deps.data_folder,
                &self.deps.reads,
                &self.deps.writer,
                session,
                transcript::Retirement::Ticket(ticket),
            )
            .await
            {
                Ok(true) => counts.entries_removed = counts.entries_removed.saturating_add(1),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        %session,
                        error = &error as &(dyn std::error::Error + 'static),
                        "the private transcript still awaits removal"
                    );
                }
            }
        }
        Ok(())
    }
}
