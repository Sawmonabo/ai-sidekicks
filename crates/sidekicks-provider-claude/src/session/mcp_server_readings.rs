//! A Claude Code process's MCP server readings, reported on the status sink its spawn was bound
//! to. Claude Code pushes no status of its own, so they come from the `system/init` list and from
//! `mcp_status`, asked at a turn's end while a server still starts or reads unknown (servers set
//! up from `--mcp-config` may still be starting as the first turn runs) and on a refresh; never on
//! a timer. The process's end ends its leg once. Each read's whole list of the person's own
//! servers, the driver's in-process servers left out, is what the session lists, and each change
//! of it is kept on the leg's binding for the session to list while no process runs.

use std::collections::HashMap;

use serde_json::json;
use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::mcp_server::project_servers::ReportedToolServer;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusIngestResult,
};
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::tools::normalize_claude_mcp_status_reply;

/// What one process's leg holds: the last reading of each server it reported, by name, the
/// person's own servers of the last read in its order, `None` before the first, and whether the
/// leg has ended. Its lock is never held across an await.
#[derive(Debug, Default)]
pub(crate) struct ClaudeMcpServerReadings {
    last_readings: HashMap<String, McpServerReading>,
    reported_servers: Option<Vec<ReportedToolServer>>,
    is_ended: bool,
}

impl LiveClaudeSession {
    /// Reports one read of the process's servers on its leg, `wire_type` naming the frame or
    /// answer it came from: each emission reaches the status sink, each rejection is recorded, and
    /// the readings replace the last ones. Nothing is reported once the leg has ended, or for a
    /// process whose spawn was bound to no sink.
    pub(crate) fn report_mcp_servers(&self, read: &McpServerStatusIngestResult, wire_type: &str) {
        for rejection in &read.rejections {
            emit_driver_diagnostic(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: Some(self.admitted_provider_account_id()),
                kind: DriverDiagnosticKind::McpServerStatusRejected,
                raw_wire_type: Some(wire_type.to_owned()),
                disposition_reason: rejection.reason.clone(),
                details: [("sessionId".to_owned(), json!(self.session_id))]
                    .into_iter()
                    .collect(),
            });
        }
        let Some(sink) = &self.spawn_bound_legs.on_mcp_server_status else {
            return;
        };
        // Held while the sink takes the readings, so an end between the check and a report never
        // lets a reading through after the leg ended; the sink returns at once.
        let mut readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return;
        }
        readings.last_readings = read
            .emissions
            .iter()
            .map(|emission| (emission.server_name.as_str().to_owned(), emission.reading))
            .collect();
        for emission in &read.emissions {
            sink.report_status(emission.clone());
        }
        let in_process_names = self
            .tool_servers
            .as_ref()
            .map_or_else(Vec::new, |servers| servers.server_names());
        let reported: Vec<ReportedToolServer> = read
            .emissions
            .iter()
            .filter(|emission| {
                !in_process_names
                    .iter()
                    .any(|name| name == emission.server_name.as_str())
            })
            .map(|emission| {
                let status = match emission.reading {
                    McpServerReading::Observed(status) => Some(status),
                    McpServerReading::SwitchedOff => None,
                };
                let is_not_working = matches!(
                    status,
                    Some(McpServerStatus::Failed | McpServerStatus::NeedsAuth)
                );
                ReportedToolServer {
                    server_name: emission.server_name.clone(),
                    status,
                    reason: emission
                        .failure_text
                        .clone()
                        .filter(|_| is_not_working)
                        .and_then(ComposedText::new),
                }
            })
            .collect();
        if readings.reported_servers.as_ref() != Some(&reported) {
            sink.keep_reported_servers(reported.clone());
            readings.reported_servers = Some(reported);
        }
    }

    /// The person's own servers the process's last read listed, in its order; `None` before its
    /// first read, once its leg ended, and for a process whose spawn was bound to no sink.
    pub(crate) fn reported_tool_servers(&self) -> Option<Vec<ReportedToolServer>> {
        let readings = lock(&self.mcp_server_readings);
        if readings.is_ended {
            return None;
        }
        readings.reported_servers.clone()
    }

    /// Waits until each list of the process's servers handed to its sink so far is kept; `false`
    /// where the newest write failed. A process bound to no sink waits for nothing.
    pub(crate) async fn wait_for_kept_servers(&self) -> bool {
        match &self.spawn_bound_legs.on_mcp_server_status {
            Some(sink) => sink.wait_for_kept_servers().await,
            None => true,
        }
    }

    /// Whether a turn's end asks for the servers' status: while the leg is live and any server it
    /// reported last read starting or unknown.
    pub(crate) fn is_any_mcp_server_unsettled(&self) -> bool {
        let readings = lock(&self.mcp_server_readings);
        self.spawn_bound_legs.on_mcp_server_status.is_some()
            && !readings.is_ended
            && readings.last_readings.values().any(|reading| {
                matches!(
                    reading,
                    McpServerReading::Observed(
                        McpServerStatus::Starting | McpServerStatus::Unknown
                    )
                )
            })
    }

    /// Reads the status of each MCP server the process holds with `mcp_status` and reports it on
    /// the process's leg; the refresh of a live leg calls it too. A process whose spawn was bound
    /// to no sink, or whose leg ended, is not asked; a refused or unanswered read is recorded and
    /// changes no reading.
    pub(crate) async fn read_mcp_status(&self) {
        if self.spawn_bound_legs.on_mcp_server_status.is_none()
            || lock(&self.mcp_server_readings).is_ended
        {
            return;
        }
        let answer = match self
            .channel
            .send_control_request(ClaudeControlRequest::McpStatus {})
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    self.session_id,
                    "the MCP server status read",
                    &error,
                );
                return;
            }
        };
        let reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
        if let Some(read) = normalize_claude_mcp_status_reply(&reply) {
            self.report_mcp_servers(&read, "mcp_status");
        }
    }

    /// Ends the process's leg on its status sink, once, as the process ends; a read answered
    /// after it reports nothing.
    pub(crate) fn end_mcp_server_leg(&self) {
        let Some(sink) = &self.spawn_bound_legs.on_mcp_server_status else {
            return;
        };
        let mut readings = lock(&self.mcp_server_readings);
        if std::mem::replace(&mut readings.is_ended, true) {
            return;
        }
        readings.last_readings.clear();
        readings.reported_servers = None;
        sink.end_leg();
    }
}
