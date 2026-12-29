//! The independent conversation selected for a command, including account hand-backs
//! that can change the stored payer before their failure reaches the session log.

use std::collections::HashMap;
use std::sync::LazyLock;

use rusqlite::{Connection, named_params};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::runtime_binding::store::{PROVIDER_ACCOUNT_MEMBER, RuntimeBinding};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::readable_event_sql;

use super::queued_run_agent_sql;
use crate::agents::projection::AgentRow;

// Same ordering and resumable selection as read_agent_runtime_binding, for the whole
// tree in one read. Retain only the destination, never the rest of the spawn config.
static DESTINATIONS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH ranked AS (
        SELECT agent.id AS agent_id, b.resume_handle,
               json_extract(b.spawn_config, '$.{PROVIDER_ACCOUNT_MEMBER}') AS payer,
               row_number() OVER (PARTITION BY agent.id ORDER BY b.created_at DESC, b.id DESC) AS rank
          FROM session_events AS e
          JOIN agents AS agent ON agent.session_id = e.session_id AND agent.id = {agent}
          JOIN runtime_bindings AS b ON b.run_id = e.run_id AND b.provider_name = agent.provider_name
         WHERE e.session_id = @session AND e.type = '{queued}'
           AND b.resume_handle IS NOT NULL AND {readable})
     SELECT agent_id, payer, resume_handle FROM ranked WHERE rank = 1",
        agent = queued_run_agent_sql("e"),
        queued = SessionEventType::AgentRunQueued.as_str(),
        readable = readable_event_sql("e"),
    )
});

// The last settlement distinguishes a move away and back. A fresh opening or a
// relaunch on the same conversation need not invalidate a command in the send order.
static SETTLEMENTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(e.payload, '$.agentId') AS agent, MAX(e.sequence) AS sequence
       FROM session_events AS e
      WHERE e.session_id = @session AND e.type IN ('{changed}', '{failed}')
        AND json_extract(e.payload, '$.inheritedFromParent') IS NULL AND {readable}
      GROUP BY agent",
        changed = SessionEventType::AgentProviderBindingChanged.as_str(),
        failed = SessionEventType::AgentProviderBindingChangeFailed.as_str(),
        readable = readable_event_sql("e"),
    )
});

/// Command destinations for one tree snapshot.
#[derive(Default)]
pub(crate) struct CommandBindings {
    destinations: HashMap<AgentId, (String, String)>,
    settlements: HashMap<AgentId, i64>,
}

impl CommandBindings {
    /// Reads all destinations together. Fails on unreadable events or runtime bindings.
    pub(crate) fn read(
        reader: &Connection,
        session: SessionId,
        bound: i64,
    ) -> rusqlite::Result<Self> {
        let session = session.text();
        let params = named_params! { "@session": session.as_str(), "@read_bound": bound };
        let destinations = reader
            .prepare_cached(&DESTINATIONS)?
            .query_map(params, |row| {
                Ok((
                    text_column(row, 0, |id| AgentId::new(&id))?,
                    (row.get(1)?, row.get(2)?),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let settlements = reader
            .prepare_cached(&SETTLEMENTS)?
            .query_map(params, |row| {
                Ok((text_column(row, 0, |id| AgentId::new(&id))?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            destinations,
            settlements,
        })
    }

    /// Only the opaque comparison value leaves the service.
    pub(crate) fn revision(
        &self,
        session: SessionId,
        agent: AgentId,
        provider: &ProviderId,
    ) -> Sha256Hex {
        revision(
            session,
            agent,
            provider,
            self.settlements.get(&agent).copied(),
            self.destinations
                .get(&agent)
                .map(|(payer, handle)| (payer.as_str(), handle.as_str())),
        )
    }
}

/// Compare against the actual resumable leg selected in the caller's transaction.
/// Fails if the latest binding settlement cannot be read.
pub fn command_binding_matches(
    reader: &Connection,
    row: &AgentRow,
    leg: Option<&RuntimeBinding>,
    bound: i64,
    expected: &Sha256Hex,
) -> rusqlite::Result<bool> {
    static LAST: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT MAX(sequence) FROM ({}) WHERE agent = @agent",
            *SETTLEMENTS
        )
    });
    let sequence = reader.prepare_cached(&LAST)?.query_row(
        named_params! {
            "@session": row.session_id.text().as_str(),
            "@read_bound": bound,
            "@agent": row.agent_id.text().as_str(),
        },
        |value| value.get(0),
    )?;
    let destination = leg.and_then(|leg| {
        leg.resume_handle
            .as_deref()
            .map(|handle| (leg.spawn_config.provider_account_id.as_str(), handle))
    });
    Ok(&revision(
        row.session_id,
        row.agent_id,
        &row.binding.provider_name,
        sequence,
        destination,
    ) == expected)
}

fn revision(
    session: SessionId,
    agent: AgentId,
    provider: &ProviderId,
    sequence: Option<i64>,
    destination: Option<(&str, &str)>,
) -> Sha256Hex {
    let identity = serde_json::to_vec(&(session, agent, provider, sequence, destination))
        .expect("a command destination contains only strings and an event position");
    Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(identity)))
        .expect("a SHA-256 digest has 64 hex digits")
}
