//! A live connection can finish an existing request after its declaration changes.
//! A new request and a reconnect both need the current grant on that same leg.

use std::collections::HashMap;

use rmcp::ErrorData;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::mcp_server::status::{
    McpServerRoute, McpServerStatusSink, SessionSwitchOffs,
};

use super::{ConfiguredServer, RouteLifetime, closed};

impl ConfiguredServer {
    /// An unavailable reading blocks reuse without retiring an existing connection.
    /// A changed grant requires the driver to install a new table before reuse.
    pub(crate) async fn matches_revision(&self) -> Result<Option<bool>, String> {
        let Some(original) = self.route.launch_revision else {
            return Ok(Some(true));
        };
        let Some(sink) = &self.server.status else {
            return Ok(None);
        };
        let binding = &self.server.binding;
        let Some(route) = sink.server_route(binding.clone()).await? else {
            return Ok(None);
        };
        Ok(Some(
            route == McpServerRoute::Fronted(original)
                && self
                    .route
                    .permits_tool_settings(sink.as_ref(), &self.server.provider_name, binding, None)
                    .await?,
        ))
    }
}

impl RouteLifetime {
    /// A queued call can lose a grant while waiting for a listing or receipt. Recheck
    /// withdrawals only, never expanding the original conversation's tool filters.
    pub(in crate::client) async fn check(
        &self,
        name: &McpServerName,
        binding: &McpServerBindingRef,
        tool: Option<&str>,
    ) -> Result<(), ErrorData> {
        let registration = self.registration(binding)?;
        let Some(status) = &self.status else {
            return Ok(());
        };
        let sink = status.upgrade().ok_or_else(closed)?;
        if let Some(revision) = self.launch_revision {
            let current = sink
                .server_route(binding.clone())
                .await
                .map_err(|error| ErrorData::internal_error(error, None))?;
            if current != Some(McpServerRoute::Fronted(revision)) {
                return Err(closed());
            }
        }
        if sink
            .read_servers_off_for_runs()
            .await
            .map_err(|error| ErrorData::internal_error(error, None))?
            .contains(binding)
            || match sink.read_switch_offs().await {
                SessionSwitchOffs::Project => false,
                SessionSwitchOffs::Chat(names) => names.contains(name),
                SessionSwitchOffs::Unread => {
                    return Err(ErrorData::internal_error(
                        "The session's tool server settings are unavailable",
                        None,
                    ));
                }
            }
        {
            return Err(ErrorData::invalid_request(
                "This server is switched off",
                None,
            ));
        }
        if !self
            .permits_tool_settings(sink.as_ref(), name, binding, tool)
            .await
            .map_err(|error| ErrorData::internal_error(error, None))?
        {
            return Err(ErrorData::invalid_request(
                "The tool’s permission settings changed. Try again on the updated connection.",
                None,
            ));
        }
        if self.registration(binding)? != registration {
            return Err(closed());
        }
        Ok(())
    }

    // A reconnect or listing checks all permissions. An individual call keeps working
    // through an unrelated edit. Receipt classification is not a transport permission.
    async fn permits_tool_settings(
        &self,
        sink: &dyn McpServerStatusSink,
        name: &McpServerName,
        binding: &McpServerBindingRef,
        tool: Option<&str>,
    ) -> Result<bool, String> {
        let (Some(declaration), Some(before)) = (&self.declaration, &self.overrides) else {
            return Ok(true);
        };
        let settings = sink
            .read_tool_overrides(HashMap::from([(name.clone(), binding.clone())]))
            .await?;
        if settings.lifetimes.get(name) != Some(declaration) {
            return Ok(false);
        }
        let current = settings.overrides.get(name).map_or(&[][..], Vec::as_slice);
        let permissions = |rows: &[McpToolOverride], tool: &str| {
            let row = rows.iter().find(|row| row.tool_name.as_str() == tool);
            (
                row.and_then(|row| row.enabled),
                row.and_then(|row| row.approval_mode),
            )
        };
        if let Some(tool) = tool {
            let now = permissions(current, tool);
            return Ok(now.0 != Some(false) && permissions(before, tool) == now);
        }
        Ok(before.iter().chain(current).all(|row| {
            let tool = row.tool_name.as_str();
            permissions(before, tool) == permissions(current, tool)
        }))
    }
}
