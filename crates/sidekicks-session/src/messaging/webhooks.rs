//! Immutable grants for one receiver and one sender. Only digests of credentials and
//! delivery keys are kept. The ordinary paused queue and event log own the work and text.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension as _, Row};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::SessionWebhook;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionWebhookId;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::text_column;

/// The original subscription, its session's grants, a prior key, the receipt and queued count.
pub const SESSION_WEBHOOK_STATEMENT_CAPACITY: usize = 5;

/// The receipt keys belong only to this grant and cascade with it on purge.
pub const DELETE_SESSION_WEBHOOKS_SQL: &str =
    "DELETE FROM session_webhooks WHERE session_id = @sessionId";

/// Bound separately from a sender's outstanding deliveries.
pub const MAX_SUBSCRIPTIONS: usize = 16;
/// An unavailable session cannot give one sender an unbounded queue.
const MAX_PENDING: i64 = 64;

/// The provider and login selected when the person opted in. The conversation reference
/// includes the original provider home and execution place, without keeping its native handle.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookTarget {
    /// Original provider.
    pub provider: ProviderId,
    /// Original payer.
    pub payer: ProviderAccountId,
    /// A replacement sign-in does not inherit a grant.
    pub generation: CredentialGeneration,
    /// Qualified conversation reference.
    pub conversation: SessionId,
}

/// The private authorization record. The secret is never readable here.
pub struct Subscription {
    /// Subscription address, never reused.
    pub id: SessionWebhookId,
    /// Application session.
    pub session: SessionId,
    /// Bearer verifier.
    pub digest: String,
    /// Label supplied by the person.
    pub source: FreeFormText<64>,
    /// Exact names allowed at creation.
    pub events: UniqueList<FreeFormText<64>, 1, 16>,
    /// The original authorized destination.
    pub target: WebhookTarget,
}

impl Subscription {
    /// Only a matching session can revoke this grant.
    pub fn revoke(session: SessionId, id: SessionWebhookId) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "DELETE FROM session_webhooks WHERE session_id = @session AND id = @id",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", session.text().as_str()),
                text_binding("@id", id.text().as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Insert once under the receiver's delivery gate. Fails if encoding fails.
    pub fn insert(&self) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_webhooks
                (id, session_id, token_hash, source, events, target)
                VALUES (@id, @session, @digest, @source, @events, @target)",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.text().as_str()),
                text_binding("@session", self.session.text().as_str()),
                text_binding("@digest", &self.digest),
                text_binding("@source", self.source.as_str()),
                text_binding("@events", &serde_json::to_string(&self.events)?),
                text_binding("@target", &serde_json::to_string(&self.target)?),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// Project no account, native address, delivery key or verifier into the inspector.
    pub fn visible(self, current: Option<&WebhookTarget>) -> SessionWebhook {
        SessionWebhook {
            subscription_id: self.id,
            source: self.source,
            events: self.events,
            available: current == Some(&self.target),
        }
    }

    /// The grant for one route. Fails on an unreadable record.
    pub fn read(reader: &Connection, id: SessionWebhookId) -> rusqlite::Result<Option<Self>> {
        reader
            .prepare_cached(
                "SELECT id, session_id, token_hash, source, events, target
             FROM session_webhooks WHERE id = ?1",
            )?
            .query_row([id.text().as_str()], Self::from_row)
            .optional()
    }

    /// All of one session's grants. Fails if any cannot be read.
    pub fn list(reader: &Connection, session: SessionId) -> rusqlite::Result<Vec<Self>> {
        reader
            .prepare_cached(
                "SELECT id, session_id, token_hash, source, events, target
            FROM session_webhooks WHERE session_id = ?1 ORDER BY rowid",
            )?
            .query_map([session.text().as_str()], Self::from_row)?
            .collect()
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: text_column(row, 0, |s| SessionWebhookId::new(&s))?,
            session: text_column(row, 1, |s| SessionId::new(&s))?,
            digest: row.get(2)?,
            source: text_column(row, 3, FreeFormText::new)?,
            events: text_column(row, 4, |s| serde_json::from_str(&s))?,
            target: text_column(row, 5, |s| serde_json::from_str(&s))?,
        })
    }

    /// Resolve a retry before applying the queue limit. Fails on a database error.
    pub fn prior_payload(
        &self,
        reader: &Connection,
        key_hash: &str,
    ) -> rusqlite::Result<Option<String>> {
        reader
            .prepare_cached(
                "SELECT payload_hash FROM session_webhook_receipts
            WHERE subscription_id = ?1 AND key_hash = ?2",
            )?
            .query_row([self.id.text().as_str(), key_hash], |row| row.get(0))
            .optional()
    }

    /// A receipt has to belong to this grant and the exact original message.
    /// Fails on a database error.
    pub fn accepted(
        &self,
        reader: &Connection,
        message: QueueItemId,
        payload_hash: &str,
    ) -> rusqlite::Result<bool> {
        reader
            .prepare_cached(
                "SELECT 1 FROM session_webhook_receipts
            WHERE subscription_id = ?1 AND message_id = ?2 AND payload_hash = ?3",
            )?
            .exists([
                self.id.text().as_str(),
                message.text().as_str(),
                payload_hash,
            ])
    }

    /// Whether a new delivery would fit. Fails on a database error.
    pub fn full(&self, reader: &Connection) -> rusqlite::Result<bool> {
        reader
            .prepare_cached(
                "SELECT COUNT(*) >= ?3 FROM session_paused_message_queue
            WHERE target_session_id = ?1 AND source_session_id = ?2",
            )?
            .query_row(
                rusqlite::params![
                    self.session.text().as_str(),
                    super::paused_queue::MessageSource::Webhook(self.id).address(),
                    MAX_PENDING
                ],
                |row| row.get(0),
            )
    }

    /// Commit the key in the same write as the original queued event and queue position.
    pub fn receipt(
        &self,
        key_hash: &str,
        payload_hash: &str,
        message: QueueItemId,
    ) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO session_webhook_receipts
                (subscription_id, key_hash, payload_hash, message_id)
                SELECT id, @key, @payload, @message FROM session_webhooks
                WHERE id = @id AND session_id = @session AND token_hash = @digest",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", self.id.text().as_str()),
                text_binding("@session", self.session.text().as_str()),
                text_binding("@digest", &self.digest),
                text_binding("@key", key_hash),
                text_binding("@payload", payload_hash),
                text_binding("@message", message.text().as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }
}
