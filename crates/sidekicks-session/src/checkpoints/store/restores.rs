//! A resend claims its key before any stops. A committed cut or finished result
//! retains the identity so only this request can resume or read the saved draft.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::control::RunRecoveryUndo;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreOutcome, SessionRestoreRequest, SessionRestoreScope,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, text_column,
};

use super::Checkpoint;
use crate::checkpoints::put_back::PreparedFiles;
use crate::checkpoints::restore_cuts::FilesPutBack;
use crate::queue_store::QueueItemReader;

static RECORD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_restores
           (session_id, client_idempotency_key, request_digest, recovery_request, accepted, outcome, created_at)
         VALUES (@sessionId, @key, @digest, @recovery, @accepted, @outcome, {DATABASE_NOW_SQL})
         ON CONFLICT (session_id, client_idempotency_key) DO UPDATE SET
           outcome = excluded.outcome, accepted = NULL, files_plan = NULL,
           files_checkpoint = NULL, files_sequence = NULL, files_result = NULL
         WHERE request_digest = excluded.request_digest AND outcome IS NULL
           AND excluded.outcome IS NOT NULL"
    )
});

// Read the grant and both effects in one snapshot. A missing expected cut or
// plan must never authorize a second cut or a broader set of files.
const READ: &str = "SELECT receipt.request_digest, receipt.outcome, pending, kept.restore_digest, (receipt.files_plan IS NOT NULL AND receipt.outcome IS NULL)
  FROM (SELECT EXISTS (SELECT 1 FROM session_restore_cuts
         WHERE session_id = @sessionId AND client_idempotency_key = @key) AS pending)
  LEFT JOIN session_restores AS receipt
    ON receipt.session_id = @sessionId AND receipt.client_idempotency_key = @key
  LEFT JOIN session_restore_resends AS kept
    ON kept.session_id = @sessionId AND kept.client_idempotency_key = @key";

/// The original request, including the edit before the queue combines it with other messages.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RestoreIdentity {
    /// The session whose undo order owns the key.
    pub session_id: SessionId,
    /// The session-scoped client key, recovery question or applied interruption.
    pub key: ClientUuid,
    /// The proof accepted before the first stop, independently of any later composition.
    pub(crate) digest: Sha256Hex,
    /// The session writer that owns the edit.
    pub(crate) device: DeviceId,
    resends: bool,
    scope: SessionRestoreScope,
    recovery_request: Option<Arc<str>>,
    /// The original grant retained for resuming a committed selection.
    pub(in crate::checkpoints) accepted: Option<Arc<str>>,
}

/// Whether the caller can proceed, replay a result or do neither.
pub enum RestoreReceipt {
    /// A fresh request.
    Proceed,
    /// The service owns the edit, including any pre-cut return to the draft.
    Reserved,
    /// A matching authorization with work left to do.
    Pending,
    /// The original request finished.
    Finished(Box<SessionRestoreOutcome>),
    /// The key belongs to another request or the record is inconsistent.
    Conflict,
}

impl RestoreIdentity {
    /// Bind the typed request to its caller and distinguish the recovery answer from a
    /// regular restore under the same key. Keep the original inputs until completion.
    pub fn new(
        request: &SessionRestoreRequest,
        device: &DeviceId,
        recovery: Option<(RunId, &RunRecoveryUndo)>,
    ) -> Self {
        let mut request = request.clone();
        request.client_idempotency_key = request.client_idempotency_key.receipt_key();
        Self {
            session_id: request.session_id,
            key: request.client_idempotency_key.clone(),
            device: device.clone(),
            digest: digest_canonical_json(&serde_json::json!([request, device, recovery]))
                .expect("a restore request has bounded nesting"),
            resends: request.resend.is_some(),
            scope: request.scope,
            accepted: Some(Arc::from(
                serde_json::to_string(&AcceptedRestore {
                    request: request.clone(),
                    device: device.clone(),
                    recovery: recovery.map(|(run, consent)| (run, consent.clone())),
                })
                .expect("the accepted restore is JSON"),
            )),
            recovery_request: recovery.filter(|_| request.resend.is_none()).map(|_| {
                Arc::from(serde_json::to_string(&request).expect("a restore request is JSON"))
            }),
        }
    }

