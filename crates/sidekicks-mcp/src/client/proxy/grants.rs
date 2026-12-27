//! A live connection can finish an existing request after its declaration changes.
//! A new request and a reconnect both need the current grant on that same leg.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rmcp::ErrorData;
use rmcp::service::ServiceError;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::driver::commands::McpConnectionOrigin;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerRoute, McpServerStatusSink, SessionSwitchOffs,
};
use sidekicks_provider::port::tool_server_route::FrontedServer;

use super::{ConfiguredServer, RouteLifetime, closed};
use crate::client::McpClient;
use crate::client::requests::ServerRequests;

impl McpClient {
    /// A picker names the transport and registration that answered the listing.
    /// Reconnecting or signing in again requires a fresh selection.
    pub(in crate::client) async fn read_listed<T, F>(
        &self,
        session: SessionId,
        name: &McpServerName,
        origin: &McpConnectionOrigin,
        permits: impl Fn(&FrontedServer) -> bool,
        read: impl FnOnce(ServerRequests) -> F,
    ) -> Result<T, ServiceError>
    where
        F: Future<Output = Result<T, ServiceError>>,
    {
        let (front, connection) = self
            .fronts(session)
            .into_iter()
            .filter(|front| front.server.provider_name == *name && permits(&front.server))
            .find_map(|front| {
                let connection = front.standing.current()?;
                (connection.scope.connection_id == origin.connection_id)
                    .then_some((front, connection))
            })
            .ok_or(ServiceError::TransportClosed)?;
        let expected = Some(&origin.registration_id);
        let check = || async {
            connection.check_access(expected, None).await?;
            if !matches!(connection.has_current_sign_in().await, Ok(true)) {
                return Err(ServiceError::TransportClosed);
            }
            front
                .check_reply(&connection, expected)
                .map_err(ServiceError::McpError)
        };
        check().await?;
        let result = read(connection.requests.clone()).await?;
        check().await?;
        Ok(result)
    }
}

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

// Only permissions affect the grant. Recovery classification is independent.
fn permissions(
    rows: &[McpToolOverride],
) -> BTreeMap<&str, (Option<bool>, Option<McpApprovalMode>)> {
    rows.iter()
        .filter(|row| row.enabled.is_some() || row.approval_mode.is_some())
        .map(|row| (row.tool_name.as_str(), (row.enabled, row.approval_mode)))
        .collect()
}

impl RouteLifetime {
    /// The same caller and permissions independent of the listing order. Only
    /// the installation-keyed proof over this value may leave the process.
    pub(super) fn task_grant(server: &FrontedServer) -> Option<blake3::Hash> {
        let caller = server.adoption_receipt.or(server.in_process_caller)?;
        let enabled = server
            .enabled_tools
            .as_ref()
            .map(|tools| tools.iter().collect::<BTreeSet<_>>());
        let disabled: BTreeSet<_> = server.disabled_tools.iter().collect();
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(
            &mut hash,
            &(
                caller.as_bytes(),
                enabled,
                disabled,
                server.live_overrides.as_deref().map(permissions),
            ),
        )
        .expect("tool grant fields serialize");
        Some(hash.finalize())
    }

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
        let before = permissions(before);
        let current = permissions(current);
        if let Some(tool) = tool {
            let now = current.get(tool);
            return Ok(
                now.is_none_or(|(enabled, _)| *enabled != Some(false)) && before.get(tool) == now
            );
        }
        Ok(before == current)
    }
}
