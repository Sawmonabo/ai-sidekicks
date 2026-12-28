//! Account moves follow a conversation's declared binding. Its last payer can differ from
//! the default while the driver waits for a safe handoff or after a failed login.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_provider::driver::contract::account::{MoveTarget, SessionToMove};
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{StoredJsonFault, text_column};
use sidekicks_store::events::session::ownership::{SESSION_WRITES, local_owner_sql, writable};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};

use super::{
    SessionLead, agent_bindings_cte, lead_binding_guard, queued_run_agent_sql, read_lead_revision,
};
use crate::run::stored_leg::{LeadBinding, read_agent_runtime_binding};
use crate::run::transitions::RUN_TERMINAL_STATES_SQL;

// An outgoing move can still be handed back until its activation receipt arrives.
// It must be discoverable during that window, but remains frozen against every write.
// A later arrival starts a new ownership period and invalidates the deferred choice.
static LOCAL_SESSIONS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT sessions.id,
                (SELECT COALESCE(MAX(revision), 0) FROM session_transfers
                 WHERE destination_session_id = sessions.id AND incoming = 1
                   AND mode = 'move' AND phase = 'complete')
         FROM sessions WHERE state IN ('{}', '{}')
           AND (?1 IS NULL OR sessions.id = ?1)
           AND ({} OR EXISTS (
             SELECT 1 FROM session_owners o JOIN session_transfers t ON t.id = o.transfer_id
             WHERE o.session_id = sessions.id AND t.session_id = sessions.id
               AND t.revision = o.revision AND t.machine_id = o.machine_id
               AND t.incoming = 0 AND t.mode = 'move' AND t.phase = 'opening'
           )) ORDER BY sessions.id",
        <&'static str>::from(SessionState::Active),
        <&'static str>::from(SessionState::Archived),
        local_owner_sql("sessions.id"),
    )
});

// Native helpers share their parent's agent id. An open bridge keeps its process between turns.
// People can resume their own independent agents after completion or a limit stop.
// A finished workflow or a closed bridge alone does not keep an agent available.
static ACTIVE_AGENTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} AS agent FROM runs AS r
         JOIN session_events AS queued ON queued.session_id = r.session_id
          AND queued.run_id = r.run_id AND queued.type = '{}'
         WHERE r.session_id = @session_id AND r.parent_run_id IS NOT NULL
           AND (r.state NOT IN ({}) OR r.state = '{}' OR (
             json_type(queued.payload, '$.resolvedAgent') = 'object'
             AND json_extract(queued.payload, '$.workflow') IS NULL
             AND EXISTS (SELECT 1 FROM queue_items q
                         WHERE q.session_id = r.session_id AND q.target_run_id = r.run_id
                           AND q.device_id IS NOT NULL)
             AND NOT EXISTS (SELECT 1 FROM agent_bridge_handles b
                             WHERE b.session_id = r.session_id AND b.bridged_agent_id =
                               json_extract(queued.payload, '$.resolvedAgent.agentId'))
           )) AND {}
         UNION SELECT bridged_agent_id FROM agent_bridge_handles
          WHERE session_id = @session_id AND closed_at IS NULL",
        queued_run_agent_sql("queued"),
        SessionEventType::AgentRunQueued.as_str(),
        *RUN_TERMINAL_STATES_SQL,
        <&'static str>::from(RunState::Interrupted),
        readable_event_sql("queued"),
    )
});

static INDEPENDENT_BINDING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH agent AS (
           SELECT born.sequence, @agent_id AS agent_id,
                  json_extract(born.payload, '$.resolvedAgent.binding') AS binding
           FROM session_events AS born
           WHERE born.session_id = @session_id AND born.type = '{}'
             AND json_extract(born.payload, '$.resolvedAgent.agentId') = @agent_id
             AND {} ORDER BY born.sequence LIMIT 1
         ), {}
         SELECT binding, sequence FROM bindings ORDER BY sequence DESC LIMIT 1",
        SessionEventType::AgentRunQueued.as_str(),
        readable_event_sql("born"),
        agent_bindings_cte("agent"),
    )
});

/// A shared hold against a transfer capturing the session during a switch.
pub type MoveOwnership = Arc<KeyReadHold<'static, SessionId>>;

/// One queue eligible for an account switch, with the selection and actual payer read together.
pub struct Follower {
    /// The most recent move here, or zero for a session created here.
    pub arrival: i64,
    /// A missing hold defers this conversation until transfer or hand-over settlement.
    pub ownership: Option<MoveOwnership>,
    /// The conversation that will receive the switch.
    pub conversation: SessionToMove,
    /// The current agent and model.
    pub agent: SessionLead,
    /// The last payer reported by the driver.
    pub account: ProviderAccountId,
}

/// A conversation whose stored identity or binding could not be read.
#[derive(Debug, thiserror::Error)]
#[error("a conversation of session {session_id} could not be read")]
pub struct UnreadableFollower {
    /// The affected session.
    pub session_id: SessionId,
    /// Why the read failed.
    #[source]
    pub source: rusqlite::Error,
}

