//! A session's stored leg, the newest binding of its runs with a conversation to resume, the same
//! for one agent's runs, every binding of its runs, and the tool servers its processes last
//! reported, read by session id with no live record.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingSwitchFailureReason,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::runtime_binding::store::reported_tool_servers::read_newest_reported_tool_servers_of_runs;
use sidekicks_provider::runtime_binding::store::{
    PROVIDER_ACCOUNT_MEMBER, RuntimeBinding, RuntimeBindingStoreError, read_bindings_of_runs,
    read_newest_binding_on_provider,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, readable_event_sql, session_read_bound,
};

use crate::run::agent::{SessionLead, read_lead_revision, read_session_lead};
use crate::run::ids::{SELECT_AGENT_RUN_IDS_SQL, read_agent_run_ids, read_session_run_ids};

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

/// A provider left behind by a lead move no longer receives that lead's account switches.
/// On return, keep the actual payer if the most recent attempt to move onto this default
/// failed. A later successful move supersedes the failure. Never change the history home.
/// Fails on unreadable history or a provider with no account.
pub async fn returning_payer(
    pool: &DatabaseReadPool,
    damaged: &DamagedFromSequenceReader,
    session_id: SessionId,
    agent: AgentId,
    leg: &RuntimeBinding,
) -> Result<ProviderAccountId, DriverError> {
    static LAST_MOVE: LazyLock<String> = LazyLock::new(|| {
        let current = serde_json::to_value(AgentBindingChangeSource::CurrentAccount)
            .expect("a closed word serializes");
        let unavailable = serde_json::to_value(AgentBindingSwitchFailureReason::AccountUnavailable)
            .expect("a closed word serializes");
        format!(
            "SELECT json_extract(e.payload, '$.attempted.providerAccountId')
               FROM session_events e
              WHERE e.session_id = @session AND {} AND json_valid(e.payload)
                AND json_extract(e.payload, '$.sessionId') = @session
                AND json_extract(e.payload, '$.inheritedFromParent') IS NULL
                AND json_extract(e.payload, '$.agentId') = @agent
                AND json_extract(e.payload, '$.from.providerName') = @provider
                AND json_extract(e.payload, '$.from.providerAccountId') IS NULL
                AND ((e.type = '{}' AND json_extract(e.payload, '$.source') = '{}')
                  OR (e.type = '{}' AND json_extract(e.payload, '$.reason') = '{}'
                    AND json_extract(e.payload, '$.attempted.providerAccountId') IS NOT NULL
                    AND json_extract(e.payload, '$.attempted.providerName') IS NULL))
              ORDER BY e.sequence DESC LIMIT 1",
            readable_event_sql("e"),
            SessionEventType::AgentProviderBindingChanged.as_str(),
            current.as_str().expect("a closed word serializes as text"),
            SessionEventType::AgentProviderBindingChangeFailed.as_str(),
            unavailable
                .as_str()
                .expect("a closed word serializes as text"),
        )
    });
    let stored = leg.spawn_config.provider_account_id.clone();
    if leg.spawn_config.is_account_pinned {
        return Ok(stored);
    }
    let provider = leg.provider_name.clone();
    let bound = session_read_bound(damaged, &session_id, None);
    let (selection, failed) = pool
        .read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let selection = select_current_account(&snapshot, &provider)?;
            let failed = snapshot
                .prepare_cached(&LAST_MOVE)?
                .query_row(
                    named_params! {
                        "@session": session_id.text().as_str(),
                        "@read_bound": bound,
                        "@agent": agent.text().as_str(),
                        "@provider": provider.as_str(),
                    },
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            Ok::<_, RuntimeBindingStoreError>((selection, failed))
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let current = selection.into_required()?;
    Ok(if failed.as_deref() == Some(current.as_str()) {
        stored
    } else {
        current
    })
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
            .and_then(|snapshot| snapshot.binding),
    )
}

/// A lead and its conversation, read at the same binding revision.
pub struct LeadBinding {
    /// The committed lead.
    pub lead: SessionLead,
    /// The sequence of the event that supplied its binding.
    pub sequence: i64,
    /// The latest conversation on the selected provider.
    pub binding: Option<RuntimeBinding>,
}

impl LeadBinding {
    /// The selected conversation keeps its payer through a pending or failed switch. Before
    /// first use the lead's pin applies, with no pin leaving the provider's default to resolve.
    pub fn payer(&self) -> Option<&ProviderAccountId> {
        self.binding
            .as_ref()
            .map(|leg| &leg.spawn_config.provider_account_id)
            .or(self.lead.binding.provider_account_id.as_ref())
    }
}

