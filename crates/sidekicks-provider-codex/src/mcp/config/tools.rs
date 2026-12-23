//! Codex's native tool lists and per-tool approvals. A baseline never contains transport
//! members, and clearing overrides preserves unrelated fields under every tool.

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_provider::driver::mcp_server::write::{
    McpNativeToolSettings, McpServerEntry, McpServerWriteRefusal, McpToolBaseline,
    McpWriteFailureWords,
};

use super::server_entry::{
    DISABLED_TOOLS_MEMBER, ENABLED_TOOLS_MEMBER, TOOL_APPROVAL_MODE_MEMBER, TOOLS_MEMBER,
    read_codex_server_entry,
};

/// The tool facets Codex accepts on a server declaration.
pub(crate) struct CodexToolSettings;

impl McpNativeToolSettings for CodexToolSettings {
    fn mcp_tool_baseline(
        &self,
        binding: &McpServerBindingRef,
        entry: &McpServerEntry,
    ) -> Option<McpToolBaseline> {
        let raw = entry.members();
        let defaults = read_codex_server_entry(&Value::Object(raw.clone()), binding)?.tool_defaults;
        let mut members = Map::new();
        for key in [ENABLED_TOOLS_MEMBER, DISABLED_TOOLS_MEMBER] {
            if let Some(Value::Array(list)) = raw.get(key) {
                members.insert(key.to_owned(), Value::Array(list.clone()));
            }
        }
        let mut tools = Map::new();
        for (name, settings) in raw
            .get(TOOLS_MEMBER)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(approval) = settings
                .get(TOOL_APPROVAL_MODE_MEMBER)
                .filter(|v| v.is_string())
            {
                tools.insert(name.clone(), json!({TOOL_APPROVAL_MODE_MEMBER:approval}));
            }
        }
        if !tools.is_empty() || raw.get(TOOLS_MEMBER).is_some_and(Value::is_object) {
            members.insert(TOOLS_MEMBER.to_owned(), Value::Object(tools));
        }
        Some(McpToolBaseline { defaults, members })
    }

    fn compose_mcp_tool_overrides(
        &self,
        entry: &McpServerEntry,
        baseline: &McpToolBaseline,
        overrides: &[McpToolOverride],
    ) -> Result<McpServerEntry, McpServerWriteRefusal> {
        let mut members = entry.members().clone();
        for key in [ENABLED_TOOLS_MEMBER, DISABLED_TOOLS_MEMBER] {
            members.remove(key);
            if let Some(list) = baseline.members.get(key) {
                members.insert(key.to_owned(), list.clone());
            }
        }
        if let Some(tools) = members.get_mut(TOOLS_MEMBER).and_then(Value::as_object_mut) {
            tools.retain(|_, tool| {
                let Some(settings) = tool.as_object_mut() else {
                    return true;
                };
                settings.remove(TOOL_APPROVAL_MODE_MEMBER).is_none() || !settings.is_empty()
            });
            if tools.is_empty() && !baseline.members.contains_key(TOOLS_MEMBER) {
                members.remove(TOOLS_MEMBER);
            }
        }
        for (name, tool) in baseline
            .members
            .get(TOOLS_MEMBER)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(mode) = tool.get(TOOL_APPROVAL_MODE_MEMBER) {
                set_approval(&mut members, name, mode.clone())?;
            }
        }
        apply_tool_overrides(&mut members, overrides)?;
        Ok(McpServerEntry::from_members(members))
    }
}

/// Applies the same edits to a write or a session's effective entry. A tool outside an
/// allowlist can be enabled explicitly. No edit creates a restrictive allowlist from scratch.
fn apply_tool_overrides(
    members: &mut Map<String, Value>,
    overrides: &[McpToolOverride],
) -> Result<(), McpServerWriteRefusal> {
    for setting in overrides {
        let name = setting.tool_name.as_str();
        if let Some(enabled) = setting.enabled {
            for (key, wanted) in [
                (ENABLED_TOOLS_MEMBER, enabled),
                (DISABLED_TOOLS_MEMBER, !enabled),
            ] {
                if members.get(key).is_none_or(Value::is_null) {
                    if key == ENABLED_TOOLS_MEMBER || !wanted {
                        continue;
                    }
                    members.insert(key.to_owned(), json!([]));
                }
                let list = members
                    .get_mut(key)
                    .and_then(Value::as_array_mut)
                    .ok_or_else(invalid_settings)?;
                if wanted {
                    if !list.iter().any(|item| item.as_str() == Some(name)) {
                        list.push(Value::String(name.to_owned()));
                    }
                } else {
                    list.retain(|item| item.as_str() != Some(name));
                }
            }
        }
        if let Some(mode) = setting.approval_mode {
            set_approval(members, name, json!(mode))?;
        }
    }
    Ok(())
}

fn set_approval(
    members: &mut Map<String, Value>,
    name: &str,
    mode: Value,
) -> Result<(), McpServerWriteRefusal> {
    let tools = members
        .entry(TOOLS_MEMBER)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid_settings)?;
    let settings = tools
        .entry(name)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid_settings)?;
    settings.insert(TOOL_APPROVAL_MODE_MEMBER.to_owned(), mode);
    Ok(())
}

const INVALID_TOOL_SETTINGS: &str = "Codex could not read the server's tool settings.";

fn invalid_settings() -> McpServerWriteRefusal {
    McpServerWriteRefusal::EntryInvalid {
        words: McpWriteFailureWords::service(INVALID_TOOL_SETTINGS),
    }
}

/// Seed the loaded server's lists before changing them. Even a wrapped command only
/// supplies a partial entry, so one explicit switch cannot drop another tool's restriction.
pub(crate) fn apply_session_overrides(
    members: &mut Map<String, Value>,
    base: Option<&Map<String, Value>>,
    overrides: &[McpToolOverride],
) -> Result<(), crate::session::errors::CodexError> {
    if let Some(base) = base
        && overrides.iter().any(|setting| setting.enabled.is_some())
    {
        for key in [ENABLED_TOOLS_MEMBER, DISABLED_TOOLS_MEMBER] {
            if let Some(list) = base.get(key).filter(|value| value.is_array()) {
                members.insert(key.to_owned(), list.clone());
            }
        }
    }
    apply_tool_overrides(members, overrides).map_err(|_| {
        crate::session::errors::CodexError::Transport {
            detail: INVALID_TOOL_SETTINGS.to_owned(),
            cause: None,
        }
    })
}
