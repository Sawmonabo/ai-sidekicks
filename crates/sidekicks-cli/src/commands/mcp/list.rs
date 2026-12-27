//! Keep partial inventory results and explain which sources they leave out.

use sidekicks_contracts::mcp::governance::McpServerList;
use sidekicks_contracts::mcp::server::inventory::{
    McpAnsweredInventoryEntry as Answered, McpServerInventoryEntry,
    McpStoreUnavailableInventoryEntry as Unavailable,
};
use sidekicks_contracts::mcp::server::policy::McpProviderPolicyKind;
use sidekicks_contracts::mcp::server::requests::{
    McpConfigFile, McpServerListRequest, McpServerListResponse,
};
use sidekicks_contracts::mcp::server::{McpServerBindingId, McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::place::WslPlace;

use super::CommandClient;
use crate::commands::one_line;

/// List the provider readings. Propagate service and encoding failures.
pub(super) async fn list(client: &CommandClient<'_>, refresh: bool) -> anyhow::Result<String> {
    let result = read(client, refresh).await?;
    client.render(&result, |reply| Ok(inventory(reply)))
}

async fn read(client: &CommandClient<'_>, refresh: bool) -> anyhow::Result<McpServerListResponse> {
    client
        .call::<McpServerList>(&McpServerListRequest {
            refresh: refresh.then_some(true),
        })
        .await
}

fn inventory(reply: &McpServerListResponse) -> String {
    let mut lines = Vec::new();
    for policy in &reply.provider_policies {
        let reason = match policy.policy {
            McpProviderPolicyKind::ManagedMcpFile => "An administrator controls the server list",
            McpProviderPolicyKind::ServiceToolsRefused => "Policy excludes the app's tools",
        };
        lines.push(format!("{} · {reason}", policy.provider));
    }
    lines.extend(reply.servers.iter().map(server));
    for failure in &reply.failed_providers {
        lines.push(format!(
            "{} · Could not read servers · {}",
            failure.provider,
            one_line(failure.cause.as_str())
        ));
    }
    for failure in &reply.failed_roots {
        let root = &failure.root;
        lines.push(format!(
            "{} · Incomplete project settings · {}",
            failure.provider,
            folder(root.path.as_str(), root.place.as_ref())
        ));
    }
    for failure in &reply.failed_accounts {
        lines.push(format!(
            "{} · Could not read servers for account {}",
            failure.provider,
            one_line(failure.provider_account_id.as_str())
        ));
    }
    for failure in &reply.failed_config_files {
        let file = match failure.file {
            McpConfigFile::PersonConfig => "personal settings",
            McpConfigFile::PluginList => "installed plugins",
            McpConfigFile::AdministratorServers => "administrator server settings",
        };
        lines.push(format!("{} · Access denied to {file}", failure.provider));
    }
    if reply.servers.is_empty() {
        lines.push(
            if reply.failed_providers.is_empty()
                && reply.failed_roots.is_empty()
                && reply.failed_accounts.is_empty()
                && reply.failed_config_files.is_empty()
            {
                "No MCP servers".to_owned()
            } else {
                "No MCP servers in the sources that answered".to_owned()
            },
        );
    }
    lines.join("\n")
}

// Both response shapes have six scope arms. Only the store's version
// guarantees a switch reading.
macro_rules! reading {
    ($entry:expr, $($field:ident),+) => {
        match $entry {
            McpServerInventoryEntry::Answered(row) =>
                reading!(@row row, Answered, Some, $($field),+),
            McpServerInventoryEntry::StoreUnavailable(row) =>
                reading!(@row row, Unavailable, std::convert::identity, $($field),+),
        }
    };
    (@row $row:ident, $kind:ident, $switch:path, $($field:ident),+) => {
        match $row {
            $kind::User { $($field,)+ enabled, .. }
            | $kind::Project { $($field,)+ enabled, .. }
            | $kind::Local { $($field,)+ enabled, .. }
            | $kind::Plugin { $($field,)+ enabled, .. }
            | $kind::Connector { $($field,)+ enabled, .. }
            | $kind::Managed { $($field,)+ enabled, .. } =>
                ($switch(*enabled), $($field),+),
        }
    };
}

/// Resolve an opaque list ID to its full address. Propagate the service's read failure.
pub(super) async fn lookup(
    client: &CommandClient<'_>,
    selected: &McpServerBindingId,
) -> anyhow::Result<Option<McpServerBindingRef>> {
    let inventory = read(client, false).await?;
    Ok(inventory.servers.iter().find_map(|entry| {
        let (_, id) = reading!(entry, server_binding_id);
        (id == selected).then(|| address(entry))
    }))
}

fn address(entry: &McpServerInventoryEntry) -> McpServerBindingRef {
    match entry {
        McpServerInventoryEntry::Answered(row) => row.binding(),
        McpServerInventoryEntry::StoreUnavailable(row) => row.binding(),
    }
}

/// Show only the binding and the service's verdicts. Never infer a disabled
/// switch or an empty tool list from an unavailable store.
pub(super) fn server(entry: &McpServerInventoryEntry) -> String {
    let (enabled, status, failure_reason, kept_out_by, disabled_in, superseded_in) = reading!(
        entry,
        status,
        failure_reason,
        kept_out_by,
        disabled_in,
        superseded_in
    );
    let switch = match enabled {
        Some(true) => "on",
        Some(false) => "off",
        None => "switch unknown",
    };
    let mut parts = vec![
        binding(&address(entry)),
        switch.to_owned(),
        status_text(*status).to_owned(),
    ];
    if let Some(reason) = failure_reason {
        parts.push(one_line(reason.as_str()));
    }
    if !kept_out_by.is_empty() {
        parts.push("restricted by policy".to_owned());
    }
    if disabled_in.is_some() {
        parts.push("disabled in some settings".to_owned());
    }
    if superseded_in.is_some() {
        parts.push("overridden in some settings".to_owned());
    }
    if matches!(entry, McpServerInventoryEntry::StoreUnavailable(_)) {
        parts.push("settings store unavailable".to_owned());
    }
    parts.join(" · ")
}

/// Distinguish identically named servers at different scopes, including in prompts.
pub(super) fn binding(address: &McpServerBindingRef) -> String {
    let scope = match address {
        McpServerBindingRef::User { .. } => "user".to_owned(),
        McpServerBindingRef::Managed { .. } => "managed".to_owned(),
        McpServerBindingRef::Plugin { scope_ref, .. } => {
            format!("plugin {}", one_line(scope_ref.as_str()))
        }
        McpServerBindingRef::Connector { scope_ref, .. } => {
            format!("connector {}", one_line(scope_ref.as_str()))
        }
        McpServerBindingRef::Project {
            scope_ref, place, ..
        } => format!("project {}", folder(scope_ref.as_str(), place.as_ref())),
        McpServerBindingRef::Local {
            scope_ref, place, ..
        } => format!("local {}", folder(scope_ref.as_str(), place.as_ref())),
    };
    format!(
        "{} · {} · {scope}",
        address.provider(),
        one_line(address.server_name().as_str())
    )
}

fn folder(path: &str, place: Option<&WslPlace>) -> String {
    let path = one_line(path);
    match place {
        None => path,
        Some(place) => format!("{} · {path}", one_line(place.distro.as_str())),
    }
}

/// The same observed states appear in inventory and live notices.
pub(super) fn status_text(status: McpServerStatus) -> &'static str {
    match status {
        McpServerStatus::Failed => "failed",
        McpServerStatus::NeedsAuth => "needs sign-in",
        McpServerStatus::Unknown => "status unknown",
        McpServerStatus::Starting => "starting",
        McpServerStatus::Connected => "connected",
    }
}
