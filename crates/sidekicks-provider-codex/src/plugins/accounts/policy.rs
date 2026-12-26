//! Only declared activation, marketplace and tool policy fields travel between
//! homes. A plugin's transport, account links and login never follow it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_provider::driver::plugin::transferable_plugin_source;

use super::{CodexError, invalid_plugin_input};

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct Selection {
    plugins: Option<BTreeMap<String, Plugin>>,
    marketplaces: Option<BTreeMap<String, Marketplace>>,
    hooks: Option<Hooks>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct Plugin {
    enabled: Option<bool>,
    remote_plugin_id: Option<String>,
    release_id: Option<String>,
    auto_provision: Option<bool>,
    mcp_servers: Option<BTreeMap<String, Server>>,
    apps: Option<BTreeMap<String, App>>,
}

// In particular, never drop a server's unsupported auth policy and then enable
// that same server without it.
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Server {
    enabled: Option<bool>,
    #[serde(skip_serializing)]
    ema_auth: Option<serde::de::IgnoredAny>,
    default_tools_approval_mode: Option<String>,
    enabled_tools: Option<Vec<String>>,
    disabled_tools: Option<Vec<String>>,
    tools: Option<BTreeMap<String, ServerTool>>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct ServerTool {
    approval_mode: Option<String>,
    output_token_limit: Option<usize>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct App {
    enabled: Option<bool>,
    omit_tools_from: Option<Vec<String>>,
    approvals_reviewer: Option<String>,
    destructive_enabled: Option<bool>,
    open_world_enabled: Option<bool>,
    default_tools_approval_mode: Option<String>,
    default_tools_enabled: Option<bool>,
    tools: Option<BTreeMap<String, AppTool>>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct AppTool {
    enabled: Option<bool>,
    approval_mode: Option<String>,
    approvals_reviewer: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct Marketplace {
    auto_update: Option<bool>,
    source_type: Option<String>,
    source: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    sparse_paths: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct Hooks {
    state: BTreeMap<String, Hook>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
struct Hook {
    enabled: Option<bool>,
    trusted_hash: Option<String>,
    trusted_content_hash: Option<String>,
}

/// Refuse an unsafe selection as a unit. Treating missing markets as removals
/// would also drop the corresponding plugin choices and approvals.
pub(super) fn select(settings: Value) -> Result<Value, CodexError> {
    let mut selected: Selection =
        serde_json::from_value(settings).map_err(|_| invalid_plugin_input())?;
    // Codex disables exactly the server with a retired EMA overlay. Dropping
    // the credentials without the disable would give it a different login.
    if let Some(plugins) = &mut selected.plugins {
        for plugin in plugins.values_mut() {
            if let Some(servers) = &mut plugin.mcp_servers {
                for server in servers.values_mut() {
                    if server.ema_auth.is_some() {
                        server.enabled = Some(false);
                    }
                }
            }
        }
    }
    if let Some(markets) = &selected.marketplaces
        && markets
            .values()
            .filter_map(|row| row.source.as_deref())
            .any(|address| !transferable_plugin_source(address))
    {
        return Err(invalid_plugin_input());
    }
    serde_json::to_value(selected).map_err(|_| invalid_plugin_input())
}

/// Top-level app policy overrides plugin defaults, even with plugins disabled.
/// Leave account-specific link IDs and grants on the disk that owns them.
pub(super) fn apps(entry: &toml::Value) -> Option<Value> {
    let apps: BTreeMap<String, App> = entry.clone().try_into().ok()?;
    serde_json::to_value(apps).ok()
}

/// A connector with an entry of its own no longer inherits an implicit disable.
pub(super) fn retain_app_links(before: &Value, after: &mut Value) {
    let Some(apps) = before.as_object() else {
        return;
    };
    let disabled = after["_default"]["enabled"] == false;
    for (id, policy) in apps {
        if let Some(links) = policy.get("links") {
            if disabled && after[id].is_null() {
                after[id]["enabled"] = Value::Bool(false);
            }
            after[id]["links"] = links.clone();
        }
    }
}

/// A local checkout records its own revision. App links identify the account
/// that authorized the connector, even when a shared tool policy changes.
pub(super) fn retain_account_state(before: &Value, after: &mut Value) {
    if let Some(markets) = after.get_mut("marketplaces").and_then(Value::as_object_mut) {
        for (id, entry) in markets {
            let prior = &before["marketplaces"][id];
            if entry["source"] == prior["source"] && entry["source_type"] == prior["source_type"] {
                for key in ["last_revision", "last_updated"] {
                    if let Some(local) = prior.get(key) {
                        entry[key] = local.clone();
                    }
                }
            }
        }
    }
    if let Some(hooks) = after
        .pointer_mut("/hooks/state")
        .and_then(Value::as_object_mut)
    {
        for (id, hook) in hooks {
            if !super::shared_hook(id) || !hook["trusted_content_hash"].is_null() {
                continue;
            }
            // A legacy declaration alone causes Codex to trust whatever bundle
            // runs first in this home. Only an existing matching local content
            // pin can make that declaration safe to retain here.
            if let Some(fields) = hook.as_object_mut()
                && let Some(declaration) = fields.get("trusted_hash")
            {
                let prior = &before["hooks"]["state"][id];
                if prior["trusted_hash"] == *declaration
                    && let Some(content) = prior["trusted_content_hash"].as_str()
                {
                    fields.insert("trusted_content_hash".to_owned(), Value::from(content));
                } else {
                    fields.remove("trusted_hash");
                }
            }
        }
    }
    let Some(plugins) = before["plugins"].as_object() else {
        return;
    };
    for (id, plugin) in plugins {
        let mut apps = after["plugins"][id]["apps"].clone();
        retain_app_links(&plugin["apps"], &mut apps);
        if !apps.is_null() {
            let row = &mut after["plugins"][id];
            // Retain links without reactivating a removed plugin.
            if row.is_null() {
                *row = json!({"enabled": false});
            }
            row["apps"] = apps;
        }
    }
}
