//! Reserve an undo's edit before any stop. The final composition may change
//! at the cut, but the original restore identity owns the key until completion.
//! On restart an unsent edit goes back into the draft exactly once.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, Row};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreOutcome, SessionRestoreResend, SessionRestoreTarget,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

use super::store::restores::RestoreIdentity;
use crate::draft_store::returned_messages_statement;
use crate::queue_store::QueueMessageBody;

// Reserve against both queue routes before the cut. The cut can then replace the
// preview with its final composition until the release binds the actual send.
static STAGE_RESEND_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_restore_resends
    (session_id, client_idempotency_key, restore_digest, device_id, resend, target, created_at)
  SELECT @sessionId, @key, @intent, @device, @resend,
         json_extract(@accepted, '$.request.target'), {DATABASE_NOW_SQL}
  WHERE NOT EXISTS (SELECT 1 FROM queue_items
      WHERE session_id = @sessionId AND client_idempotency_key = @key)
    AND NOT EXISTS (SELECT 1 FROM session_local_receipts
      WHERE source_session_id = @sessionId AND message_id = @key)
  ON CONFLICT (session_id, client_idempotency_key) DO UPDATE SET restore_digest = excluded.restore_digest
  WHERE restore_digest = excluded.restore_digest AND returned_at IS NULL"
    )
});

// A returned resend's row stays, so its key's retry reads it returned.
const UNSTAGE_RESEND_SQL: &str = "DELETE FROM session_restore_resends
  WHERE session_id = @sessionId AND client_idempotency_key = @key AND returned_at IS NULL";

// A matching key alone cannot prove the release sent this edit. Its digest
// includes the undo origin, unexpanded edit, target session and exact device.
const SENT: &str = "EXISTS (SELECT 1 FROM queue_items AS sent
      WHERE sent.session_id = kept.session_id
        AND sent.client_idempotency_key = kept.client_idempotency_key
        AND sent.child_handle IS NULL AND sent.device_id = kept.device_id
        AND sent.request_digest = kept.request_digest)";

static MARK_RETURNED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE session_restore_resends AS kept SET returned_at = {DATABASE_NOW_SQL}
  WHERE session_id = @sessionId AND client_idempotency_key = @key
    AND returned_at IS NULL AND NOT {SENT}"
    )
});

static STAGED_RESENDS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT session_id, client_idempotency_key, resend, {SENT}, target, refusal
  FROM session_restore_resends AS kept WHERE returned_at IS NULL"
    )
});

const IS_RETURNED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM session_restore_resends
  WHERE session_id = ?1 AND client_idempotency_key = ?2 AND returned_at IS NOT NULL)";

/// An undo's resend a stop left kept: its session, the undo's key, and the edited message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedResend {
    /// The session undone.
    pub session_id: SessionId,
    /// The undo's key.
    pub undo_key: ClientUuid,
    /// The edited message.
    pub resend: SessionRestoreResend,
    /// The original request can be interrupted even before any cut was written.
    pub target: SessionRestoreTarget,
    /// Whether the release sent it before the stop, its row not yet dropped.
    pub is_sent: bool,
    /// A failed dispatch cannot become a new send after a restart.
    pub refusal: Option<SessionRestoreFailure>,
}

