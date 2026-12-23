//! The tool servers a session's process last reported, kept on its binding so a session with no
//! process still lists them. Written only by a driver whose switch of a tool server is the
//! project's, which lists the person's own servers from its process's report.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, named_bindings, text_binding,
};

use super::{RuntimeBindingStore, RuntimeBindingStoreError};
use crate::driver::mcp_server::project_servers::ReportedToolServer;

const KEEP_REPORTED_TOOL_SERVERS_SQL: &str = "
  UPDATE runtime_bindings
     SET reported_tool_servers = @reported_tool_servers,
         updated_at            = @updated_at
   WHERE id = @id";

// Until this process reports, use its predecessor on the same provider.
const SELECT_NEWEST_REPORTED_TOOL_SERVERS_OF_RUNS_SQL: &str = "
  SELECT reported_tool_servers
    FROM runtime_bindings
   WHERE run_id IN (SELECT value FROM json_each(@run_ids))
     AND provider_name = @provider_name AND reported_tool_servers IS NOT NULL
   ORDER BY created_at DESC, id DESC
   LIMIT 1";

impl RuntimeBindingStore {
    /// Keeps `servers`, what the process on binding `binding_id` last reported, on its row;
    /// returns whether the binding had a row. Fails when the write fails.
    pub async fn keep_reported_tool_servers(
        &self,
        binding_id: &RuntimeBindingId,
        servers: &[ReportedToolServer],
    ) -> Result<bool, RuntimeBindingStoreError> {
        let servers_text = serde_json::to_string(servers).expect("every reported server is JSON");
        let results = self
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(KEEP_REPORTED_TOOL_SERVERS_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", binding_id.as_str()),
                    text_binding("@reported_tool_servers", &servers_text),
                    text_binding("@updated_at", WireInstant::now().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        Ok(results.first().is_some_and(|result| result.row_count > 0))
    }
}

/// The tool servers the newest binding of `run_ids` that kept a report last kept, read on
/// `reader`; `None` where none kept one. Fails on a database error, and as a kept report that
/// does not read, with `FromSqlConversionFailure`.
pub fn read_newest_reported_tool_servers_of_runs(
    reader: &Connection,
    run_ids: &[RunId],
    provider: &ProviderId,
) -> rusqlite::Result<Option<Vec<ReportedToolServer>>> {
    if run_ids.is_empty() {
        return Ok(None);
    }
    let listed = [
        json_list_binding("@run_ids", &run_ids),
        text_binding("@provider_name", provider.as_str()),
    ];
    let kept: Option<String> = reader
        .prepare_cached(SELECT_NEWEST_REPORTED_TOOL_SERVERS_OF_RUNS_SQL)?
        .query_row(named_bindings(&listed).as_slice(), |row| row.get(0))
        .optional()?;
    kept.map(|kept| {
        serde_json::from_str(&kept).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
        })
    })
    .transpose()
}
