//! A restore key first commits with the conversation cut, or with its result if there was
//! no cut. Only that request can resume the remaining work or read the saved draft.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::control::RunRecoveryUndo;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{SessionRestoreOutcome, SessionRestoreRequest};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{StoredJsonFault, optional_text_column};

use crate::queue_store::QueueItemReader;

static RECORD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_restores
           (session_id, client_idempotency_key, request_digest, outcome, created_at)
         VALUES (@sessionId, @key, @digest, @outcome, {DATABASE_NOW_SQL})
         ON CONFLICT (session_id, client_idempotency_key) DO UPDATE SET outcome = excluded.outcome
         WHERE request_digest = excluded.request_digest AND outcome IS NULL
           AND excluded.outcome IS NOT NULL"
    )
});

// Read both rows in one snapshot. A cut without its receipt, or an unfinished receipt
// without its cut, cannot authorize another attempt.
const READ: &str = "SELECT receipt.request_digest, receipt.outcome, pending
  FROM (SELECT EXISTS (SELECT 1 FROM session_restore_cuts
         WHERE session_id = @sessionId AND client_idempotency_key = @key) AS pending)
  LEFT JOIN session_restores AS receipt
    ON receipt.session_id = @sessionId AND receipt.client_idempotency_key = @key";

/// The original request, including the edit before the queue combines it with other messages.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RestoreIdentity {
    /// The session whose undo order owns the key.
    pub session_id: SessionId,
    /// The session-scoped client key, recovery question or applied interruption.
    pub key: ClientUuid,
    digest: Sha256Hex,
    resends: bool,
}

/// Whether the caller can proceed, replay a result or do neither.
pub enum RestoreReceipt {
    /// A fresh request or a matching cut with work left to do.
    Proceed,
    /// The original request finished.
    Finished(Box<SessionRestoreOutcome>),
    /// The key belongs to another request or the record is inconsistent.
    Conflict,
}

impl RestoreIdentity {
    /// Bind the typed request to its caller and distinguish the recovery answer from a
    /// regular restore under the same key. Keep no additional copy of the person's edit.
    pub fn new(
        request: &SessionRestoreRequest,
        device: &DeviceId,
        recovery: Option<&RunRecoveryUndo>,
    ) -> Self {
        Self {
            session_id: request.session_id,
            key: request.client_idempotency_key.clone(),
            digest: digest_canonical_json(&serde_json::json!([request, device, recovery]))
                .expect("a restore request has bounded nesting"),
            resends: request.resend.is_some(),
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
            digest: digest_canonical_json(&serde_json::json!(["interrupt", run, id, device]))
                .expect("an intervention identity has bounded nesting"),
            resends: false,
        }
    }

    /// Check the original grant before returning a draft or allowing the queue to take its hold.
    pub fn read(&self, reader: &Connection) -> rusqlite::Result<RestoreReceipt> {
        reader.prepare_cached(READ)?.query_row(
            named_params! {
                "@sessionId": self.session_id.text().as_str(),
                "@key": self.key.as_str(),
            },
            |row| {
                let pending = row.get::<_, bool>(2)?;
                let Some(digest) = row.get::<_, Option<String>>(0)? else {
                    // Only a committed cut could have sent the edit. A queue item
                    // already using a fresh edit's key belongs to another send.
                    if pending
                        || (self.resends
                            && QueueItemReader::new(reader)
                                .get_by_idempotency_key(&self.session_id, &self.key)?
                                .is_some())
                    {
                        return Ok(RestoreReceipt::Conflict);
                    }
                    return Ok(RestoreReceipt::Proceed);
                };
                if digest != self.digest.as_str() {
                    return Ok(RestoreReceipt::Conflict);
                }
                let outcome = optional_text_column(row, 1, |text| {
                    serde_json::from_str(&text).map_err(StoredJsonFault::from)
                })?;
                Ok(match (outcome, pending) {
                    (Some(result), false) => RestoreReceipt::Finished(result),
                    (None, true) => RestoreReceipt::Proceed,
                    _ => RestoreReceipt::Conflict,
                })
            },
        )
    }

    /// Record a pending cut or finish the original request once. A conflicting write
    /// refuses the whole rollback or completion append.
    pub fn record(&self, outcome: Option<&SessionRestoreOutcome>) -> WriteStatement {
        let outcome = outcome.map(|value| serde_json::to_string(value).expect("a restore is JSON"));
        WriteStatement {
            sql: Cow::Borrowed(RECORD.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.session_id.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", self.digest.as_str()),
                nullable_text_binding("@outcome", outcome.as_deref()),
            ]),
            expected_row_count: Some(1),
        }
    }
}