/// Only this request can keep or revisit the edit. A retry never replaces the original.
pub fn stage_resend_statement(
    identity: &RestoreIdentity,
    resend: &SessionRestoreResend,
) -> WriteStatement {
    let resend = serde_json::to_string(resend).expect("an undo's resend writes as JSON");
    WriteStatement {
        sql: Cow::Borrowed(STAGE_RESEND_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", identity.session_id.text().as_str()),
            text_binding("@key", identity.key.as_str()),
            text_binding("@intent", identity.digest.as_str()),
            text_binding(
                "@accepted",
                identity.accepted.as_deref().expect("edits have a request"),
            ),
            text_binding("@device", identity.device.as_str()),
            text_binding("@resend", &resend),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only the same restore's rollback may compose the final message. Preserve
/// an edit already returned to the draft, including its original identity.
pub fn compose_resend_statement(
    session: SessionId,
    key: &ClientUuid,
    resend: &SessionRestoreResend,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_restore_resends
               SET resend = CASE WHEN returned_at IS NULL THEN @resend ELSE resend END
             WHERE session_id = @session AND client_idempotency_key = @key
               AND (request_digest IS NULL OR returned_at IS NOT NULL)
               AND restore_digest = (SELECT request_digest FROM session_restores
                 WHERE session_id = @session AND client_idempotency_key = @key)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            text_binding("@key", key.as_str()),
            text_binding(
                "@resend",
                &serde_json::to_string(resend).expect("an undo edit is JSON"),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// Only the release can bind its reserved key. A previously dispatched or returned
/// edit stays unchanged, so the insert must match the first dispatch or fail.
pub fn bind_resend_statement(
    session: SessionId,
    key: &ClientUuid,
    edit: &SessionRestoreResend,
    device: &DeviceId,
    digest: &Sha256Hex,
) -> WriteStatement {
    // Claim the digest before expanding skills. Admission rechecks the accepted cut
    // and any superseding work in the actual queue insertion transaction.
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_restore_resends AS kept SET request_digest=@digest
             WHERE session_id=@session AND client_idempotency_key=@key
               AND device_id=@device AND resend=@edit AND returned_at IS NULL
               AND (request_digest IS NULL OR request_digest=@digest)
               AND EXISTS (SELECT 1 FROM session_restore_cuts AS cut
                 WHERE cut.session_id=kept.session_id
                   AND cut.client_idempotency_key=kept.client_idempotency_key
                   AND cut.resend=kept.resend)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            text_binding("@key", key.as_str()),
            text_binding(
                "@edit",
                &serde_json::to_string(edit).expect("an undo edit is JSON"),
            ),
            text_binding("@device", device.as_str()),
            text_binding("@digest", digest.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// A failed release must stay refused even when the final event is interrupted.
/// A committed queue row remains authoritative if only its acknowledgement failed.
pub fn refuse_resend_statement(
    session: SessionId,
    key: &ClientUuid,
    failure: &SessionRestoreFailure,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Owned(format!(
            "UPDATE session_restore_resends AS kept SET refusal = @failure
             WHERE session_id = @session AND client_idempotency_key = @key
               AND returned_at IS NULL AND refusal IS NULL AND NOT {SENT}"
        )),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            text_binding("@key", key.as_str()),
            text_binding(
                "@failure",
                &serde_json::to_string(failure).expect("a refusal is JSON"),
            ),
        ]),
        expected_row_count: None,
    }
}

/// A held or returned edit excludes ordinary, child and addressed sends.
pub fn reserved(
    reader: &Connection,
    session: SessionId,
    key: &ClientUuid,
    digest: Option<&Sha256Hex>,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM session_restore_resends
        WHERE session_id=?1 AND client_idempotency_key=?2
          AND (returned_at IS NOT NULL OR request_digest IS NULL OR request_digest IS NOT ?3))",
        )?
        .query_row(
            rusqlite::params![
                session.text().as_str(),
                key.as_str(),
                digest.map(Sha256Hex::as_str)
            ],
            |row| row.get(0),
        )
}

/// The statement that drops what `session_id`'s undo `undo_key` kept; none kept, or one a start
/// returned to the draft, drops nothing.
pub fn unstage_resend_statement(session_id: SessionId, undo_key: &ClientUuid) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UNSTAGE_RESEND_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@key", undo_key.as_str()),
        ]),
        expected_row_count: None,
    }
}

// A pending or completed restore owns its edit. Only a pre-cut interruption
// with no receipt or admission can still return it to the draft here.
const UNCLAIMED: &str = "NOT EXISTS (SELECT 1 FROM session_restores AS pending
                 WHERE pending.session_id = kept.session_id
                   AND pending.client_idempotency_key = kept.client_idempotency_key)
               AND NOT EXISTS (SELECT 1 FROM session_restore_cuts AS cut
                 WHERE cut.session_id = kept.session_id
                   AND cut.client_idempotency_key = kept.client_idempotency_key)";

/// The original reservation. Its message is only read after acquiring the Undo lock.
pub struct ReservedEdit {
    /// The session whose current attempt must settle before we can claim its edit.
    pub session_id: SessionId,
    key: ClientUuid,
    digest: Sha256Hex,
}

/// A live attempt can still release or commit its edit before the lock is acquired.
pub fn read_staged_resends(connection: &Connection) -> rusqlite::Result<Vec<ReservedEdit>> {
    connection
        .prepare_cached(&format!(
            "SELECT session_id, client_idempotency_key, restore_digest
               FROM session_restore_resends AS kept
              WHERE returned_at IS NULL AND NOT {SENT} AND {UNCLAIMED}
              ORDER BY created_at, rowid"
        ))?
        .query_map([], |row| {
            Ok(ReservedEdit {
                session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                key: text_column(row, 1, ClientUuid::new)?,
                digest: text_column(row, 2, |text| {
                    Sha256Hex::new(text).ok_or(rusqlite::Error::InvalidQuery)
                })?,
            })
        })?
        .collect()
}

