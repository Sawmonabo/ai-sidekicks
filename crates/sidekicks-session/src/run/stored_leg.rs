//! A session's stored leg, the newest binding of its runs with a conversation to resume, the same
//! for one agent's runs, every binding of its runs, and the tool servers its processes last
//! reported, read by session id with no live record.

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::runtime_binding::store::reported_tool_servers::read_newest_reported_tool_servers_of_runs;
use sidekicks_provider::runtime_binding::store::{
    RuntimeBinding, RuntimeBindingStoreError, read_bindings_of_runs,
    read_newest_binding_on_provider,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

use crate::run::agent::{SessionLead, read_session_lead};
use crate::run::ids::{read_agent_run_ids, read_session_run_ids};

/// The latest complete report by the lead on the requested provider. A provider change
/// must not carry the previous provider's tool servers along. Fails on a read error.
pub async fn read_session_reported_tool_servers(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    provider: ProviderId,
) -> Result<Option<Vec<ReportedToolServer>>, RuntimeBindingStoreError> {
    let bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let Some(lead) = read_session_lead(&snapshot, &session_id, bound)? else {
            return Ok(None);
        };
        Ok(read_newest_reported_tool_servers_of_runs(
            &snapshot,
            &read_agent_run_ids(&snapshot, &session_id, &lead.agent_id, bound)?,
            &provider,
        )?)
    })
    .await
}

/// `agent_id`'s leg in `session_id` on `provider`: the newest binding of its own runs there with a
/// conversation to resume, ordered by creation time then binding id, read through `pool`;
/// `None` for an agent that never ran there. Fails as the pool or SQLite fails, or a stored row
/// does not read.
pub async fn read_agent_leg(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    agent_id: AgentId,
    provider: ProviderId,
) -> Result<Option<RuntimeBinding>, RuntimeBindingStoreError> {
    let bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        Ok(read_agent_runtime_binding(
            &snapshot,
            &session_id,
            &agent_id,
            bound,
            &provider,
            true,
        )?)
    })
    .await
}

/// The lead's last resumable conversation on the provider its driver has open, or its
/// committed provider when cold. Returns None if none exists there. Fails on a storage error.
pub async fn read_lead_leg(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    opened: Option<ProviderId>,
) -> Result<Option<RuntimeBinding>, RuntimeBindingStoreError> {
    Ok(
        read_lead_binding(pool, read_damaged_from_sequence, session_id, opened, true)
            .await?
            .and_then(|(_, binding)| binding),
    )
}

/// Reads the lead and its binding in one snapshot. A live process can be on a destination
/// provider before a switch commits. Cold reads follow the recorded lead. Fails on a read error.
pub async fn read_lead_binding(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    opened: Option<ProviderId>,
    requires_resume: bool,
) -> Result<Option<(SessionLead, Option<RuntimeBinding>)>, RuntimeBindingStoreError> {
    let bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let Some(lead) = read_session_lead(&snapshot, &session_id, bound)? else {
            return Ok(None);
        };
        let binding = read_agent_runtime_binding(
            &snapshot,
            &session_id,
            &lead.agent_id,
            bound,
            opened.as_ref().unwrap_or(&lead.binding.provider_name),
            requires_resume,
        )?;
        Ok(Some((lead, binding)))
    })
    .await
}

/// Selects the newest binding for an agent on one provider within the caller's snapshot.
pub(super) fn read_agent_runtime_binding(
    reader: &Connection,
    session_id: &SessionId,
    agent_id: &AgentId,
    bound: i64,
    provider: &ProviderId,
    requires_resume: bool,
) -> rusqlite::Result<Option<RuntimeBinding>> {
    read_newest_binding_on_provider(
        reader,
        &read_agent_run_ids(reader, session_id, agent_id, bound)?,
        provider,
        requires_resume,
    )
}

/// Every binding of the session's runs, superseded ones included, read on `reader`, inside the
/// caller's snapshot where it holds one. Fails as SQLite fails or a stored row does not read.
pub(crate) fn read_session_bindings(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<RuntimeBinding>> {
    read_bindings_of_runs(reader, &read_session_run_ids(reader, &session_id)?)
}
