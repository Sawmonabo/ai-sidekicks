//! Each conversation has its own server names. Once a startup round settles, pair the
//! latest readings with tools on the same task before later events can pass them.

use serde_json::Value;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusEmission, McpServerStatusProducer,
};

use super::{CodexRoutableFrame, report};
use crate::app_server_protocol::MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD;
use crate::mcp::server_name::APPS_SERVER;
use crate::mcp::status_list::{
    ServerScope, ServerStatuses, combine_registrations, list_codex_mcp_server_statuses,
    statuses_by_name,
};
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::tools::normalize_codex_mcp_server_status_notification;

/// Reports only startups for this live conversation. Helpers have no separate status leg.
pub(super) async fn report_mcp_server_startup(
    record: &mut CodexSessionRecord,
    frame: &CodexRoutableFrame,
) {
    if frame.notification.method != MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD
        || frame.thread_id.as_deref() != Some(record.thread_id.as_str())
    {
        return;
    }
    let Some(producer) = record.on_mcp_server_status.clone() else {
        return;
    };
    // Params that are not JSON read as none, which the reader refuses as not an object.
    let notification: Value =
        serde_json::from_str(frame.notification.params.get()).unwrap_or_default();
    let read = normalize_codex_mcp_server_status_notification(&notification);
    let scope = ServerScope::read(&notification);
    if scope == ServerScope::Unknown {
        report(
            record,
            DriverDiagnosticKind::McpServerStatusRejected,
            Some(MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD),
            "The startup's environment identifier is invalid.",
            [],
        );
        return;
    }
    let proxy = record.mcp_proxy().cloned();
    let apps = active_apps(record);
    let startups = &mut record.mcp_server_startups;
    let mut finished = false;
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
        let key = (emission.server_name.clone(), scope.clone());
        startups.listed.remove(&key);
        if emission.reading == McpServerReading::Observed(McpServerStatus::Starting) {
            startups.round.insert(key);
        } else {
            // A reconnect can report just the outcome. Several apps may share
            // this one notice, so reconcile once after processing them all.
            let tracked = startups.round.remove(&key);
            finished |=
                tracked || emission.reading != McpServerReading::Observed(McpServerStatus::Unknown);
        }
        let readings = startups
            .readings
            .entry(emission.server_name.clone())
            .or_default();
        readings.retain(|(held, _)| *held != scope);
        readings.push((scope.clone(), emission));
        if let Some(summary) = readings
            .iter()
            .map(|(_, row)| row.clone())
            .reduce(combine_registrations)
        {
            report_reading(record.daemon_tool_servers.as_ref(), &producer, summary);
        }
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
    if finished && record.mcp_server_startups.round.is_empty() {
        list_mcp_servers(record, &producer).await;
    }
}

/// Refresh the bound thread's tools, preserving status and text from any startup
/// notices for the same registrations. A failed read clears unverified hints.
pub(super) async fn list_mcp_servers(
    record: &mut CodexSessionRecord,
    producer: &McpServerStatusProducer,
) {
    let listed = match record.service.connection() {
        Ok(connection) => {
            list_codex_mcp_server_statuses(&connection, &record.thread_id, &active_apps(record))
                .await
        }
        Err(error) => Err(error),
    };
    let mut listed = listed.unwrap_or_else(|error| {
        tracing::warn!(
            session_id = %record.session_id,
            error = &error as &(dyn std::error::Error + 'static),
            "codex's mcp server list failed; the session's servers keep their startups, no tools"
        );
        ServerStatuses::default()
    });
    if let Some(proxy) = record.mcp_proxy() {
        listed
            .rows
            .retain_mut(|(_, emission)| proxy.restore_status(emission));
        proxy.remember_statuses(&listed);
    }
    let startups = &mut record.mcp_server_startups;
    if listed.complete {
        // Keep each environment's status even if the next update only names
        // a sibling. Never carry tools or permission hints into the next list.
        startups.readings.retain(|name, rows| {
            rows.retain(|(scope, _)| !startups.listed.contains(&(name.clone(), scope.clone())));
            !rows.is_empty()
        });
        startups.listed.clear();
        for (scope, row) in &listed.rows {
            let key = (row.server_name.clone(), scope.clone());
            let rows = startups.readings.entry(key.0.clone()).or_default();
            if !rows.iter().any(|(held, _)| held == scope) {
                rows.insert(
                    0,
                    (
                        scope.clone(),
                        McpServerStatusEmission {
                            server_name: row.server_name.clone(),
                            reading: row.reading,
                            failure_text: row.failure_text.clone(),
                            tools: None,
                        },
                    ),
                );
                startups.listed.insert(key);
            }
        }
    }
    for row in statuses_by_name(listed.rows, &startups.readings).into_values() {
        report_reading(record.daemon_tool_servers.as_ref(), producer, row);
    }
}

// A startup or listing can describe the listener after its server has already failed.
// Keep the current connection's failure until that connection starts again.
fn report_reading(
    servers: Option<&CodexDaemonToolServers>,
    producer: &McpServerStatusProducer,
    mut reading: McpServerStatusEmission,
) {
    if reading.reading != McpServerReading::SwitchedOff
        && let Some(current) = servers
            .and_then(|servers| servers.external.connection(reading.server_name.as_str()))
            .and_then(|connection| connection.upgrade())
            .map(|connection| connection.status())
        && current.reading == McpServerReading::Observed(McpServerStatus::Failed)
    {
        reading.reading = current.reading;
        reading.failure_text = current.failure_text;
    }
    producer.report_status(reading);
}

fn active_apps(record: &CodexSessionRecord) -> Vec<McpServerName> {
    let Some(proxy) = record.mcp_proxy() else {
        return Vec::new();
    };
    sidekicks_std::mutex_lock::lock(&proxy.bindings)
        .values()
        .filter_map(|binding| {
            let McpServerBindingRef::Connector {
                scope_ref,
                server_name,
                ..
            } = binding
            else {
                return None;
            };
            (*scope_ref == record.provider_account_id).then(|| server_name.clone())
        })
        .collect()
}
