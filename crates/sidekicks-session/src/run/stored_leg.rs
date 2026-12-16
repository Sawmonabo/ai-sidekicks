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
    read_newest_binding_on_provider, read_newest_resumable_binding_of_runs,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

use crate::run::agent::{SessionLead, read_session_lead};
use crate::run::ids::{read_agent_run_ids, read_lead_run_ids, read_session_run_ids};

/// The session's leg, its newest binding with a conversation to resume, by when each was recorded
/// and then by id, read through `pool`: the account it runs on and the handle of its conversation,
/// at rest as live; `None` for a session that never ran. Fails as the pool or SQLite fails, or a
/// stored row does not read.
pub async fn read_session_leg(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Option<RuntimeBinding>, RuntimeBindingStoreError> {
    pool.read(ReadLength::Short, move |reader| {
        Ok(read_newest_resumable_binding_of_runs(
            reader,
            &read_lead_run_ids(reader, &session_id)?,
        )?)
    })
    .await
}

/// The tool servers `session_id`'s newest process to report a whole list last reported, kept on
/// its binding, read through `pool`; `None` where none was kept, as for a provider whose sessions
/// keep none. Fails as the pool or SQLite fails, or the kept list does not read.
pub async fn read_session_reported_tool_servers(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Option<Vec<ReportedToolServer>>, RuntimeBindingStoreError> {
    pool.read(ReadLength::Short, move |reader| {
        Ok(read_newest_reported_tool_servers_of_runs(
            reader,
            &read_lead_run_ids(reader, &session_id)?,
        )?)
    })
    .await
}

/// `agent_id`'s leg in `session_id` on `provider`: the newest binding of its own runs there with a
/// conversation to resume, ordered as [`read_session_leg`] orders them, read through `pool`;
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
        Ok(read_newest_binding_on_provider(
            reader,
            &read_agent_run_ids(reader, &session_id, &agent_id, bound)?,
            &provider,
            true,
        )?)
    })
    .await
}

/// The lead's leg in `session_id`: its own newest binding with a conversation to resume on the
/// provider its binding names now, read through `pool`, so a read between a provider move and the
/// next opening never reaches the provider the lead left; `None` for a session whose lead never
/// ran there, or whose log names no lead. Fails as the pool or SQLite fails, or a stored row does
/// not read.
pub async fn read_lead_leg(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
) -> Result<Option<RuntimeBinding>, RuntimeBindingStoreError> {
    let bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    pool.read(ReadLength::Short, move |reader| {
        Ok(read_lead_binding(reader, session_id, bound, None, true)?
            .and_then(|(_lead, binding)| binding))
    })
    .await
}

/// The lead and latest binding on its open provider, or on the provider it will next use.
/// When a resume handle is required, skips new bindings without one. Fails on an unreadable row.
pub fn read_lead_binding(
    reader: &Connection,
    session_id: SessionId,
    read_bound: i64,
    opened: Option<&ProviderId>,
    requires_resume: bool,
) -> rusqlite::Result<Option<(SessionLead, Option<RuntimeBinding>)>> {
    let Some(lead) = read_session_lead(reader, &session_id, read_bound)? else {
        return Ok(None);
    };
    let binding = read_newest_binding_on_provider(
        reader,
        &read_agent_run_ids(reader, &session_id, &lead.agent_id, read_bound)?,
        opened.unwrap_or(&lead.binding.provider_name),
        requires_resume,
    )?;
    Ok(Some((lead, binding)))
}

/// Every binding of the session's runs, superseded ones included, read on `reader`, inside the
/// caller's snapshot where it holds one. Fails as SQLite fails or a stored row does not read.
pub(crate) fn read_session_bindings(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Vec<RuntimeBinding>> {
    read_bindings_of_runs(reader, &read_session_run_ids(reader, &session_id)?)
}