    /// A person's Stop may take back its original prompt only once. The interruption
    /// already binds its caller's key, requested version and pending choice.
    pub fn for_interrupt(
        session_id: SessionId,
        run: RunId,
        id: InterventionId,
        device: &DeviceId,
    ) -> Self {
        Self {
            session_id,
            key: ClientUuid::new(id.to_string()).expect("an intervention id is a UUID"),
            device: device.clone(),
            digest: digest_canonical_json(&serde_json::json!(["interrupt", run, id, device]))
                .expect("an intervention identity has bounded nesting"),
            resends: false,
            scope: SessionRestoreScope::Conversation,
            recovery_request: None,
            accepted: None,
        }
    }

    /// Recover the parameters derived from a preview that the cut itself removed. This
    /// never authorizes a retry. Check the digest against its run, consent and caller in
    /// the ordinary restore order before returning a result or acting on the files.
    pub fn recovery_request(
        reader: &Connection,
        session_id: SessionId,
        key: &ClientUuid,
    ) -> rusqlite::Result<Option<SessionRestoreRequest>> {
        let request: Option<SessionRestoreRequest> = reader
            .prepare_cached(
                "SELECT recovery_request FROM session_restores
                 WHERE session_id = ? AND client_idempotency_key = ?
                   AND recovery_request IS NOT NULL",
            )?
            .query_row([session_id.text().as_str(), key.as_str()], |row| {
                text_column(row, 0, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })
            })
            .optional()?;
        Ok(request.filter(|request| {
            request.session_id == session_id
                && request.client_idempotency_key.receipt_key() == key.receipt_key()
                && request.scope == SessionRestoreScope::ConversationAndFiles
                && request.resend.is_none()
        }))
    }

    /// Check the original grant before returning a draft or allowing the queue to take its hold.
    pub fn read(&self, reader: &Connection) -> rusqlite::Result<RestoreReceipt> {
        reader.prepare_cached(READ)?.query_row(
            named_params! {
                "@sessionId": self.session_id.text().as_str(),
                "@key": self.key.as_str(),
            },
            |row| {
                let cut = row.get::<_, bool>(2)?;
                let files = row.get::<_, bool>(4)?;
                let pending = cut || files;
                let kept = row.get::<_, Option<String>>(3)?;
                if kept
                    .as_deref()
                    .is_some_and(|digest| digest != self.digest.as_str())
                {
                    return Ok(RestoreReceipt::Conflict);
                }
                let Some(digest) = row.get::<_, Option<String>>(0)? else {
                    // Only a committed cut could have sent the edit. A queue item
                    // already using a fresh edit's key belongs to another send.
                    if pending
                        || (self.resends
                            && (crate::messaging::receipts::addressed(
                                reader,
                                self.session_id,
                                &self.key,
                            )? || QueueItemReader::new(reader)
                                .get_by_idempotency_key(&self.session_id, &self.key)?
                                .is_some()))
                    {
                        return Ok(RestoreReceipt::Conflict);
                    }
                    return Ok(if kept.is_some() {
                        RestoreReceipt::Reserved
                    } else {
                        RestoreReceipt::Proceed
                    });
                };
                if digest != self.digest.as_str() {
                    return Ok(RestoreReceipt::Conflict);
                }
                let outcome = optional_text_column(row, 1, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                Ok(match (outcome, pending) {
                    (Some(result), false) => RestoreReceipt::Finished(result),
                    (None, true)
                        if cut == (self.scope != SessionRestoreScope::Files)
                            && files == (self.scope != SessionRestoreScope::Conversation)
                            && kept.is_some() == self.resends =>
                    {
                        RestoreReceipt::Pending
                    }
                    _ => RestoreReceipt::Conflict,
                })
            },
        )
    }

    /// Record a pending cut or finish the original request once. A conflicting write
    /// refuses the whole rollback or completion append.
    pub fn record(&self, outcome: Option<&SessionRestoreOutcome>) -> WriteStatement {
        // The question resolves with the cut only. A direct failure leaves it open.
        let recovery = if outcome.is_none() {
            self.recovery_request.as_deref()
        } else {
            None
        };
        let accepted = outcome
            .is_none()
            .then_some(self.accepted.as_deref())
            .flatten();
        let outcome = outcome.map(|value| serde_json::to_string(value).expect("a restore is JSON"));
        WriteStatement {
            sql: Cow::Borrowed(RECORD.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", self.digest.as_str()),
                nullable_text_binding("@recovery", recovery),
                nullable_text_binding("@accepted", accepted),
                nullable_text_binding("@outcome", outcome.as_deref()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

/// The original authorization for a restore that did not reach its final receipt.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedRestore {
    /// All the choices the person accepted, including the original edit.
    pub request: SessionRestoreRequest,
    /// The device that owns that edit.
    pub device: DeviceId,
    /// Only a recovery answer has a run and a reviewed preview.
    pub recovery: Option<(RunId, RunRecoveryUndo)>,
}

impl AcceptedRestore {
    /// Recompute the original grant before taking a hold or opening a checkout.
    pub fn identity(&self) -> RestoreIdentity {
        RestoreIdentity::new(
            &self.request,
            &self.device,
            self.recovery.as_ref().map(|(run, consent)| (*run, consent)),
        )
    }
}

/// A prepared plan may be applied only to its original point and before any later turn.
pub struct PendingFiles {
    /// The point accepted after the stops and after-captures.
    pub checkpoint: Checkpoint,
    /// The frozen sources and per-path verification state.
    pub plan: PreparedFiles,
    /// The report for the latest durable path states, if verification completed.
    pub result: Option<FilesPutBack>,
    /// A newer turn or another restore can own these paths now.
    pub superseded: bool,
}

const PENDING: &str = "session_id = @sessionId AND client_idempotency_key = @key
    AND request_digest = @digest AND accepted IS NOT NULL AND outcome IS NULL";

/// A later turn, intervention, destination change or restore withdraws the
/// authorization to publish more paths or resend. Verified results still stand.
pub(crate) static SUPERSEDED: LazyLock<String> = LazyLock::new(|| {
    let events = [
        SessionEventType::AgentTurnStarted,
        SessionEventType::AgentInterventionAccepted,
        SessionEventType::AgentInterventionApplied,
        SessionEventType::AgentRunStopped,
        SessionEventType::AgentProviderBindingChanged,
        SessionEventType::SessionArchived,
        SessionEventType::SessionClosed,
        SessionEventType::SessionBranchChanged,
        SessionEventType::SessionSweptToCheckout,
    ]
    .map(|event| format!("'{}'", event.as_str()))
    .join(",");
    format!(
        "EXISTS (SELECT 1 FROM session_events AS event
                  WHERE event.session_id = pending.session_id
                  AND event.sequence > pending.files_sequence AND event.type IN ({events}))
             OR EXISTS (SELECT 1 FROM session_restores AS later
                WHERE later.session_id = pending.session_id AND later.rowid > pending.rowid)"
    )
});

impl RestoreIdentity {
    fn pending_write(&self, sql: String) -> WriteStatement {
        WriteStatement {
            sql: Cow::Owned(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", self.digest.as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Attach the exact plan to the receipt, in the cut's write or before the first
    /// files-only replacement. A repeated request cannot replace this plan.
    pub fn freeze_files(
        &self,
        checkpoint: &Checkpoint,
        plan: &PreparedFiles,
    ) -> Result<WriteStatement, serde_json::Error> {
        let mut write = self.pending_write(format!("UPDATE session_restores SET
            files_checkpoint = @point, files_plan = @plan,
            files_sequence = (SELECT COALESCE(MAX(sequence), 0) FROM session_events WHERE session_id = @sessionId)
            WHERE {PENDING} AND files_plan IS NULL"));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding("@point", &serde_json::to_string(checkpoint)?));
            bindings.push(text_binding("@plan", &serde_json::to_string(plan)?));
        }
        Ok(write)
    }

    /// Settle an exhausted attempt once. Keep its immutable recovery evidence and
    /// saved images, without authorizing any further automatic replacements.
    pub fn unresolved(&self, outcome: &SessionRestoreOutcome) -> WriteStatement {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores SET outcome = @report WHERE {PENDING} AND files_plan IS NOT NULL"));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding(
                "@report",
                &serde_json::to_string(outcome).expect("a restore is JSON"),
            ));
        }
        write
    }

    /// Keep a prepared replacement or verified result under the original authorization.
    /// A report from before this write cannot certify the new progress, even if
    /// this was the final path and a restart finds no more work to publish.
    pub fn save_files(
        &self,
        plan: &PreparedFiles,
        index: usize,
    ) -> Result<WriteStatement, serde_json::Error> {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores AS pending SET files_result = NULL,
                files_plan = json_replace(files_plan, @path, json(@entry))
              WHERE {PENDING} AND json_type(files_plan, @path) IS NOT NULL
              AND (json_type(@entry, '$.Pending[1]') IS NOT 'object' OR NOT ({}))",
            *SUPERSEDED
        ));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding("@path", &format!("$.batch.paths[{index}]")));
            bindings.push(text_binding("@entry", &plan.path_json(index)?));
        }
        Ok(write)
    }

    /// Save the latest verified aggregate before the queue releases the lead.
    pub fn record_files(&self, files: &FilesPutBack) -> WriteStatement {
        let mut write = self.pending_write(format!(
            "UPDATE session_restores SET files_result = @result WHERE {PENDING} AND files_plan IS NOT NULL"));
        if let StatementBindings::Named(bindings) = &mut write.bindings {
            bindings.push(text_binding(
                "@result",
                &serde_json::to_string(files).expect("a file result is JSON"),
            ));
        }
        write
    }

    /// Read the immutable selection and the latest verified progress. A later turn or
    /// another accepted restore makes the plan unsafe even if the lead is idle again.
    pub fn pending_files(&self, reader: &Connection) -> rusqlite::Result<Option<PendingFiles>> {
        let sql = format!(
            "SELECT files_checkpoint, files_plan, files_result, {}
             FROM session_restores AS pending WHERE {PENDING} AND files_plan IS NOT NULL",
            *SUPERSEDED
        );
        reader
            .prepare_cached(&sql)?
            .query_row(
                named_params! {
                    "@sessionId": self.session_id.text().as_str(),
                    "@key": self.key.as_str(),
                    "@digest": self.digest.as_str(),
                },
                |row| {
                    Ok(PendingFiles {
                        checkpoint: text_column(row, 0, |text| serde_json::from_str(&text))?,
                        plan: text_column(row, 1, |text| serde_json::from_str(&text))?,
                        result: optional_text_column(row, 2, |text| serde_json::from_str(&text))?,
                        superseded: row.get(3)?,
                    })
                },
            )
            .optional()
    }
}

