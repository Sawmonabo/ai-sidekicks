//! Private delivery identities across computers. An arrival is committed with
//! the existing paused queue or reserved before a terminal handoff.

use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::session::peer::send::PeerRoute;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use std::borrow::Cow;

pub mod snapshots;

/// Receipt, pending ids, unsent ids for one session, snapshot and cleanup page.
pub const READS: usize = 5;
/// The private route belongs to the session on this computer.
pub const PURGE: &str = "DELETE FROM session_peer_deliveries WHERE session_id = @sessionId";

/// Immutable apart from progress. The owner fingerprint covers both registrations and account.
#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    /// File descriptors, never the paths at either end.
    pub files: Vec<sidekicks_contracts::session::peer::files::PeerFile>,
    /// Computer at the other end.
    pub machine: MachineId,
    /// Identity fingerprint. No key material or credentials.
    pub pin: String,
    /// Present only on the first prompt, preserved through queue recovery.
    pub opening: Option<sidekicks_contracts::session::peer::start::PeerOpening>,
    /// The original conversation addressing.
    pub route: PeerRoute,
    /// The digest of the tool input or the incoming envelope.
    pub digest: String,
    /// Which end of the channel this daemon owns.
    pub outgoing: bool,
    /// Whether this endpoint lacks an app record.
    pub terminal: bool,
    /// Provider that reported an external session.
    pub terminal_provider: Option<sidekicks_contracts::provider::id::ProviderId>,
    /// Provider-native id within the terminal registration's original home.
    pub terminal_conversation: Option<String>,
    /// An exact provider call id for recovery without an app event.
    pub terminal_call: Option<sidekicks_contracts::provider::tool_call::ToolCallId>,
    /// The original approved mode, never a fresh permission grant.
    pub terminal_level: Option<sidekicks_contracts::session::controls::methods::PermissionLevel>,
    /// A stable id for an answer consumed without a held tool call.
    pub reply_id: QueueItemId,
    /// The scoped id of the session at the other end.
    pub peer: SessionId,
    /// A requested wait owns any answer.
    pub waiting: bool,
}

/// The current receipt and the route it belongs to.
pub struct Delivery {
    /// Session owning purge and intervention. A terminal may have an app alias.
    pub owner: SessionId,
    /// The session at this end.
    pub local: SessionId,
    /// The original authorization and route.
    pub binding: Binding,
    /// Only for a terminal with no local tool event.
    pub terminal_state: Option<SessionMessageState>,
    /// Exact provider turn, never its contents.
    pub terminal_turn: Option<String>,
    /// Whether either end can still advance this route.
    pub finished: bool,
    /// The submission might have reached the peer. Reconcile before acting.
    pub attempted: bool,
}

/// The ids that need to be reconciled, in acceptance order. Fails on a database error.
pub fn pending(reader: &Connection) -> rusqlite::Result<Vec<QueueItemId>> {
    reader
        .prepare_cached(
            "SELECT message_id FROM session_peer_deliveries WHERE finished=0 ORDER BY sequence",
        )?
        .query_map([], |row| text_column(row, 0, |s| QueueItemId::new(&s)))?
        .collect()
}

/// One claimed operation. A remote start has no delivery until the receiving
/// host returns the new session and the caller admits its first message.
pub struct Claim {
    /// Original tool request, including caller identity, before creating a peer session.
    pub start_digest: Option<String>,
    /// The owner's creation result, independent of delivery of the first message.
    pub created: Option<String>,
    /// Absent for a create with no confirmed admission.
    pub delivery: Option<Delivery>,
}

/// Read a delivery only when it has an original binding. Fails on unreadable or invalid data.
pub fn find(reader: &Connection, id: QueueItemId) -> rusqlite::Result<Option<Delivery>> {
    Ok(read_claim(reader, id)?.and_then(|row| row.delivery))
}

/// Distinguish an unanswered start from an unused id in the same read as
/// its receipt. Fails when the original claim cannot be decoded.
pub fn read_claim(reader: &Connection, id: QueueItemId) -> rusqlite::Result<Option<Claim>> {
    reader
        .prepare_cached(
            "SELECT session_id, binding, terminal_state, terminal_turn, attempted, finished,
                start_digest, creation_result
         FROM session_peer_deliveries WHERE message_id=?1",
        )?
        .query_row([id.text().as_str()], |row| {
            let owner = text_column(row, 0, |s| SessionId::new(&s))?;
            let start_digest = row.get(6)?;
            let created = row.get(7)?;
            let Some(binding) =
                sidekicks_store::database::stored_column::optional_text_column(row, 1, |s| {
                    serde_json::from_str::<Binding>(&s)
                })?
            else {
                return Ok(Claim {
                    start_digest,
                    created,
                    delivery: None,
                });
            };
            let local = if binding.outgoing {
                binding.route.source
            } else if binding.terminal {
                binding.route.target.conversation.unwrap_or(owner)
            } else {
                owner
            };
            Ok(Claim {
                start_digest,
                created,
                delivery: Some(Delivery {
                    local,
                    owner,
                    binding,
                    terminal_state: sidekicks_store::database::stored_column::optional_text_column(
                        row,
                        2,
                        |s| serde_json::from_str(&s),
                    )?,
                    terminal_turn: row.get(3)?,
                    attempted: row.get(4)?,
                    finished: row.get(5)?,
                }),
            })
        })
        .optional()
}

