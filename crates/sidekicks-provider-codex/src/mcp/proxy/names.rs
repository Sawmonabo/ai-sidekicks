//! Server names for one conversation's tool table.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::not_a_session_server;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_std::mutex_lock::lock;

use super::CodexProxy;
use crate::mcp::session_table::{CodexLoadedServers, is_kept_by_codex};
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::thread::settings::tool_servers::changed_route;
use crate::transport::connection::CodexAppServerConnection;

impl CodexProxy {
    /// Use a bound server's exact connection and hold its confirmed payer through every page.
    /// Native servers without a route have no payer registered here.
    pub(in crate::mcp) fn resource_name(
        &self,
        declared: &McpServerName,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Result<(String, Option<CodexTurnLease>), DriverError> {
        let lease = if let Some(source) = self.source.get() {
            if &source.account != account || !std::ptr::eq(source.connection.as_ptr(), connection) {
                return Err(changed_route().into());
            }
            let service = source.service.upgrade().ok_or_else(changed_route)?;
            Some(service.hold_payer(account, connection)?)
        } else {
            None
        };
        self.check_resource(declared)?;
        Ok((wire_name(&lock(&self.names), declared), lease))
    }

    /// A withdrawn grant or a redial during a read invalidates the original server name.
    pub(in crate::mcp) fn check_resource(
        &self,
        declared: &McpServerName,
    ) -> Result<(), DriverError> {
        if self.is_retired() {
            return Err(DriverError::from(not_a_session_server(declared)));
        }
        if self.source.get().is_some() && !self.is_live() {
            return Err(changed_route().into());
        }
        Ok(())
    }
}

/// Resource and hook calls must use the same alias when the original name is occupied.
pub(super) fn wire_name(
    names: &HashMap<String, McpServerName>,
    declared: &McpServerName,
) -> String {
    names
        .iter()
        .find_map(|(name, original)| (original == declared).then(|| name.clone()))
        .unwrap_or_else(|| declared.as_str().to_owned())
}

/// Codex leaves an existing mcp__ prefix in place when it qualifies a tool. Prefer that
/// spelling to preserve the names in commands and hooks even for a loaded stdio server.
pub(super) fn alias_for(
    name: &str,
    loaded: &CodexLoadedServers,
    servers: &Map<String, Value>,
    reserved: &HashMap<String, McpServerName>,
) -> String {
    let unused = |name: &str| {
        !loaded.owns_name(name) && !servers.contains_key(name) && !reserved.contains_key(name)
    };
    let preferred = name
        .strip_prefix(TOOL_SERVER_TOOL_PREFIX)
        .filter(|remaining| !remaining.is_empty())
        .map_or_else(|| format!("{TOOL_SERVER_TOOL_PREFIX}{name}"), str::to_owned);
    if !is_kept_by_codex(&preferred)
        && !DAEMON_TOOL_SERVER_NAMES.contains(&preferred.as_str())
        && unused(&preferred)
        && McpServerName::new(preferred.clone()).is_ok()
    {
        return preferred;
    }
    let hash = blake3::hash(name.as_bytes()).to_hex();
    for suffix in 0u64.. {
        let candidate = format!("{TOOL_SERVER_TOOL_PREFIX}server_{}_{suffix}", &hash[..16]);
        if unused(&candidate) {
            return candidate;
        }
    }
    unreachable!("a finite server set leaves an unused name")
}