/// Reads the lead and its binding in one snapshot. A live process can be on a destination
/// provider before a switch commits. Cold reads follow the recorded lead. Fails on a read error.
pub async fn read_lead_binding(
    pool: &DatabaseReadPool,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
    opened: Option<ProviderId>,
    requires_resume: bool,
) -> Result<Option<LeadBinding>, RuntimeBindingStoreError> {
    let bound = session_read_bound(read_damaged_from_sequence, &session_id, None);
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        Ok(read_lead_binding_on(
            &snapshot,
            &session_id,
            bound,
            opened.as_ref(),
            requires_resume,
        )?)
    })
    .await
}

/// The lead, revision and newest binding in a caller's transaction. Fails on a read error.
pub fn read_lead_binding_on(
    snapshot: &Connection,
    session_id: &SessionId,
    bound: i64,
    opened: Option<&ProviderId>,
    requires_resume: bool,
) -> rusqlite::Result<Option<LeadBinding>> {
    let Some((lead, sequence)) = read_lead_revision(snapshot, session_id, bound)? else {
        return Ok(None);
    };
    let binding = read_agent_runtime_binding(
        snapshot,
        session_id,
        &lead.agent_id,
        bound,
        opened.unwrap_or(&lead.binding.provider_name),
        requires_resume,
    )?;
    Ok(Some(LeadBinding {
        lead,
        sequence,
        binding,
    }))
}

/// Require the same payer while allowing the same conversation to replace its
/// resume handle or recovery metadata during the provider operation.
pub fn runtime_payer_guard(
    session_id: &SessionId,
    lead: &SessionLead,
    bound: i64,
    requires_resume: bool,
    binding: Option<(&RuntimeBindingId, &ProviderAccountId)>,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "WITH latest AS (
                SELECT id, json_extract(spawn_config, '$.{PROVIDER_ACCOUNT_MEMBER}') AS payer
                FROM runtime_bindings WHERE run_id IN ({}) AND provider_name = @provider
                  AND (@resumable = 0 OR resume_handle IS NOT NULL)
                ORDER BY created_at DESC, id DESC LIMIT 1)
                SELECT 1 WHERE (SELECT id FROM latest) IS @binding
                   AND (SELECT payer FROM latest) IS @account",
            *SELECT_AGENT_RUN_IDS_SQL
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@agentId", lead.agent_id.text().as_str()),
            text_binding("@provider", lead.binding.provider_name.as_str()),
            ("@read_bound".into(), bound.into()),
            ("@resumable".into(), i64::from(requires_resume).into()),
            nullable_text_binding("@binding", binding.map(|(id, _)| id.as_str())),
            nullable_text_binding("@account", binding.map(|(_, payer)| payer.as_str())),
        ]),
        expected_row_count: Some(1),
    }
}

/// Which properties of a selected binding must remain unchanged through the write.
#[derive(Clone, Copy)]
pub enum BindingMatch {
    /// Keep the exact revision used to prepare a provider fork.
    Revision,
    /// Keep the account and native handle across harmless metadata updates.
    Destination,
}

/// Require the selected branch, account and native handle to still match.
/// A different branch can have a newer binding on the same provider.
pub fn selected_binding_guard(
    session_id: &SessionId,
    lead: &SessionLead,
    bound: i64,
    selected: &RuntimeBinding,
    expected: BindingMatch,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "WITH latest AS (
                SELECT id, resume_handle, updated_at,
                       json_extract(spawn_config, '$.{PROVIDER_ACCOUNT_MEMBER}') AS payer
                  FROM runtime_bindings
                 WHERE run_id IN ({}) AND provider_name = @provider AND resume_handle IS NOT NULL
                   AND coalesce(conversation_origin, id) = (
                       SELECT coalesce(conversation_origin, id) FROM runtime_bindings
                        WHERE id = @binding)
                 ORDER BY created_at DESC, id DESC LIMIT 1)
             SELECT 1 FROM latest WHERE id = @binding AND payer = @account
               AND resume_handle = @handle AND (@updated IS NULL OR updated_at = @updated)",
            *SELECT_AGENT_RUN_IDS_SQL,
        )
    });
    WriteStatement {
        sql: std::borrow::Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@agentId", lead.agent_id.text().as_str()),
            text_binding("@provider", selected.provider_name.as_str()),
            ("@read_bound".into(), bound.into()),
            text_binding("@binding", selected.id.as_str()),
            text_binding(
                "@account",
                selected.spawn_config.provider_account_id.as_str(),
            ),
            nullable_text_binding("@handle", selected.resume_handle.as_deref()),
            nullable_text_binding(
                "@updated",
                match expected {
                    BindingMatch::Revision => Some(&selected.updated_at),
                    BindingMatch::Destination => None,
                },
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// Selects the newest binding for an agent on one provider within the caller's snapshot.
/// Fails if SQLite cannot read the agent's runs or the selected binding.
pub fn read_agent_runtime_binding(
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
