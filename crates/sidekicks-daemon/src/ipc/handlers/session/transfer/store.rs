//! The transfer row is the restart cursor. Every step compares its predecessor in the same
//! transaction as the effect. A cancellation that wins the race invalidates cutover.

use super::storage::TransferStorage;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, Row};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::{
    SessionTransferId, SessionTransferMode as Mode, SessionTransferPhase as Phase,
    SessionTransferPlan, SessionTransferProgress, SessionTransferStatus,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_session::links::recorded::{
    acknowledge_copy_statement, discard_purged_peers_statement,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::session::ownership::writable_statement;
use sidekicks_store::events::session::read::SessionLogReadError;
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use tokio::sync::watch;

use super::preview::words;
use super::{Endpoint, Reader, SessionTransfers, changed, internal};

const BY_ID: &str = "SELECT plan, destination_session_id, incoming, revision, phase, pin,
    request_digest, inventory_digest, total, retry, reason, storage, discard_pending
    FROM session_transfers WHERE id=?";

const STATUS: &str = "SELECT t.id, t.session_id, t.machine_id, t.destination_session_id,
    t.mode, t.phase, t.verified, t.total, t.retry, t.reason,
    json_extract(t.plan, '$.deviceId'), t.pin
    FROM session_transfers t LEFT JOIN session_owners o ON o.session_id=t.session_id
    WHERE t.incoming=0 AND t.session_id=?1
    AND (t.id=?2 OR (?2 IS NULL AND (o.transfer_id IS NULL OR o.transfer_id=t.id
      OR (o.machine_id IS NULL AND t.accepted >
          (SELECT accepted FROM session_transfers WHERE id=o.transfer_id)))))
    ORDER BY t.accepted DESC LIMIT 1";

#[derive(Debug, thiserror::Error)]
pub(super) enum ReadError {
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    #[error(transparent)]
    History(#[from] SessionLogReadError),
}

pub(super) struct Operation {
    pub(super) plan: SessionTransferPlan,
    pub(super) destination: SessionId,
    pub(super) incoming: bool,
    pub(super) revision: SafeInt<1>,
    pub(super) phase: Phase,
    pub(super) pin: String,
    pub(super) request: Sha256Hex,
    pub(super) inventory: Option<Sha256Hex>,
    pub(super) total: SafeInt<0>,
    pub(super) retry: bool,
    pub(super) reason: Option<FreeFormText<1024>>,
    pub(super) storage: Option<TransferStorage>,
    pub(super) discard_pending: bool,
}

impl Operation {
    pub(super) fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            plan: text_column(row, 0, |s| serde_json::from_str(&s))?,
            destination: text_column(row, 1, |s| SessionId::new(&s))?,
            incoming: row.get(2)?,
            revision: safe_int_column(row, 3)?,
            phase: text_column(row, 4, closed_word)?,
            pin: row.get(5)?,
            request: text_column(row, 6, |s| {
                Sha256Hex::new(s)
                    .ok_or(std::io::ErrorKind::InvalidData)
                    .map_err(std::io::Error::from)
            })?,
            inventory: optional_text_column(row, 7, |s| {
                Sha256Hex::new(s)
                    .ok_or(std::io::ErrorKind::InvalidData)
                    .map_err(std::io::Error::from)
            })?,
            total: safe_int_column(row, 8)?,
            retry: row.get(9)?,
            reason: optional_text_column(row, 10, FreeFormText::new)?,
            storage: optional_text_column(row, 11, |s| serde_json::from_str(&s))?,
            discard_pending: row.get(12)?,
        })
    }

    pub(super) fn insert(&self) -> Result<WriteStatement, HandlerError> {
        let plan = &self.plan;
        let machine = if self.incoming {
            &plan.source_machine_id
        } else {
            &plan.machine_id
        };
        let mode: &str = plan.mode.into();
        Ok(statement(
            "INSERT INTO session_transfers(id,session_id,destination_session_id,machine_id,
               incoming,revision,mode,phase,pin,request_digest,inventory_digest,plan,total,reason)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            vec![
                plan.transfer_id.to_string().into(),
                plan.session_id.to_string().into(),
                self.destination.to_string().into(),
                machine.as_str().to_owned().into(),
                i64::from(self.incoming).into(),
                i64::from(self.revision).into(),
                mode.to_owned().into(),
                phase(self.phase),
                self.pin.clone().into(),
                self.request.as_str().to_owned().into(),
                self.inventory
                    .as_ref()
                    .map(|value| value.as_str().to_owned())
                    .into(),
                serde_json::to_string(plan).map_err(internal)?.into(),
                i64::from(self.total).into(),
                self.reason.as_ref().map(|r| r.as_str().to_owned()).into(),
            ],
        ))
    }

    // Both direct and deferred admission compare the same source snapshot in
    // the transaction that makes the capture exclusive.
    pub(super) fn admission(&self) -> Vec<WriteStatement> {
        let session = self.plan.session_id;
        vec![
            writable_statement(session),
            statement(
                "SELECT 1 WHERE (SELECT MAX(sequence) FROM session_events WHERE session_id=?)=?",
                vec![
                    session.to_string().into(),
                    i64::from(self.plan.revision).into(),
                ],
            ),
        ]
    }

    pub(super) fn advance(&self, next: Phase) -> WriteStatement {
        statement(
            "UPDATE session_transfers SET phase=?, retry=0, reason=NULL,
               verified=CASE WHEN ? IN ('checking','opening','complete')
                         THEN total ELSE verified END
             WHERE id=? AND phase=? AND retry=0 AND pin=? AND revision=?",
            vec![
                phase(next),
                phase(next),
                self.plan.transfer_id.to_string().into(),
                phase(self.phase),
                self.pin.clone().into(),
                i64::from(self.revision).into(),
            ],
        )
    }

    pub(super) fn activate(&self) -> Vec<WriteStatement> {
        // A later move home proves activation of the previous outbound move even
        // if its final reply never made it back. Retire that outstanding step too.
        let mut retire = statement(
            "UPDATE session_transfers SET phase='complete',retry=0,reason=NULL,verified=total
             WHERE incoming=0 AND mode='move' AND session_id=? AND phase='opening'
               AND revision<?",
            vec![
                self.destination.to_string().into(),
                i64::from(self.revision).into(),
            ],
        );
        retire.expected_row_count = None;
        vec![
            retire,
            self.advance(Phase::Complete),
            statement(
                "INSERT INTO session_owners(session_id,machine_id,revision,transfer_id)
                 VALUES (?,NULL,?,?)
                 ON CONFLICT(session_id) DO UPDATE SET machine_id=NULL,
                   revision=excluded.revision, transfer_id=excluded.transfer_id
                 WHERE session_owners.machine_id IS NOT NULL
                   AND session_owners.revision < excluded.revision",
                vec![
                    self.destination.to_string().into(),
                    i64::from(self.revision).into(),
                    self.plan.transfer_id.to_string().into(),
                ],
            ),
        ]
    }

    pub(super) fn relinquish(&self) -> Vec<WriteStatement> {
        let mut writes = vec![self.advance(Phase::Opening)];
        if self.plan.mode == Mode::Move {
            writes.push(statement(
                "INSERT INTO session_owners(session_id,machine_id,revision,transfer_id)
                 VALUES (?,?,?,?)
                 ON CONFLICT(session_id) DO UPDATE SET machine_id=excluded.machine_id,
                   revision=excluded.revision, transfer_id=excluded.transfer_id
                 WHERE session_owners.machine_id IS NULL
                   AND session_owners.revision + 1 = excluded.revision",
                vec![
                    self.plan.session_id.to_string().into(),
                    self.plan.machine_id.as_str().to_owned().into(),
                    i64::from(self.revision).into(),
                    self.plan.transfer_id.to_string().into(),
                ],
            ));
        }
        writes
    }

    // Only a terminal nonactivation receipt can undo a committed handover.
    // Preserve the revision so earlier forwarding records remain superseded.
    pub(super) fn hand_back(&self) -> Vec<WriteStatement> {
        let mut changes = vec![statement(
            "UPDATE session_transfers SET phase='failed', retry=0, reason=?
             WHERE id=? AND phase='opening' AND incoming=0 AND pin=? AND revision=?",
            vec![
                "Destination changed · Review the transfer again"
                    .to_owned()
                    .into(),
                self.plan.transfer_id.to_string().into(),
                self.pin.clone().into(),
                i64::from(self.revision).into(),
            ],
        )];
        if self.plan.mode == Mode::Move {
            changes.push(statement(
                "UPDATE session_owners SET machine_id=NULL
                 WHERE session_id=? AND transfer_id=? AND revision=? AND machine_id=?",
                vec![
                    self.plan.session_id.to_string().into(),
                    self.plan.transfer_id.to_string().into(),
                    i64::from(self.revision).into(),
                    self.plan.machine_id.as_str().to_owned().into(),
                ],
            ));
        }
        changes
    }

    pub(super) fn cancel(&self, reason: Option<&str>) -> WriteStatement {
        let next = if reason.is_some() {
            Phase::Failed
        } else {
            Phase::Canceled
        };
        statement(
            "UPDATE session_transfers SET phase=?, reason=?, retry=0,
               discard_pending=(incoming=0 AND phase IN ('sending','checking'))
             WHERE id=? AND phase IN ('waiting','preparing','sending','checking')",
            vec![
                phase(next),
                reason.map(str::to_owned).into(),
                self.plan.transfer_id.to_string().into(),
            ],
        )
    }
}