/// Reserve the operation before asking another computer to create a session.
/// A lost reply leaves no routable message and cannot authorize another start.
pub fn reserve_start(id: QueueItemId, owner: SessionId, digest: &str) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_peer_deliveries
            (message_id, session_id, start_digest, attempted, finished)
            VALUES (@message,@session,@digest,1,1)",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@message", id.text().as_str()),
            text_binding("@session", owner.text().as_str()),
            text_binding("@digest", digest),
        ]),
        expected_row_count: Some(1),
    }
}

/// Keep the creation proof before selecting files or registering a wait.
pub fn created(id: QueueItemId, owner: SessionId, digest: &str, result: &str) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_peer_deliveries SET creation_result=@result
                WHERE message_id=@message AND session_id=@session AND start_digest=@digest
                  AND binding IS NULL AND creation_result IS NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@message", id.text().as_str()),
            text_binding("@session", owner.text().as_str()),
            text_binding("@digest", digest),
            text_binding("@result", result),
        ]),
        expected_row_count: Some(1),
    }
}

impl Delivery {
    /// A new binding always starts queued. Hosted progress belongs to the event log.
    pub fn new(local: SessionId, binding: Binding) -> Self {
        Self {
            local,
            owner: local,
            terminal_state: binding.terminal.then_some(SessionMessageState::Queued),
            terminal_turn: None,
            finished: false,
            attempted: false,
            binding,
        }
    }

    /// Insert once. A new route cannot replace a previous attempt or receipt.
    /// Fails when the binding or receipt cannot be encoded.
    pub fn reserve(&self) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: Cow::Borrowed(if self.binding.outgoing && self.binding.opening.is_some() {
                "UPDATE session_peer_deliveries SET binding=@binding, terminal_state=@state,
                    start_digest=NULL, attempted=0, finished=0
                 WHERE message_id=@message AND session_id=@session AND binding IS NULL
                   AND start_digest=json_extract(@binding,'$.digest')
                   AND creation_result IS NOT NULL"
            } else {
                "INSERT INTO session_peer_deliveries
                 (message_id, session_id, binding, terminal_state)
                 VALUES (@message,@session,@binding,@state)"
            }),
            bindings: StatementBindings::Named(vec![
                text_binding("@message", self.binding.route.message_id.text().as_str()),
                text_binding("@session", self.owner.text().as_str()),
                text_binding("@binding", &serde_json::to_string(&self.binding)?),
                nullable_text_binding(
                    "@state",
                    self.terminal_state
                        .map(|state| serde_json::to_string(&state))
                        .transpose()?
                        .as_deref(),
                ),
            ]),
            expected_row_count: Some(1),
        })
    }
}

/// Mark the attempt before a handoff. A lost answer is never permission to
/// dispatch another provider message.
pub fn attempt(id: QueueItemId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_peer_deliveries SET attempted=1
             WHERE message_id=@message AND finished=0 AND attempted=0",
        ),
        bindings: StatementBindings::Named(vec![text_binding("@message", id.text().as_str())]),
        expected_row_count: Some(1),
    }
}

/// Retire a route beside its last event. Terminal-only recipients have no
/// hosted event, so retain a state and exact turn reference for receipt lookups.
/// Fails if a terminal state cannot be encoded.
pub fn progress(
    id: &str,
    finished: bool,
    terminal: Option<SessionMessageState>,
    turn: Option<&str>,
) -> Result<WriteStatement, serde_json::Error> {
    Ok(WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_peer_deliveries SET finished=@finished,
            terminal_state=@state,terminal_turn=@turn WHERE message_id=@message AND finished=0",
        ),
        bindings: StatementBindings::Named(vec![
            ("@finished".into(), i64::from(finished).into()),
            nullable_text_binding(
                "@state",
                terminal
                    .map(|state| serde_json::to_string(&state))
                    .transpose()?
                    .as_deref(),
            ),
            nullable_text_binding("@turn", turn),
            text_binding("@message", id),
        ]),
        expected_row_count: Some(1),
    })
}

/// The pending ids belonging to a single session. Fails on unreadable rows.
pub fn pending_from(reader: &Connection, local: SessionId) -> rusqlite::Result<Vec<QueueItemId>> {
    reader
        .prepare_cached(
            "SELECT message_id FROM session_peer_deliveries
             WHERE session_id=?1 AND finished=0 AND attempted=0 ORDER BY sequence",
        )?
        .query_map([local.text().as_str()], |row| {
            text_column(row, 0, |s| QueueItemId::new(&s))
        })?
        .collect()
}

/// Stop before transfer, only while the destination has not acquired custody.
pub fn withdraw(id: QueueItemId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_peer_deliveries SET finished=1
             WHERE message_id=@message AND finished=0 AND attempted=0",
        ),
        bindings: StatementBindings::Named(vec![text_binding("@message", id.text().as_str())]),
        expected_row_count: Some(1),
    }
}
