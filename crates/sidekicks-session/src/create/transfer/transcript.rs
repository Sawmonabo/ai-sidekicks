//! A transcript is published before the receiving session commits. A reservation
//! records the private temporary namespace before writing any bytes, then the
//! creating handle before renaming. Only the birth or activation can adopt it.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_platforms::{EntryIdentity, FileFacts, file_facts_of};
use sidekicks_provider::hand_over::PLANNING_TRANSCRIPT_FILE_NAME;
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::removal::{RemovalRoot, RunFolderIdentity, StoredTree};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio_util::sync::CancellationToken;

use super::{AdmittedSeed, SessionForks, TransferError, changed, check_cancel};
use crate::checkpoints::copies::COPIES_LOCK;

type WriteCopy = Box<dyn FnOnce(&File) -> io::Result<()> + Send + Sync>;
type Hold = Arc<KeyReadHold<'static, SessionId>>;

/// A verified source held by the payload store. No destination has been written yet.
pub struct TranscriptCopy {
    data: RemovalRoot,
    seed: AdmittedSeed,
    cancel: CancellationToken,
    write: WriteCopy,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    folder: RunFolderIdentity,
    remove_empty_folder: bool,
    size: u64,
    digest: Sha256Hex,
    // A rename can change timestamps. Bind the handle before the rename
    // and record the final facts after the writer has closed.
    entry: Option<EntryIdentity>,
    published: Option<FileFacts>,
}

struct Pending {
    session: SessionId,
    transfer: Option<SessionTransferId>,
    ticket: ClientUuid,
    proof: Proof,
}