impl ReservedEdit {
    /// Recheck the exact reservation after the live attempt has released the session.
    pub fn unclaimed(&self, reader: &Connection) -> rusqlite::Result<Option<StagedResend>> {
        reader
            .prepare_cached(&format!(
                "{} AND session_id=?1 AND client_idempotency_key=?2 AND restore_digest=?3
                 AND NOT {SENT} AND {UNCLAIMED}",
                *STAGED_RESENDS_SQL
            ))?
            .query_row(
                [
                    self.session_id.text().as_str(),
                    self.key.as_str(),
                    self.digest.as_str(),
                ],
                staged_row,
            )
            .optional()
    }
}

/// The edit still owned by this undo at completion. Its queue receipt is
/// checked against the bound device and the exact final send.
pub fn read_staged_resend(
    reader: &Connection,
    session_id: SessionId,
    key: &ClientUuid,
) -> rusqlite::Result<Option<StagedResend>> {
    reader
        .prepare_cached(&format!(
            "{} AND session_id=?1 AND client_idempotency_key=?2",
            *STAGED_RESENDS_SQL
        ))?
        .query_row([session_id.text().as_str(), key.as_str()], staged_row)
        .optional()
}

fn staged_row(row: &Row<'_>) -> rusqlite::Result<StagedResend> {
    Ok(StagedResend {
        session_id: text_column(row, 0, |text| SessionId::new(&text))?,
        undo_key: text_column(row, 1, ClientUuid::new)?,
        resend: text_column(row, 2, |text| serde_json::from_str(&text))?,
        is_sent: row.get(3)?,
        target: text_column(row, 4, |text| serde_json::from_str(&text))?,
        refusal: optional_text_column(row, 5, |text| serde_json::from_str(&text))?,
    })
}

/// Whether a start put `session_id`'s undo `undo_key`'s edited message back into the draft, so
/// the undo sends nothing under the key. Fails as SQLite does.
pub fn is_resend_returned(
    connection: &Connection,
    session_id: SessionId,
    undo_key: &ClientUuid,
) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(IS_RETURNED_SQL)?
        .query_row([session_id.text().as_str(), undo_key.as_str()], |row| {
            row.get(0)
        })
}

/// Claim the original digest in the same transaction as a pre-cut draft return.
pub fn interrupted_receipt_statement(
    reserved: &ReservedEdit,
    outcome: &SessionRestoreOutcome,
) -> WriteStatement {
    static INSERT: LazyLock<String> = LazyLock::new(|| {
        format!(
            "INSERT INTO session_restores
               (session_id, client_idempotency_key, request_digest, outcome, created_at)
             SELECT session_id, client_idempotency_key, restore_digest, @outcome, {DATABASE_NOW_SQL}
             FROM session_restore_resends AS kept WHERE session_id=@session
               AND client_idempotency_key=@key AND returned_at IS NULL
               AND restore_digest=@digest AND NOT {SENT} AND {UNCLAIMED}",
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(INSERT.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", reserved.session_id.text().as_str()),
            text_binding("@key", reserved.key.as_str()),
            text_binding("@digest", reserved.digest.as_str()),
            text_binding(
                "@outcome",
                &serde_json::to_string(outcome).expect("an outcome is JSON"),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statements of one write that put `staged`'s edited message back into its session's draft,
/// as a Stop returns a message, and mark it returned; one the release already sent is dropped from
/// the kept resends instead.
pub fn return_staged_resend_statements(
    staged: &StagedResend,
    now: &WireInstant,
) -> Vec<WriteStatement> {
    if staged.is_sent {
        return vec![unstage_resend_statement(
            staged.session_id,
            &staged.undo_key,
        )];
    }
    let returned = WriteStatement {
        sql: Cow::Borrowed(MARK_RETURNED_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", staged.session_id.text().as_str()),
            text_binding("@key", staged.undo_key.as_str()),
        ]),
        expected_row_count: Some(1),
    };
    returned_draft(staged.session_id, std::slice::from_ref(&staged.resend), now)
        .into_iter()
        .chain([returned])
        .collect()
}

/// Merge the cut's original messages or a failed edit with the current draft.
/// The owner appends this statement once with the corresponding receipt.
pub fn returned_draft(
    session_id: SessionId,
    messages: &[SessionRestoreResend],
    now: &WireInstant,
) -> Option<WriteStatement> {
    let bodies = messages
        .iter()
        .map(|resend| QueueMessageBody {
            followup: None,
            bridge_task: None,
            agent_message: None,
            content: resend.content.clone(),
            attachments: resend.attachments.clone(),
            skills: None,
            skill_picks: resend.skills.clone(),
            mentions: resend.mentions.clone(),
            file_mentions: resend.file_mentions.clone(),
            agent_picks: Vec::new(),
            answers_question_id: None,
            picked_labels: None,
            output_speed_for_turn: resend.output_speed_for_turn.clone(),
            workspace_id: None,
        })
        .collect::<Vec<_>>();
    returned_messages_statement(&session_id, &bodies.iter().collect::<Vec<_>>(), now)
}