impl SessionTransfers {
    /// A completed receipt publishes the same child-to-parent edge on the sending computer.
    pub(super) async fn complete(&self, op: &Operation) -> Result<(), HandlerError> {
        let session = op.plan.session_id;
        let mut writes = vec![op.advance(Phase::Complete)];
        if op.plan.mode == Mode::Copy {
            writes.push(acknowledge_copy_statement(op.destination, session));
            writes.push(discard_purged_peers_statement(session));
        }
        self.write(session, writes).await?;
        self.forks
            .related_ranking
            .rescore_around([session, op.destination]);
        Ok(())
    }

    pub(super) async fn read<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> Result<T, ReadError> + Send + 'static,
    ) -> Result<T, HandlerError> {
        self.reads
            .read(ReadLength::Short, query)
            .await
            .map_err(internal)
    }

    pub(super) async fn operation(
        &self,
        id: SessionTransferId,
    ) -> Result<Option<Operation>, HandlerError> {
        self.read(move |db| {
            Ok(db
                .prepare_cached(BY_ID)?
                .query_row([id.to_string()], Operation::read)
                .optional()?)
        })
        .await
    }

    pub(super) async fn pending(&self) -> Result<Vec<SessionTransferId>, HandlerError> {
        self.read(|db| {
            Ok(db
                .prepare_cached(
                    "SELECT id FROM session_transfers WHERE incoming=0 AND retry=0
                     AND phase NOT IN ('complete','canceled','failed') ORDER BY accepted",
                )?
                .query_map([], |row| {
                    text_column(row, 0, |s| SessionTransferId::new(&s))
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub(super) async fn write(
        &self,
        session: SessionId,
        statements: Vec<WriteStatement>,
    ) -> Result<(), HandlerError> {
        self.write_releasing(session, statements, false).await
    }

    pub(super) async fn write_releasing(
        &self,
        session: SessionId,
        statements: Vec<WriteStatement>,
        release: bool,
    ) -> Result<(), HandlerError> {
        let readers = self.readers.clone();
        let list = self.list_feed.clone();
        let related = self.forks.related_ranking.clone();
        let schedule = self.wake.clone();
        let wake = self.watch_wake.clone();
        let followers = self.released.clone();
        let runtime = tokio::runtime::Handle::current();
        self.writer
            .write_then(
                statements,
                Box::new(move |_| {
                    if let Some(notice) = lock(&readers).get_mut(&session) {
                        notice.depends_on_connection = false;
                        notice.changes.send_replace(());
                    }
                    list.refresh([session]);
                    related.refresh_details(session);
                    wake.notify_one();
                    runtime.spawn(followers.follow(session, release));
                    schedule.send_replace(());
                }),
            )
            .await
            .map_err(|error| {
                if matches!(error, WriteError::Refused { .. }) {
                    changed()
                } else {
                    internal(error)
                }
            })?;
        Ok(())
    }

    pub(super) fn subscribe(&self, session: SessionId) -> watch::Receiver<()> {
        let mut signals = lock(&self.readers);
        signals.retain(|_, entry| entry.changes.receiver_count() != 0);
        signals
            .entry(session)
            .or_insert_with(|| Reader {
                changes: watch::Sender::new(()),
                depends_on_connection: false,
            })
            .changes
            .subscribe()
    }

    pub(super) fn notify(&self, session: SessionId) {
        if let Some(signal) = lock(&self.readers).get(&session) {
            signal.changes.send_replace(());
        }
    }

    pub(super) async fn progress(
        &self,
        id: &SessionTransferId,
        verified: u64,
        receipt: WriteStatement,
    ) -> Result<(), HandlerError> {
        let value = SafeInt::<0>::new(verified).ok_or_else(changed)?;
        let rows = self
            .writer
            .write(vec![
                receipt,
                statement(
                    "UPDATE session_transfers SET verified=? WHERE id=?
                AND phase IN ('sending','checking','opening')
                AND incoming=0 AND retry=0 RETURNING session_id",
                    vec![i64::from(value).into(), id.to_string().into()],
                ),
            ])
            .await
            .map_err(internal)?;
        let Some(Value::Text(session)) = rows
            .last()
            .and_then(|entry| entry.rows.first())
            .and_then(|row| row.first())
        else {
            return Err(changed());
        };
        self.notify(SessionId::new(session).map_err(internal)?);
        Ok(())
    }

    pub(super) async fn status(
        &self,
        id: SessionId,
        transfer: Option<SessionTransferId>,
        origin: CallOrigin,
    ) -> Result<SessionTransferStatus, HandlerError> {
        let reading = self
            .read(move |db| {
                Ok(db
                    .prepare_cached(STATUS)?
                    .query_row((id.to_string(), transfer.map(|id| id.to_string())), |row| {
                        let allowed = controls(&origin, &row.get::<_, String>(10)?);
                        let phase: Phase = text_column(row, 5, closed_word)?;
                        let retry = row.get::<_, bool>(8)?;
                        let progress = SessionTransferProgress {
                            transfer_id: text_column(row, 0, |s| SessionTransferId::new(&s))?,
                            session_id: text_column(row, 1, |s| SessionId::new(&s))?,
                            machine_id: text_column(row, 2, |s| {
                                sidekicks_contracts::machine::id::MachineId::new(s)
                                    .ok_or(std::io::ErrorKind::InvalidData)
                                    .map_err(std::io::Error::from)
                            })?,
                            destination_session_id: text_column(row, 3, |s| SessionId::new(&s))?,
                            mode: text_column(row, 4, closed_word)?,
                            phase,
                            verified_bytes: safe_int_column(row, 6)?,
                            total_bytes: safe_int_column(row, 7)?,
                            can_cancel: allowed
                                && matches!(
                                    phase,
                                    Phase::Waiting
                                        | Phase::Preparing
                                        | Phase::Sending
                                        | Phase::Checking
                                ),
                            can_retry: allowed && retry,
                            reason: optional_text_column(row, 9, FreeFormText::new)?,
                        };
                        let pin = if phase == Phase::Opening || retry {
                            Some(row.get::<_, String>(11)?)
                        } else {
                            None
                        };
                        Ok((progress, pin))
                    })
                    .optional()?)
            })
            .await?;
        let Some((mut progress, pin)) = reading else {
            return Ok(SessionTransferStatus { operation: None });
        };
        if let Some(pin) = pin {
            if transfer.is_none()
                && let Some(reader) = lock(&self.readers).get_mut(&id)
            {
                reader.depends_on_connection = true;
            }
            let endpoint = self
                .hosted
                .remote_grant()
                .await
                .and_then(|grant| Endpoint::of(&grant, &progress.machine_id));
            let opening = progress.phase == Phase::Opening;
            let unavailable = match endpoint {
                Some(peer) if peer.pin == pin => None,
                Some(_) if opening => {
                    Some("Identity changed · Only the original computers can confirm the outcome")
                }
                Some(_) => Some("Computer identity changed · Cancel and review the transfer again"),
                None if opening => Some(
                    "Outcome unconfirmed · Reconnect the original computers using the same account",
                ),
                None => Some("Reconnect the original computers or cancel the transfer"),
            };
            if let Some(reason) = unavailable {
                progress.can_retry = false;
                progress.reason = Some(words(reason));
            }
        }
        Ok(SessionTransferStatus {
            operation: Some(progress),
        })
    }
}

pub(super) fn statement(sql: &'static str, values: Vec<Value>) -> WriteStatement {
    WriteStatement {
        sql: sql.into(),
        bindings: StatementBindings::Positional(values),
        expected_row_count: Some(1),
    }
}

pub(super) fn phase(value: Phase) -> Value {
    let text: &str = value.into();
    text.to_owned().into()
}

pub(super) fn controls(origin: &CallOrigin, device: &str) -> bool {
    origin.local_device().is_some() || origin.device_id().is_some_and(|id| id.as_str() == device)
}
