//! The apps Codex reports for one browser account. Only installed ids participate in
//! session switches. All calls continue through the provider's own app service.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpProbeReading, McpServerDeclaration, McpServerToolDefaults,
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::{
    McpListedTool, McpServerReading, McpToolOverrides,
};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use tokio::time::Instant;

use super::config::config_version;
use super::config::server_entry::{
    CODEX_TOOL_APPROVAL_MODE, DEFAULT_TOOLS_APPROVAL_MODE_MEMBER, TOOL_APPROVAL_MODE_MEMBER,
    TOOLS_MEMBER,
};
use super::inspection::ObservationSource;
use super::server_name::APPS_SERVER;
use super::session_table::{APPS_KEY, CodexLoadedServers};
use super::status_list::list_codex_mcp_server_status_pages;
use crate::app_server_protocol::{APP_INSTALLED_METHOD, McpServerStatusDetail};
use crate::config_read::read_codex_config;
use crate::plugins::apps::app_catalog;
use crate::service::home::CodexHomeKind;
use crate::service::registry::CodexServiceRegistry;
use crate::session::errors::CodexError;
use crate::thread::settings::CodexThreadSettings;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object, unreadable_reply};

#[derive(Deserialize)]
struct InstalledApps {
    apps: Vec<InstalledApp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstalledApp {
    id: McpServerName,
    runtime_name: Option<String>,
    enabled: bool,
}

/// An account's installed apps and their last observed tools.
#[derive(Default)]
pub(super) struct AppsReading {
    declarations: Vec<McpServerDeclaration>,
    reports: Vec<McpProbeReading>,
}

/// Read only live accounts. A dormant account has no current app report, while its
/// separate policy reading can still authorize the person's configured servers.
pub(super) async fn read_accounts(
    registry: &CodexServiceRegistry,
    request: &McpServersReadRequest,
    reading: &mut ProviderMcpServersReading,
) {
    let refreshed_since = request.is_refresh.then(Instant::now);
    for account in &request.provider_account_ids {
        if reading
            .failed_accounts
            .iter()
            .any(|failed| &failed.provider_account_id == account)
        {
            continue;
        }
        let result = read_live_apps(registry, account, refreshed_since).await;
        let declarations = match result {
            Ok(Some(result)) => {
                reading.probe_readings.extend_from_slice(&result.reports);
                Some(result.declarations.clone())
            }
            Ok(None) => None,
            Err(_) => {
                tracing::warn!("Codex could not read the active account's apps");
                None
            }
        };
        reading.account_servers.push(McpAccountServers {
            provider_account_id: account.clone(),
            declarations,
            root_loads: HashMap::new(),
        });
    }
}

async fn read_live_apps(
    registry: &CodexServiceRegistry,
    account: &ProviderAccountId,
    refreshed_since: Option<Instant>,
) -> Result<Option<Arc<AppsReading>>, CodexError> {
    let (home, _) = registry.resolve_home(account, None).await?;
    if matches!(home.kind, CodexHomeKind::ApiKeyAccount(_)) {
        return Ok(Some(Arc::default()));
    }
    let live = || registry.live_account_service(account);
    let Some(service) = live().await.map_err(CodexError::Driver)? else {
        return Ok(None);
    };
    // A switching service may carry another account with identical configuration.
    // Hold this one through the read and keep its cached response account-specific.
    let connection = service.connection()?;
    let Ok(_lease) = service.hold_payer(account, &connection) else {
        return Ok(None);
    };
    if service.is_coming_back() {
        return Ok(None);
    }
    let config = read_codex_config::<Value>(&connection, None, true).await?;
    let result = registry
        .mcp_observations
        .apps
        .read(
            service.home(),
            ObservationSource::Apps(account, &connection),
            config_version(&config),
            refreshed_since,
            || {
                account_apps(
                    &connection,
                    account,
                    refreshed_since.is_some(),
                    &config.config,
                )
            },
        )
        .await?;
    let registered = live().await.map_err(CodexError::Driver)?;
    if !registered.is_some_and(|current| Arc::ptr_eq(&service, &current))
        || !Arc::ptr_eq(&connection, &service.connection()?)
    {
        return Ok(None);
    }
    Ok(Some(result))
}

async fn installed_apps(
    connection: &CodexAppServerConnection,
    refresh: bool,
) -> Result<InstalledApps, CodexError> {
    let reply = connection
        .request(APP_INSTALLED_METHOD, &json!({"forceRefresh":refresh}))
        .await?;
    read_codex_object(reply.get()).ok_or_else(|| unreadable_reply(APP_INSTALLED_METHOD))
}

async fn account_apps(
    connection: &CodexAppServerConnection,
    account: &ProviderAccountId,
    refresh: bool,
    config: &Value,
) -> Result<AppsReading, CodexError> {
    let installed = installed_apps(connection, refresh).await?;
    let mut result = AppsReading {
        declarations: Vec::new(),
        reports: Vec::new(),
    };
    if installed.apps.is_empty() {
        return Ok(result);
    }
    let ids: HashSet<_> = installed.apps.iter().map(|app| app.id.as_str()).collect();
    let mut catalog: HashMap<_, _> = app_catalog(connection, refresh, &ids)
        .await?
        .into_iter()
        .map(|app| (app.id.clone(), app))
        .collect();
    let mut state = McpServerReading::Observed(McpServerStatus::Unknown);
    let mut tools: HashMap<String, Vec<McpListedTool>> = HashMap::new();
    list_codex_mcp_server_status_pages(
        connection,
        None,
        Some(APPS_SERVER),
        McpServerStatusDetail::ToolsAndAuthOnly,
        |rows| {
            for row in rows
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
            {
                if row.get("name").and_then(Value::as_str) != Some(APPS_SERVER) {
                    continue;
                }
                state = crate::tools::server_reading(row);
                collect_app_tools(row, &mut tools);
            }
        },
    )
    .await?;
    for app in installed.apps {
        let binding = McpServerBindingRef::Connector {
            provider: crate::DESCRIPTOR.provider_id(),
            scope_ref: account.clone(),
            server_name: app.id.clone(),
        };
        let metadata = catalog.remove(app.id.as_str());
        let display_name = metadata
            .as_ref()
            .map(|row| row.name.clone())
            .or(app.runtime_name);
        let description = metadata.and_then(|row| row.description);
        let settings = &config[APPS_KEY][app.id.as_str()];
        result.declarations.push(McpServerDeclaration {
            display_name,
            plugin_label: None,
            description,
            binding: binding.clone(),
            config: McpServerConfigView::Unknown {
                enabled: Some(app.enabled),
            },
            kept_out_by: Vec::new(),
            superseded_in: Vec::new(),
            disabled_in: Vec::new(),
            account_sign_in: None,
            unreported_text: None,
            is_read_only: true,
            sign_in_settings: None,
            is_switch_kept_by_daemon: true,
            tool_defaults: tool_defaults(settings),
            organization_managed: None,
            plugin_verdict: None,
        });
        result.reports.push(McpProbeReading {
            binding,
            managed_account: None,
            reading: if app.enabled {
                state
            } else {
                McpServerReading::SwitchedOff
            },
            failure_text: None,
            tools: tools.remove(app.id.as_str()).unwrap_or_default(),
        });
    }
    Ok(result)
}

/// Keep tools with their connector. The wire carries one server for the entire account.
pub(super) fn collect_app_tools(
    row: &serde_json::Map<String, Value>,
    tools: &mut HashMap<String, Vec<McpListedTool>>,
) {
    for tool in row
        .get("tools")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(serde_json::Map::values)
    {
        if let Some(id) = tool["_meta"]["connector_id"]
            .as_str()
            .or_else(|| tool["_meta"]["connectorId"].as_str())
            && let Some(listed) = crate::tools::listed_tool(tool)
        {
            tools.entry(id.to_owned()).or_default().push(listed);
        }
    }
}

fn tool_defaults(settings: &Value) -> McpServerToolDefaults {
    use sidekicks_contracts::mcp::server::McpToolName;
    let mut defaults = McpServerToolDefaults {
        approval_mode: serde_json::from_value(settings[DEFAULT_TOOLS_APPROVAL_MODE_MEMBER].clone())
            .unwrap_or(CODEX_TOOL_APPROVAL_MODE),
        tool_approval_modes: BTreeMap::new(),
        enabled_tools: (settings["default_tools_enabled"] == false).then(Vec::new),
        disabled_tools: Vec::new(),
    };
    for (name, value) in settings[TOOLS_MEMBER].as_object().into_iter().flatten() {
        let Ok(name) = McpToolName::new(name.clone()) else {
            continue;
        };
        if let Ok(mode) = serde_json::from_value(value[TOOL_APPROVAL_MODE_MEMBER].clone()) {
            defaults.tool_approval_modes.insert(name.clone(), mode);
        }
        match value[ENTRY_SWITCH_MEMBER].as_bool() {
            Some(true) => {
                if let Some(enabled) = &mut defaults.enabled_tools {
                    enabled.push(name);
                }
            }
            Some(false) => defaults.disabled_tools.push(name),
            _ => {}
        }
    }
    defaults
}

impl CodexLoadedServers {
    /// Put each app's own settings in Codex's app table. A saved project switch never
    /// turns on an app Codex itself disabled for the account.
    pub(crate) async fn switch_apps(
        &mut self,
        connection: &CodexAppServerConnection,
        account: &ProviderAccountId,
        settings: &CodexThreadSettings,
        overrides: &McpToolOverrides,
    ) -> Result<(), CodexError> {
        self.admits_apps = Some(false);
        let admitted: HashSet<_> = settings
            .tool_servers
            .iter()
            .filter_map(|server| {
                let McpServerBindingRef::Connector {
                    scope_ref,
                    server_name,
                    ..
                } = &server.binding
                else {
                    return None;
                };
                (scope_ref == account && server.is_enabled).then_some(server_name)
            })
            .collect();
        if admitted.is_empty() {
            return Ok(());
        }
        // Codex enables installed apps by default. Turn off every other app on the actual
        // account, including any installed since the inventory was last read.
        for app in installed_apps(connection, false).await?.apps {
            let entry = self
                .connector_approvals
                .entry(app.id.as_str().to_owned())
                .or_insert_with(|| json!({}));
            let allowed = app.enabled && admitted.contains(&app.id);
            entry[ENTRY_SWITCH_MEMBER] = Value::Bool(allowed);
            if !allowed {
                continue;
            }
            self.admits_apps = Some(true);
            for change in overrides.get(&app.id).into_iter().flatten() {
                let tool = change.tool_name.as_str();
                if let Some(enabled) = change.enabled {
                    entry[TOOLS_MEMBER][tool][ENTRY_SWITCH_MEMBER] = Value::Bool(enabled);
                }
                if let Some(mode) = change.approval_mode {
                    entry[TOOLS_MEMBER][tool][TOOL_APPROVAL_MODE_MEMBER] = json!(mode);
                }
            }
        }
        Ok(())
    }
}