/// Lists following leads and independent conversations on this provider. Unreadable entries
/// are returned individually. Fails when SQLite cannot list the local sessions.
pub fn read_followers(
    reader: &Connection,
    provider: &ProviderId,
    damaged: &DamagedFromSequenceReader,
    thawed: Option<(SessionId, MoveOwnership)>,
    hand_overs: &HashMap<SessionId, SessionLead>,
) -> rusqlite::Result<Vec<Result<Follower, UnreadableFollower>>> {
    let session_ids = reader
        .prepare_cached(&LOCAL_SESSIONS)?
        .query_map(
            [thawed.as_ref().map(|(session, _)| session.to_string())],
            |row| {
                Ok((
                    text_column(row, 0, |text| SessionId::new(&text))?,
                    row.get::<_, i64>(1)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut followers = Vec::new();
    for (session_id, arrival) in session_ids {
        let ownership = match &thawed {
            Some((_, hold)) => Some(Arc::clone(hold)),
            None => SESSION_WRITES.try_read(session_id).map(Arc::new),
        };
        let snapshot = reader.unchecked_transaction()?;
        let ownership = if writable(&snapshot, session_id)? {
            ownership
        } else {
            None
        };
        let bound = session_read_bound(damaged, &session_id, None);
        let unreadable = |source| UnreadableFollower { session_id, source };
        let mut collect = |target: rusqlite::Result<MoveTarget>| match target.and_then(|target| {
            read_follower(
                &snapshot,
                target,
                provider,
                bound,
                ownership.as_ref(),
                arrival,
                hand_overs.get(&session_id),
            )
        }) {
            Ok(Some(follower)) => followers.push(Ok(follower)),
            Ok(None) => {}
            Err(source) => followers.push(Err(unreadable(source))),
        };
        collect(Ok(MoveTarget::from(session_id)));
        let mut statement = snapshot.prepare_cached(&ACTIVE_AGENTS)?;
        let agents = statement.query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@read_bound": bound,
            },
            |row| text_column(row, 0, |text| AgentId::new(&text)),
        )?;
        for agent in agents {
            collect(agent.map(|id| MoveTarget {
                session_id,
                independent_agent: Some(id),
            }));
        }
    }
    Ok(followers)
}

fn read_follower(
    snapshot: &Connection,
    target: MoveTarget,
    provider: &ProviderId,
    bound: i64,
    ownership: Option<&MoveOwnership>,
    arrival: i64,
    hand_over: Option<&SessionLead>,
) -> rusqlite::Result<Option<Follower>> {
    let Some((agent, _)) = read_target_revision(snapshot, target, bound)? else {
        return Ok(None);
    };
    // An opened destination is invisible to the committed lead until the brief
    // succeeds. Defer only that destination. Settlement must reread the actual lead
    // and ownership before moving anything, including on failure or cancellation.
    let (agent, ownership) = if agent.binding.provider_name == *provider {
        (agent, ownership)
    } else if let Some(destination) = hand_over
        && target.independent_agent.is_none()
        && destination.agent_id == agent.agent_id
        && destination.binding.provider_name == *provider
    {
        (destination.clone(), None)
    } else {
        return Ok(None);
    };
    if agent.binding.provider_account_id.is_some() {
        return Ok(None);
    }
    let Some(binding) = read_agent_runtime_binding(
        snapshot,
        &target.session_id,
        &agent.agent_id,
        bound,
        provider,
        true,
    )?
    .filter(|binding| !binding.spawn_config.is_account_pinned) else {
        return Ok(None);
    };
    Ok(Some(Follower {
        arrival,
        ownership: ownership.cloned(),
        conversation: SessionToMove {
            target,
            binding_id: binding.id,
            run_id: binding.run_id,
        },
        agent,
        account: binding.spawn_config.provider_account_id,
    }))
}

/// Reads the binding and its revision for a driver's move, even if the run has since ended.
/// Fails on a storage error.
pub fn read_move_binding(
    snapshot: &Connection,
    target: MoveTarget,
    bound: i64,
) -> rusqlite::Result<Option<LeadBinding>> {
    let Some((lead, sequence)) = read_target_revision(snapshot, target, bound)? else {
        return Ok(None);
    };
    let binding = read_agent_runtime_binding(
        snapshot,
        &target.session_id,
        &lead.agent_id,
        bound,
        &lead.binding.provider_name,
        false,
    )?;
    Ok(Some(LeadBinding {
        lead,
        sequence,
        binding,
    }))
}

fn read_target_revision(
    snapshot: &Connection,
    target: MoveTarget,
    bound: i64,
) -> rusqlite::Result<Option<(SessionLead, i64)>> {
    let Some(agent_id) = target.independent_agent else {
        return read_lead_revision(snapshot, &target.session_id, bound);
    };
    snapshot
        .prepare_cached(&INDEPENDENT_BINDING)?
        .query_row(
            named_params! {
                "@session_id": target.session_id.text().as_str(),
                "@agent_id": agent_id.text().as_str(),
                "@read_bound": bound,
            },
            |row| {
                Ok((
                    SessionLead {
                        agent_id,
                        binding: text_column(row, 0, |text| {
                            serde_json::from_str(&text).map_err(StoredJsonFault::from)
                        })?,
                    },
                    row.get(1)?,
                ))
            },
        )
        .optional()
}

/// Protect the target's latest model and pin through the landing append.
pub fn move_binding_guard(target: MoveTarget, sequence: i64, bound: i64) -> WriteStatement {
    let Some(agent_id) = target.independent_agent else {
        return lead_binding_guard(&target.session_id, sequence, bound);
    };
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM ({}) WHERE sequence = @sequence",
            *INDEPENDENT_BINDING
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", target.session_id.text().as_str()),
            text_binding("@agent_id", agent_id.text().as_str()),
            ("@read_bound".into(), bound.into()),
            ("@sequence".into(), sequence.into()),
        ]),
        expected_row_count: Some(1),
    }
}
