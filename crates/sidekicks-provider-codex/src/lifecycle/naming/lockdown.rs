//! The config a throwaway conversation runs under, a title pass's or a window-start turn's, as
//! Codex's own terminal sets it for a structured prompt over transcript text: every feature and
//! tool switch off, web search off, the built-in read-only profile, and each configured MCP server
//! disabled by name: Codex merges an override into the config it loaded, so only each server's
//! `enabled` member changes.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config_read::permission_profiles::{CODEX_READ_ONLY_PROFILE, DEFAULT_PERMISSIONS_KEY};
use crate::service::command_line::write_config_override;
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::thread::settings::memories::{
    CODEX_GENERATE_MEMORIES_KEY, CODEX_MEMORIES_FEATURE_KEY, CODEX_USE_MEMORIES_KEY,
};

/// The switches a throwaway conversation turns off. Both memory keys go off beside the feature,
/// since a person's legacy `features.memory_tool` sorts after `features.memories` and outranks it.
const SWITCHES_OFF: [&str; 28] = [
    "features.apps",
    "features.code_mode",
    "features.code_mode_only",
    "features.context_management",
    "features.current_time_reminder",
    "features.deferred_executor",
    "features.enable_fanout",
    "features.goals",
    "features.hooks",
    "features.image_generation",
    CODEX_MEMORIES_FEATURE_KEY,
    CODEX_USE_MEMORIES_KEY,
    CODEX_GENERATE_MEMORIES_KEY,
    "features.multi_agent",
    "features.multi_agent_v2",
    "features.plugins",
    "features.request_permissions_tool",
    "features.shell_snapshot",
    "features.shell_tool",
    "features.standalone_web_search",
    "features.token_budget",
    "features.tool_suggest",
    "features.unified_exec",
    "features.view_image",
    "cloud.skills.enabled",
    "skills.include_instructions",
    "tools.experimental_request_user_input.enabled",
    "tools.update_plan.enabled",
];

/// Web search's key, and the value that turns it off.
const WEB_SEARCH_OFF: (&str, &str) = ("web_search", "disabled");

/// The default permission profile's key, and Codex's built-in read-only profile.
const READ_ONLY_PERMISSIONS: (&str, &str) = (DEFAULT_PERMISSIONS_KEY, CODEX_READ_ONLY_PROFILE);

// One server of `codex mcp list --json`.
#[derive(Deserialize)]
struct ListedServer {
    name: String,
}

/// The config overrides of a throwaway conversation, each a dotted key and its value: those of
/// [`compose_quiet_overrides`] and the built-in read-only profile.
pub(crate) fn compose_lockdown_overrides(server_names: &[String]) -> Vec<(String, Value)> {
    let mut overrides = compose_quiet_overrides(server_names);
    let (key, value) = READ_ONLY_PERMISSIONS;
    overrides.push((key.to_owned(), Value::String(value.to_owned())));
    overrides
}

/// The overrides that keep a throwaway conversation from starting anything, each a dotted key and
/// its value, and that name no permission, so the conversation keeps the settings' own: every
/// feature and tool switch off, web search off, and each of `server_names` disabled under the
/// server table, where a name may hold a dot.
pub(crate) fn compose_quiet_overrides(server_names: &[String]) -> Vec<(String, Value)> {
    let switches = SWITCHES_OFF
        .iter()
        .map(|key| ((*key).to_owned(), Value::Bool(false)));
    let (web_search_key, web_search_off) = WEB_SEARCH_OFF;
    let servers: Map<String, Value> = server_names
        .iter()
        .map(|name| (name.clone(), json!({ "enabled": false })))
        .collect();
    switches
        .chain([
            (
                web_search_key.to_owned(),
                Value::String(web_search_off.to_owned()),
            ),
            (MCP_SERVERS_KEY.to_owned(), Value::Object(servers)),
        ])
        .collect()
}

/// The `-c` arguments that set `overrides` on `codex`, each value written by TOML's own writer.
pub(crate) fn write_exec_overrides(overrides: Vec<(String, Value)>) -> Vec<String> {
    overrides
        .into_iter()
        .flat_map(|(key, value)| ["-c".to_owned(), write_config_override(&key, &value)])
        .collect()
}

/// The MCP servers `codex mcp list --json` printed. Fails with `CodexError::Transport` on a
/// listing that is not a list of named servers.
pub(super) fn read_listed_server_names(listing: &str) -> Result<Vec<String>, CodexError> {
    let servers = serde_json::from_str::<Vec<ListedServer>>(listing).map_err(|error| {
        CodexError::Transport {
            detail: "Codex's MCP server list could not be read.".to_owned(),
            cause: Some(Box::new(error)),
        }
    })?;
    Ok(servers.into_iter().map(|server| server.name).collect())
}

/// The MCP servers the effective config `config` names, its TOML keys at the top.
pub(crate) fn read_config_server_names(config: &Map<String, Value>) -> Vec<String> {
    config
        .get(MCP_SERVERS_KEY)
        .and_then(Value::as_object)
        .map_or_default(|servers| servers.keys().cloned().collect())
}

/// The config the `-c` arguments before `exec` in `arguments` set, each value read back as TOML.
#[cfg(test)]
pub(crate) fn read_exec_overrides<Argument: AsRef<str>>(arguments: &[Argument]) -> Value {
    let exec_at = arguments
        .iter()
        .position(|argument| argument.as_ref() == "exec")
        .expect("the command runs `exec`");
    let overrides: Map<String, Value> = arguments[..exec_at]
        .chunks(2)
        .map(|pair| {
            assert_eq!(pair[0].as_ref(), "-c", "only overrides come before `exec`");
            let (key, value) = pair[1]
                .as_ref()
                .split_once('=')
                .expect("an override is key=value");
            let read: toml::Table =
                toml::from_str(&format!("value = {value}")).expect("the value is TOML");
            (
                key.to_owned(),
                serde_json::to_value(&read["value"]).expect("a TOML value is JSON"),
            )
        })
        .collect();
    Value::Object(overrides)
}
