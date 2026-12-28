//! A transcript is published before the receiving session commits. A reservation
//! records the private temporary namespace before writing any bytes, then the
//! creating handle before renaming. Only the birth or activation can adopt it.

use std::cell::Cell;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension as _;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_platforms::{EntryIdentity, FileFacts, HeldFolder, file_facts_of};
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

/// Identifies repeat checkpoint passes from the same process so they cannot confirm retirement.
pub(crate) static PROCESS: LazyLock<String> = LazyLock::new(|| mint_uuid_v7().to_string());

fn ticket() -> ClientUuid {
    ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID")
}

// The sealed proof is immutable for this unique ticket. Verify can charge the
// same statement before the destination has even created the file.
fn adoption(
    session: SessionId,
    transfer: Option<SessionTransferId>,
    ticket: &ClientUuid,
) -> WriteStatement {
    WriteStatement {
        sql:
            "DELETE FROM session_pending_transcripts
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
                AND stage_only=0 AND retired_by IS NULL AND json_type(proof,'$.published')='object'"
                .into(),
        bindings: StatementBindings::Positional(vec![
            session.to_string().into(),
            transfer.map(|id| id.to_string()).into(),
            ticket.as_str().to_owned().into(),
        ]),
        expected_row_count: Some(1),
    }
}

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
    retired_by: Option<String>,
    abandoned: bool,
    stage_only: bool,
}

