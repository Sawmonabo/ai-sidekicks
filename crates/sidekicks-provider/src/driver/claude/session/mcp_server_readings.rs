//! A Claude Code process's MCP server readings, reported on the status sink its spawn was bound
//! to. Claude Code pushes no status of its own, so they come from the `system/init` list and from
//! `mcp_status`, asked at a turn's end while a server still starts or reads unknown (servers set
//! up from `--mcp-config` may still be starting as the first turn runs) and on a refresh; never on
//! a timer. The process's end ends its leg once.

use std::collections::HashMap;

use serde_json::json;
use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_std::mutex_lock::lock;

use crate::driver::claude::DESCRIPTOR;
use crate::driver::claude::session::errors::record_unheard_claude_failure;
use crate::driver::claude::session::state::LiveClaudeSession;
use crate::driver::claude::session::transport::control::ClaudeControlRequest;
use crate::driver::claude::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::driver::claude::tools::normalize_claude_mcp_status_reply;
use crate::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use crate::driver::mcp_server::status::{McpServerReading, McpServerStatusIngestResult};

/// What one process's leg holds: the last reading of each server it reported, by name, and
/// whether the leg has ended. Its lock is never held across an await.
#[derive(Debug, Default)]
pub(crate) struct ClaudeMcpServerReadings {
    last_readings: HashMap<String, McpServerReading>,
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
        sink.end_leg();
    }
}
