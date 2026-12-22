//! Each conversation has its own server names. Once a startup round settles, pair the
//! latest readings with tools on the same task before later events can pass them.

use std::collections::HashSet;

use crate::mcp::server_name::APPS_SERVER;
use serde_json::Value;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::status::{McpServerReading, McpServerStatusProducer};

use super::{CodexRoutableFrame, report};
use crate::app_server_protocol::MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD;
use crate::mcp::status_list::list_codex_mcp_server_statuses;
use crate::session::state::CodexSessionRecord;
use crate::tools::normalize_codex_mcp_server_status_notification;

/// Reports only startups for this live conversation. Helpers have no separate status leg.
pub(super) async fn report_mcp_server_startup(
    record: &mut CodexSessionRecord,
    frame: &CodexRoutableFrame,
) {
    if frame.method != MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD
        || frame.thread_id.as_deref() != Some(record.thread_id.as_str())
    {
        return;
    }
    let Some(producer) = record.on_mcp_server_status.clone() else {
        return;
    };
    // Params that are not JSON read as none, which the reader refuses as not an object.
    let notification: Value = serde_json::from_str(frame.params.get()).unwrap_or_default();
    let read = normalize_codex_mcp_server_status_notification(&notification);
    let proxy = record.mcp_proxy().cloned();
    let apps = active_apps(record);
    let startups = &mut record.mcp_server_startups;
    let mut has_round_settled = false;
    for mut emission in read.emissions.into_iter().flat_map(|emission| {
        if emission.server_name.as_str() == APPS_SERVER {
            apps.iter()
                .map(|name| {
                    let mut app = emission.clone();
                    app.server_name = name.clone();
                    app
                })
                .collect::<Vec<_>>()
        } else {
            vec![emission]
        }
    }) {
        if proxy
            .as_ref()
            .is_some_and(|proxy| !proxy.restore_status(&mut emission))
        {
            continue;
        }
        let name = &emission.server_name;
        if emission.reading == McpServerReading::Observed(McpServerStatus::Starting) {
            startups
                .round
                .get_or_insert_with(HashSet::new)
                .insert(name.clone());
        } else if let Some(round) = &mut startups.round
            && round.remove(name)
        {
            has_round_settled = round.is_empty();
        }
        startups.readings.insert(
            name.clone(),
            (emission.reading, emission.failure_text.clone()),
        );
        producer.report_status(emission);
    }
    for rejection in read.rejections {
        report(
            record,
            DriverDiagnosticKind::McpServerStatusRejected,
            Some(MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD),
            &rejection.reason,
            [],
        );
    }
    if has_round_settled && record.mcp_server_startups.round.take().is_some() {
        list_settled_mcp_servers(record, &producer).await;
    }
}

// Lists the servers of the session's conversation with their tools on its service and hands each
// to `producer` with the status and text its newest startup reported, so the list adds only the
// tools; a list that fails is logged, the leg keeping what its startups reported.
async fn list_settled_mcp_servers(record: &CodexSessionRecord, producer: &McpServerStatusProducer) {
    let listed = match record.service.connection() {
        Ok(connection) => {
            list_codex_mcp_server_statuses(&connection, &record.thread_id, &active_apps(record))
                .await
        }
        Err(error) => Err(error),
    };
    match listed {
        Ok(emissions) => {
            for mut emission in emissions {
                if record
                    .mcp_proxy()
                    .is_some_and(|proxy| !proxy.restore_status(&mut emission))
                {
                    continue;
                }
                if let Some((reading, failure_text)) = record
                    .mcp_server_startups
                    .readings
                    .get(&emission.server_name)
                {
                    emission.reading = *reading;
                    emission.failure_text.clone_from(failure_text);
                }
                if let Some(proxy) = record.mcp_proxy() {
                    proxy.remember_tools(&emission);
                }
                producer.report_status(emission);
            }
        }
        Err(error) => tracing::warn!(
            session_id = %record.session_id,
            error = &error as &(dyn std::error::Error + 'static),
            "codex's mcp server list failed; the session's servers keep their startups, no tools"
        ),
    }
}

fn active_apps(record: &CodexSessionRecord) -> Vec<McpServerName> {
    let Some(proxy) = record.mcp_proxy() else {
        return Vec::new();
    };
    sidekicks_std::mutex_lock::lock(&proxy.bindings)
        .values()
        .filter_map(|binding| match binding {
            McpServerBindingRef::Connector {
                scope_ref,
                server_name,
                ..
            } if *scope_ref == record.provider_account_id => Some(server_name.clone()),
            _ => None,
        })
        .collect()
}