/// Only unfinished accepted restores can resume. Interruptions have no such grant.
/// Invalid or inconsistent keys cannot authorize a new request.
pub fn recoverable_restores(reader: &Connection) -> rusqlite::Result<Vec<AcceptedRestore>> {
    reader
        .prepare_cached(
            "SELECT accepted, session_id, client_idempotency_key, request_digest
           FROM session_restores
          WHERE accepted IS NOT NULL AND outcome IS NULL ORDER BY rowid",
        )?
        .query_map([], |row| {
            let grant: AcceptedRestore = text_column(row, 0, |text| serde_json::from_str(&text))?;
            let identity = grant.identity();
            if identity.session_id.text().as_str() != row.get::<_, String>(1)?
                || identity.key.as_str() != row.get::<_, String>(2)?
                || identity.digest.as_str() != row.get::<_, String>(3)?
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(grant)
        })?
        .filter_map(|grant| match grant {
            Ok(grant) => Some(Ok(grant)),
            Err(
                error @ (rusqlite::Error::InvalidQuery
                | rusqlite::Error::FromSqlConversionFailure(..)),
            ) => {
                tracing::warn!(%error, "an interrupted restore has no verifiable authorization");
                None
            }
            Err(error) => Some(Err(error)),
        })
        .collect()
}