impl Pending {
    async fn read(
        reads: &DatabaseReadPool,
        session: SessionId,
        ticket: Option<ClientUuid>,
    ) -> Result<Option<Self>, TransferError> {
        reads
            .read(ReadLength::Short, move |db| {
                Ok(db
                    .query_row(
                        &format!(
                            "SELECT transfer_id,ticket,proof,retired_by,{ABANDONED},stage_only
                               FROM session_pending_transcripts p
                              WHERE (session_id=?1 AND stage_only=0 AND ?2 IS NULL)
                                 OR (ticket=?2 AND session_id=?1)"
                        ),
                        (session.to_string(), ticket.as_ref().map(ClientUuid::as_str)),
                        |row| {
                            Ok(Self {
                                session,
                                transfer: optional_text_column(row, 0, |value| {
                                    SessionTransferId::new(&value)
                                })?,
                                ticket: text_column(row, 1, closed_word)?,
                                proof: text_column(row, 2, |value| serde_json::from_str(&value))?,
                                retired_by: row.get(3)?,
                                abandoned: row.get(4)?,
                                stage_only: row.get(5)?,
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
                self.retired_by.clone().into(),
                i64::from(self.stage_only).into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    async fn reserve(
        &self,
        writer: &DatabaseWriter,
        previous: Option<Pending>,
    ) -> Result<(), TransferError> {
        let mut statements = Vec::new();
        if let Some(previous) = previous {
            statements.push(previous.supersede()?);
        }
        statements.push(self.statement(
            "INSERT INTO session_pending_transcripts(session_id,transfer_id,ticket,proof,retired_by,stage_only)
             SELECT ?1,?2,?3,?4,?5,?6 WHERE
                (?2 IS NULL AND NOT EXISTS(SELECT 1 FROM session_create_requests WHERE session_id=?1))
                OR EXISTS(SELECT 1 FROM session_transfers WHERE id=?2 AND incoming=1
                    AND destination_session_id=?1 AND phase='checking')",
        )?);
        writer.write(statements).await.map_err(io::Error::other)?;
        Ok(())
    }

    async fn save(&self, writer: &DatabaseWriter) -> Result<(), TransferError> {
        writer
            .write(vec![self.statement(
                "UPDATE session_pending_transcripts SET proof=?4
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
                AND retired_by IS ?5 AND stage_only=?6 AND json_type(proof,'$.published')='null'",
            )?])
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    fn release(&self) -> Result<WriteStatement, TransferError> {
        self.statement(
            "DELETE FROM session_pending_transcripts
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
                AND proof=?4 AND retired_by IS ?5 AND stage_only=?6",
        )
    }

    // A non-durable temporary removal can roll back even after a replacement
    // ticket commits. Relinquish the final name and retain the old namespace.
    fn supersede(mut self) -> Result<WriteStatement, TransferError> {
        if HeldFolder::DURABLE_DIRECTORY_FLUSH {
            return self.release();
        }
        self.retired_by = Some(PROCESS.as_str().to_owned());
        self.statement(
            "UPDATE session_pending_transcripts SET retired_by=?5, stage_only=1
              WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
                AND proof=?4 AND stage_only=?6",
        )
    }

    // A canceled operation on a volume without durable directory removal
    // may have left proof for a directory another owner has since recreated.
    fn replaced(&self, folder: &StoredTree) -> io::Result<bool> {
        Ok((self.stage_only
            || (!HeldFolder::DURABLE_DIRECTORY_FLUSH && self.abandoned && folder.is_present()))
            && !folder.matches_recorded_tree(&self.proof.folder)?)
    }

    fn clear_stage(&self, folder: &StoredTree) -> io::Result<bool> {
        folder.require_recorded_tree(&self.proof.folder)?;
        let removed = Cell::new(false);
        if folder.is_present()
            && let Some(error) = folder
                .held()?
                .remove_atomic_write_leftovers(folder.path(), |target| {
                    let selected = target == self.ticket.as_str();
                    if selected {
                        removed.set(true);
                    }
                    selected
                })
                .into_iter()
                .next()
        {
            return Err(error);
        }
        folder.verify()?;
        Ok(removed.get())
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

    /// Verify the receiving slot and hold it through publication. Preflight
    /// budgets adoption even when a pre-existing return needs verification only.
    pub(in crate::create) async fn prepare(
        self,
        forks: &SessionForks,
        session: SessionId,
        transfer: Option<SessionTransferId>,
        activate: bool,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<Hold, TransferError> {
        let hold = Arc::new(COPIES_LOCK.try_read(session).ok_or_else(changed)?);
        let writer = &forks.creation.writer;
        let pending = Pending::read(&forks.creation.reads, session, None).await?;
        let Self {
            data,
            seed,
            write,
            cancel,
        } = self;
        let stop = cancel.clone();
        let worker = Arc::clone(&hold);
        let (folder, current, pending, data, seed, replaced) = run_blocking(move || {
            let _hold = worker;
            let path = session_storage_folder(data.path(), &session);
            let folder = data.select(&path)?;
            let mut replaced = false;
            if let Some(pending) = &pending {
                if transfer.is_none()
                    || pending.transfer.is_none()
                    || (!pending.abandoned
                        && (pending.transfer != transfer
                            || pending.retired_by.is_some()
                            || pending.proof.size != seed.size.get()
                            || pending.proof.digest != seed.digest))
                {
                    return Err(changed());
                }
                replaced = pending.replaced(&folder)?;
                if !replaced {
                    if activate {
                        pending.clear_stage(&folder)?;
                    } else {
                        folder.require_recorded_tree(&pending.proof.folder)?;
                    }
                }
            }
            let current = seed.existing_transcript(&data, session, || {
                check_cancel(&stop).map_err(io::Error::other)
            })?;
            if let (Some(pending), Some(facts)) = (&pending, current) {
                if pending.abandoned {
                    return Err(changed());
                }
                if activate {
                    pending.flush_publication(&folder, facts, &stop)?;
                } else {
                    pending.check(facts)?;
                }
            } else if let Some(pending) = &pending
                && !replaced
                && folder.is_present()
                && let Some(facts) = pending.proof.published
                && folder
                    .held()?
                    .retiring_file_name(
                        folder.path(),
                        Path::new(PLANNING_TRANSCRIPT_FILE_NAME),
                        facts,
                    )?
                    .is_some()
            {
                // An interrupted removal may still own the original under its claim.
                return Err(changed());
            }
            if activate && pending.is_some() && !folder.is_present() {
                folder.flush_ancestry()?;
            } else {
                folder.verify()?;
            }
            check_cancel(&stop)?;
            Ok::<_, TransferError>((folder, current, pending, data, seed, replaced))
        })
        .await
        .map_err(io::Error::other)??;
        if !activate {
            statements.push(adoption(session, transfer, &ticket()));
            return Ok(hold);
        }
        let (mut pending, facts) = if let Some(facts) = current {
            let Some(pending) = pending else {
                // A returning file that predates this operation is never ours to remove.
                return transfer.map(|_| hold).ok_or_else(changed);
            };
            (pending, facts)
        } else {
            let mut previous = pending;
            let created_folder = !folder.is_present();
            let folder = if created_folder {
                // A lost directory can only be replaced after discharging its
                // exact ticket. A crash after mkdir must not bind it to the old tree.
                if let Some(missing) = previous.take() {
                    writer
                        .write(vec![missing.supersede()?])
                        .await
                        .map_err(io::Error::other)?;
                    // Recreate from the held missing selection, rejecting a
                    // changed parent or a competing creation.
                    let worker = Arc::clone(&hold);
                    run_blocking(move || {
                        let _hold = worker;
                        folder.recreate()
                    })
                    .await
                    .map_err(io::Error::other)??
                } else {
                    data.create_run(folder.path().to_owned()).await?
                }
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
            let mut pending = Pending {
                session,
                transfer,
                ticket: ticket(),
                retired_by: None,
                abandoned: false,
                stage_only: false,
                proof: Proof {
                    folder: original,
                    // A local fork owns its fresh session id, including when
                    // checkpoint storage created the parent ahead of us.
                    remove_empty_folder: created_folder
                        || transfer.is_none()
                        || (!replaced
                            && previous
                                .as_ref()
                                .is_some_and(|old| old.proof.remove_empty_folder)),
                    size: seed.size.get(),
                    digest: seed.digest.clone(),
                    entry: None,
                    published: None,
                },
            };
            // Never rewrite a sealed proof. The old ticket and the new one
            // exchange ownership in one transaction after verified absence.
            pending.reserve(writer, previous).await?;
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
        statements.push(adoption(session, transfer, &pending.ticket));
        Ok(hold)
    }
}

/// Select tickets left after a failed creation or a durably canceled or failed incoming
/// transfer without a surviving owner. A successful publication consumes its exact ticket.
pub(crate) const ABANDONED: &str = "(
    (p.transfer_id IS NULL AND NOT EXISTS(
        SELECT 1 FROM session_create_requests WHERE session_id=p.session_id))
    OR EXISTS(SELECT 1 FROM session_transfers t
        WHERE t.id=p.transfer_id AND t.destination_session_id=p.session_id AND t.incoming=1
          AND t.phase IN ('canceled','failed')
          AND NOT EXISTS(SELECT 1 FROM session_owners WHERE transfer_id=t.id)))";

/// Immediate rollback selects the active operation. A recovery pass selects
/// exactly the ticket it observed, even if a retry now owns the session slot.
pub(crate) enum Retirement {
    /// Roll back the current transfer or a local copy with no transfer ID.
    Operation(Option<SessionTransferId>),
    /// Retire only the reservation observed during recovery.
    Ticket(ClientUuid),
}

/// Drain any uncertain write before re-reading the reservation. The copies lock
/// keeps another install, its blocking workers and session purge out of this check.
pub(crate) async fn retire(
    data: &RemovalRoot,
    reads: &DatabaseReadPool,
    writer: &DatabaseWriter,
    session: SessionId,
    retirement: Retirement,
) -> Result<bool, TransferError> {
    let Some(exclusive) = COPIES_LOCK.try_write(session) else {
        // The checkpoint pass can retry once the current writer releases it.
        return Ok(false);
    };
    writer.flush().await;
    let (ticket, operation) = match retirement {
        Retirement::Operation(transfer) => (None, Some(transfer)),
        Retirement::Ticket(ticket) => (Some(ticket), None),
    };
    let Some(mut pending) = Pending::read(reads, session, ticket).await? else {
        return Ok(false);
    };
    if operation.is_some_and(|transfer| pending.transfer != transfer)
        || (!pending.stage_only && !pending.abandoned)
        || pending.retired_by.as_deref() == Some(PROCESS.as_str())
    {
        return Ok(false);
    }
    // Disarm the previous process's observation before touching storage. If
    // this attempt stops after another removal, retain the proof again.
    let rechecking = pending.retired_by.is_some();
    if rechecking {
        let recheck = pending.statement(
            "UPDATE session_pending_transcripts SET retired_by=NULL
             WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
               AND proof=?4 AND retired_by IS ?5 AND stage_only=?6",
        )?;
        writer
            .write(vec![recheck])
            .await
            .map_err(io::Error::other)?;
        pending.retired_by = None;
    }
    let interrupted = pending.proof.published.is_none();
    let data = data.clone();
    let (mut pending, folder, data, exclusive, mut removed, replaced) = run_blocking(move || {
        let folder = data.select(&session_storage_folder(data.path(), &session))?;
        if pending.replaced(&folder)? {
            // The original namespace is gone. No other tree is ours to sweep.
            return Ok((pending, folder, data, exclusive, false, true));
        }
        let removed = pending.clear_stage(&folder)?;
        if !pending.stage_only
            && pending.proof.published.is_none()
            && pending.proof.entry.is_some()
            && folder.is_present()
            && let Some((_, facts)) = folder
                .held()?
                .open_isolated_file(folder.path(), Path::new(PLANNING_TRANSCRIPT_FILE_NAME))?
        {
            pending.check(facts)?;
            pending.proof.published = Some(facts);
        }
        Ok::<_, TransferError>((pending, folder, data, exclusive, removed, false))
    })
    .await
    .map_err(io::Error::other)??;
    // The exact final facts also identify an interrupted removal's private claim.
    if interrupted && pending.proof.published.is_some() {
        pending.save(writer).await?;
    }
    let (release, _exclusive) = run_blocking(move || {
        if pending.stage_only || replaced {
            folder.verify()?;
        } else if folder.is_present() {
            let held = folder.held()?;
            if let Some(facts) = pending.proof.published {
                pending.check(facts)?;
                removed |= held.remove_retiring_file(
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
                    Ok(()) => {
                        removed = true;
                        data.select(folder.path())?.flush_ancestry()?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    Err(error) => return Err(error.into()),
                }
            }
        } else {
            folder.flush_ancestry()?;
        }
        let finish = if HeldFolder::DURABLE_DIRECTORY_FLUSH || (rechecking && !removed) {
            pending.release()?
        } else {
            pending.retired_by = Some(PROCESS.as_str().to_owned());
            pending.statement(
                "UPDATE session_pending_transcripts SET retired_by=?5
                 WHERE session_id=?1 AND transfer_id IS ?2 AND ticket=?3
                   AND proof=?4 AND retired_by IS NULL AND stage_only=?6",
            )?
        };
        Ok::<_, TransferError>((finish, exclusive))
    })
    .await
    .map_err(io::Error::other)??;
    writer
        .write(vec![release])
        .await
        .map_err(io::Error::other)?;
    Ok(true)
}