impl Pending {
    async fn read(
        reads: &DatabaseReadPool,
        session: SessionId,
        abandoned_only: bool,
    ) -> Result<Option<Self>, TransferError> {
        reads
            .read(ReadLength::Short, move |db| {
                Ok(db
                    .query_row(
                        &format!(
                            "SELECT transfer_id,ticket,proof FROM session_pending_transcripts p
                  WHERE session_id=?1 AND (NOT ?2 OR {ABANDONED})"
                        ),
                        (session.to_string(), abandoned_only),
                        |row| {
                            Ok(Self {
                                session,
                                transfer: optional_text_column(row, 0, |value| {
                                    SessionTransferId::new(&value)
                                })?,
                                ticket: text_column(row, 1, closed_word)?,
                                proof: text_column(row, 2, |value| serde_json::from_str(&value))?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await
    }

    fn statement(&self, sql: &'static str) -> Result<WriteStatement, TransferError> {
        Ok(WriteStatement {
            sql: sql.into(),
            bindings: StatementBindings::Positional(vec![
                self.session.to_string().into(),
                self.transfer.map(|id| id.to_string()).into(),
                self.ticket.as_str().to_owned().into(),
                serde_json::to_string(&self.proof)?.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    async fn reserve(&self, writer: &DatabaseWriter) -> Result<(), TransferError> {
        writer.write(vec![self.statement(
            "INSERT INTO session_pending_transcripts(session_id,transfer_id,ticket,proof)
             SELECT ?1,?2,?3,?4 WHERE
                (?2 IS NULL AND NOT EXISTS(SELECT 1 FROM session_create_requests WHERE session_id=?1))
                OR EXISTS(SELECT 1 FROM session_transfers WHERE id=?2 AND incoming=1
                    AND destination_session_id=?1 AND phase='checking')",
        )?]).await.map_err(io::Error::other)?;
        Ok(())
    }

    async fn save(&self, writer: &DatabaseWriter) -> Result<(), TransferError> {
        writer
            .write(vec![self.statement(
                "UPDATE session_pending_transcripts SET proof=?4
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3",
            )?])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    fn release(&self) -> Result<WriteStatement, TransferError> {
        self.statement(
            "DELETE FROM session_pending_transcripts
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3 AND proof=?4",
        )
    }

    fn clear_stage(&self, folder: &StoredTree) -> io::Result<()> {
        folder.require_recorded_tree(&self.proof.folder)?;
        if folder.is_present()
            && let Some(error) = folder
                .held()?
                .remove_atomic_write_leftovers(folder.path(), |target| {
                    target == self.ticket.as_str()
                })
                .into_iter()
                .next()
        {
            return Err(error);
        }
        folder.verify()
    }

    fn check(&self, facts: FileFacts) -> Result<(), TransferError> {
        if self.proof.entry != Some(facts.identity)
            || self
                .proof
                .published
                .is_some_and(|recorded| recorded != facts)
            || facts.size != self.proof.size
            || facts.link_count != 1
        {
            return Err(changed());
        }
        Ok(())
    }

    // A retry can see a rename whose directory flush never completed.
    // Confirm that the same verified file still owns the name after flushing.
    fn flush_publication(
        &self,
        folder: &StoredTree,
        facts: FileFacts,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        self.check(facts)?;
        check_cancel(cancel)?;
        folder.flush_ancestry()?;
        if folder
            .held()?
            .open_isolated_file(folder.path(), Path::new(PLANNING_TRANSCRIPT_FILE_NAME))?
            .is_none_or(|(_, current)| current != facts)
        {
            return Err(changed());
        }
        check_cancel(cancel)
    }
}

impl TranscriptCopy {
    /// Keep the original root and the payload owner's streaming digest check.
    pub fn new(
        data: &RemovalRoot,
        seed: AdmittedSeed,
        cancel: CancellationToken,
        write: impl FnOnce(&File) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            data: data.clone(),
            seed,
            cancel,
            write: Box::new(write),
        }
    }

    /// Return the exclusion held through publication. A pre-existing return
    /// needs verification only and never becomes eligible for cleanup.
    pub(in crate::create) async fn publish(
        self,
        forks: &SessionForks,
        session: SessionId,
        transfer: Option<SessionTransferId>,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<Hold, TransferError> {
        let hold = Arc::new(COPIES_LOCK.try_read(session).ok_or_else(changed)?);
        let writer = &forks.creation.writer;
        let pending = Pending::read(&forks.creation.reads, session, false).await?;
        let Self {
            data,
            seed,
            write,
            cancel,
        } = self;
        let stop = cancel.clone();
        let worker = Arc::clone(&hold);
        let (folder, current, pending, data, seed) = run_blocking(move || {
            let _hold = worker;
            let path = session_storage_folder(data.path(), &session);
            let folder = data.select(&path)?;
            if let Some(pending) = &pending {
                if transfer.is_none()
                    || pending.transfer != transfer
                    || pending.proof.size != seed.size.get()
                    || pending.proof.digest != seed.digest
                {
                    return Err(changed());
                }
                pending.clear_stage(&folder)?;
            }
            let current = seed.existing_transcript(&data, session, || {
                check_cancel(&stop).map_err(io::Error::other)
            })?;
            if let (Some(pending), Some(facts)) = (&pending, current) {
                pending.flush_publication(&folder, facts, &stop)?;
            }
            folder.verify()?;
            Ok::<_, TransferError>((folder, current, pending, data, seed))
        })
        .await
        .map_err(io::Error::other)??;
        let (mut pending, folder) = if let Some(pending) = pending {
            (pending, folder)
        } else if current.is_some() {
            if transfer.is_none() {
                return Err(changed());
            }
            return Ok(hold);
        } else {
            let created_folder = !folder.is_present();
            let folder = if created_folder {
                data.create_run(folder.path().to_owned()).await?
            } else {
                folder
            };
            let selected = folder.clone();
            let original = run_blocking(move || {
                // The reservation must never outlive an unflushed directory creation.
                selected.flush_ancestry()?;
                selected.run_identity()
            })
            .await
            .map_err(io::Error::other)??;
            let pending = Pending {
                session,
                transfer,
                ticket: ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID"),
                proof: Proof {
                    folder: original,
                    // A local fork owns its fresh session id, including when
                    // checkpoint storage created the parent ahead of us.
                    remove_empty_folder: created_folder || transfer.is_none(),
                    size: seed.size.get(),
                    digest: seed.digest.clone(),
                    entry: None,
                    published: None,
                },
            };
            pending.reserve(writer).await?;
            (pending, folder)
        };
        let (mut pending, facts) = if let Some(facts) = current {
            (pending, facts)
        } else {
            let target = folder.path().join(pending.ticket.as_str());
            let worker = Arc::clone(&hold);
            let (folder, mut stage, identity) = run_blocking(move || {
                let _hold = worker;
                let stage = folder
                    .held()?
                    .stage_private_record(&target, &[])
                    .map_err(io::Error::other)?;
                write(stage.file())?;
                stage.file().sync_all()?;
                stage.verify()?;
                let identity = file_facts_of(stage.file())?.identity;
                Ok::<_, io::Error>((folder, stage, identity))
            })
            .await
            .map_err(io::Error::other)??;
            pending.proof.entry = Some(identity);
            pending.proof.published = None;
            pending.save(writer).await?;
            let worker = Arc::clone(&hold);
            run_blocking(move || {
                let _hold = worker;
                let name = Path::new(PLANNING_TRANSCRIPT_FILE_NAME);
                check_cancel(&cancel)?;
                stage.publish_new_while(name, || folder.verify())?;
                stage.keep();
                let facts = seed
                    .existing_transcript(&data, session, || {
                        check_cancel(&cancel).map_err(io::Error::other)
                    })?
                    .ok_or_else(changed)?;
                pending.flush_publication(&folder, facts, &cancel)?;
                Ok::<_, TransferError>((pending, facts))
            })
            .await
            .map_err(io::Error::other)??
        };
        if pending.proof.published.is_none() {
            pending.proof.published = Some(facts);
            pending.save(writer).await?;
        }
        statements.push(pending.release()?);
        Ok(hold)
    }
}

// A successful publication consumes its exact ticket. An incoming operation
// must also be durably canceled before cleanup can act, even after a restart.
pub(crate) const ABANDONED: &str = "(
    (p.transfer_id IS NULL AND NOT EXISTS(
        SELECT 1 FROM session_create_requests WHERE session_id=p.session_id))
    OR EXISTS(SELECT 1 FROM session_transfers t
        WHERE t.id=p.transfer_id AND t.destination_session_id=p.session_id AND t.incoming=1
          AND t.phase IN ('canceled','failed')
          AND NOT EXISTS(SELECT 1 FROM session_owners WHERE transfer_id=t.id)))";

/// Drain any uncertain write before re-reading the reservation. The copies lock
/// keeps another install, its blocking workers and session purge out of this check.
pub(crate) async fn retire(
    data: &RemovalRoot,
    reads: &DatabaseReadPool,
    writer: &DatabaseWriter,
    session: SessionId,
    transfer: Option<SessionTransferId>,
) -> Result<bool, TransferError> {
    let Some(exclusive) = COPIES_LOCK.try_write(session) else {
        // The checkpoint pass can retry once the current writer releases it.
        return Ok(false);
    };
    writer.flush().await;
    let Some(mut pending) = Pending::read(reads, session, true).await? else {
        return Ok(false);
    };
    if pending.transfer != transfer {
        return Ok(false);
    }
    let interrupted = pending.proof.published.is_none();
    let data = data.clone();
    let (pending, folder, data, exclusive) = run_blocking(move || {
        let folder = data.select(&session_storage_folder(data.path(), &session))?;
        pending.clear_stage(&folder)?;
        if pending.proof.published.is_none()
            && pending.proof.entry.is_some()
            && folder.is_present()
            && let Some((_, facts)) = folder
                .held()?
                .open_isolated_file(folder.path(), Path::new(PLANNING_TRANSCRIPT_FILE_NAME))?
        {
            pending.check(facts)?;
            pending.proof.published = Some(facts);
        }
        Ok::<_, TransferError>((pending, folder, data, exclusive))
    })
    .await
    .map_err(io::Error::other)??;
    // The exact final facts also identify an interrupted removal's private claim.
    if interrupted && pending.proof.published.is_some() {
        pending.save(writer).await?;
    }
    let (release, _exclusive) = run_blocking(move || {
        if folder.is_present() {
            let held = folder.held()?;
            if let Some(facts) = pending.proof.published {
                pending.check(facts)?;
                held.remove_retiring_file(
                    folder.path(),
                    Path::new(PLANNING_TRANSCRIPT_FILE_NAME),
                    facts,
                    |_, file, selected| {
                        held.verify_private_file(folder.path(), file)?;
                        let digest = checked_file_digest(
                            file,
                            selected,
                            sidekicks_platforms::file_mode_of(file)?,
                        )?;
                        if digest.as_deref() != Some(pending.proof.digest.as_str()) {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                        folder.require_recorded_tree(&pending.proof.folder)
                    },
                )?;
            }
            folder.flush_ancestry()?;
            if pending.proof.remove_empty_folder {
                match held.remove_empty(folder.path()) {
                    Ok(()) => data.select(folder.path())?.flush_ancestry()?,
                    Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok::<_, TransferError>((pending.release()?, exclusive))
    })
    .await
    .map_err(io::Error::other)??;
    writer
        .write(vec![release])
        .await
        .map_err(io::Error::other)?;
    Ok(true)
}
